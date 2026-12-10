//! Port forwarding: a local TCP port to a pod, or to a Service through a
//! running pod behind it.
//!
//! A forward listens on loopback only (127.0.0.1, and ::1 when the system
//! has it), never on other interfaces. Every accepted connection opens its
//! own `pods/portforward` stream, as `kubectl port-forward` does. A Service
//! resolves to one pod; when forwarding to that pod fails (a rollout, an
//! eviction), the next connection resolves the Service again.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use k8s_openapi::api::core::v1::{Container, Pod, PodSpec, Service};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{ListParams, Portforwarder};
use kube::{Api, ResourceExt};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::error::{AppError, AppResult, ErrorCode, ErrorInfo};
use crate::resources::rows::seconds;
use crate::view::Sink;

/// How often a forward publishes its status when it changed.
const STATUS_TICK: Duration = Duration::from_millis(250);
/// Pause after a failed `accept` (e.g. out of file descriptors), so the
/// loop does not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// Time a finished connection gets to deliver what the client sent last
/// and close its stream.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Attempts at finding a free port that is free on both loopback addresses.
const AUTO_PORT_ATTEMPTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetKind {
    Pod,
    Service,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardRequest {
    pub namespace: String,
    pub kind: TargetKind,
    pub name: String,
    /// A container port of the pod, or a port of the Service.
    pub remote_port: u16,
    /// Local port to listen on; 0 picks a free one.
    pub local_port: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardStatus {
    /// Pod that new connections go to.
    pub pod: String,
    /// Port on that pod.
    pub pod_port: u16,
    /// Open connections.
    pub active: usize,
    /// Connections accepted so far.
    pub total: u64,
    /// Last failed connection; cleared when a later one succeeds.
    pub error: Option<ErrorInfo>,
}

/// Port forwarding carries TCP only.
pub(crate) fn is_tcp(protocol: Option<&str>) -> bool {
    protocol.is_none_or(|p| p == "TCP")
}

/// Containers that serve a pod's ports: app containers and native sidecars
/// (init containers that keep running).
pub(crate) fn serving_containers(spec: &PodSpec) -> impl Iterator<Item = &Container> {
    let sidecars = spec
        .init_containers
        .iter()
        .flatten()
        .filter(|c| c.restart_policy.as_deref() == Some("Always"));
    spec.containers.iter().chain(sidecars)
}

/// Labels that select the pods behind a Service. Services without one
/// (ExternalName, manually managed endpoints) have no pod to forward to.
pub(crate) fn service_selector(service: &Service) -> Option<&BTreeMap<String, String>> {
    service
        .spec
        .as_ref()?
        .selector
        .as_ref()
        .filter(|s| !s.is_empty())
}

/// Where connections go: a pod and a port on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    pod: String,
    port: u16,
}

/// The pods behind a Service port.
#[derive(Debug, PartialEq)]
struct Backend {
    /// Label selector, as `ListParams::labels` takes it.
    selector: String,
    /// Port on the pods: a number, or the name of a container port.
    target: IntOrString,
}

fn service_backend(service: &Service, port: u16) -> AppResult<Backend> {
    let name = service.name_any();
    let selector = service_selector(service).ok_or_else(|| {
        AppError::TargetUnavailable(format!(
            "Service {name} has no selector, so there is no pod to forward to"
        ))
    })?;
    let service_port = service
        .spec
        .iter()
        .flat_map(|s| s.ports.iter().flatten())
        .find(|p| p.port == i32::from(port) && is_tcp(p.protocol.as_deref()))
        .ok_or_else(|| {
            AppError::InvalidRequest(format!("Service {name} has no TCP port {port}"))
        })?;
    Ok(Backend {
        selector: selector
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(","),
        target: service_port
            .target_port
            .clone()
            .unwrap_or(IntOrString::Int(service_port.port)),
    })
}

fn phase(pod: &Pod) -> Option<&str> {
    pod.status.as_ref()?.phase.as_deref()
}

fn is_running(pod: &Pod) -> bool {
    phase(pod) == Some("Running")
}

fn is_ready(pod: &Pod) -> bool {
    pod.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| c.type_ == "Ready" && c.status == "True")
        })
}

/// The pod a Service forward goes to, chosen like `kubectl port-forward`
/// does: a running pod that is not shutting down, ready before not ready,
/// then the oldest.
fn pick_pod(pods: &[Pod]) -> Option<&Pod> {
    let created = |p: &Pod| {
        p.metadata
            .creation_timestamp
            .as_ref()
            .map_or(i64::MAX, seconds)
    };
    pods.iter()
        .filter(|p| is_running(p) && p.metadata.deletion_timestamp.is_none())
        .min_by(|a, b| {
            is_ready(b)
                .cmp(&is_ready(a))
                .then_with(|| created(a).cmp(&created(b)))
                .then_with(|| a.name_any().cmp(&b.name_any()))
        })
}

/// Resolves a Service's target port on a pod: a number as is, a name
/// through the pod's container ports.
fn container_port(pod: &Pod, target: &IntOrString) -> AppResult<u16> {
    match target {
        IntOrString::Int(port) => u16::try_from(*port)
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| AppError::InvalidRequest(format!("invalid target port {port}"))),
        IntOrString::String(name) => pod
            .spec
            .iter()
            .flat_map(serving_containers)
            .flat_map(|c| c.ports.iter().flatten())
            .find(|p| p.name.as_deref() == Some(name) && is_tcp(p.protocol.as_deref()))
            .and_then(|p| u16::try_from(p.container_port).ok())
            .ok_or_else(|| {
                AppError::TargetUnavailable(format!(
                    "pod {} has no TCP port named {name}",
                    pod.name_any()
                ))
            }),
    }
}

/// What a forward points at, as requested.
struct Target {
    pods: Api<Pod>,
    services: Api<Service>,
    kind: TargetKind,
    name: String,
    port: u16,
}

impl Target {
    async fn resolve(&self) -> AppResult<Endpoint> {
        match self.kind {
            TargetKind::Pod => {
                let pod = self.pods.get(&self.name).await?;
                if !is_running(&pod) {
                    return Err(AppError::TargetUnavailable(format!(
                        "pod {} is not running (phase: {})",
                        self.name,
                        phase(&pod).unwrap_or("Unknown")
                    )));
                }
                Ok(Endpoint {
                    pod: self.name.clone(),
                    port: self.port,
                })
            }
            TargetKind::Service => {
                let service = self.services.get(&self.name).await?;
                let backend = service_backend(&service, self.port)?;
                let pods = self
                    .pods
                    .list(&ListParams::default().labels(&backend.selector))
                    .await?;
                let pod = pick_pod(&pods.items).ok_or_else(|| {
                    AppError::TargetUnavailable(format!("Service {} has no running pod", self.name))
                })?;
                Ok(Endpoint {
                    pod: pod.name_any(),
                    port: container_port(pod, &backend.target)?,
                })
            }
        }
    }
}

/// State every connection of a forward uses.
struct Shared {
    target: Target,
    /// Where new connections go.
    endpoint: Mutex<Endpoint>,
    /// Serializes resolving again, so a burst of failing connections
    /// resolves the Service once.
    resolving: tokio::sync::Mutex<()>,
}

impl Shared {
    fn endpoint(&self) -> Endpoint {
        self.endpoint.lock().expect("endpoint poisoned").clone()
    }

    /// Opens a forwarded stream for one connection. When the pod behind a
    /// Service no longer accepts forwards, picks a pod again and retries once.
    async fn open(&self) -> Result<(Endpoint, Portforwarder), ErrorInfo> {
        let endpoint = self.endpoint();
        let err = match self
            .target
            .pods
            .portforward(&endpoint.pod, &[endpoint.port])
            .await
        {
            Ok(forwarder) => return Ok((endpoint, forwarder)),
            Err(err) => err,
        };
        let fresh = self
            .retarget(&endpoint)
            .await
            .map_err(|e| ErrorInfo::from(&e))?;
        if fresh == endpoint {
            return Err(ErrorInfo::from_kube(&err));
        }
        let forwarder = self
            .target
            .pods
            .portforward(&fresh.pod, &[fresh.port])
            .await
            .map_err(|e| ErrorInfo::from_kube(&e))?;
        Ok((fresh, forwarder))
    }

    /// Where connections go after forwarding to `failed` did not work. A pod
    /// target stays put; a Service is resolved again, since its pod may be
    /// gone or shutting down.
    async fn retarget(&self, failed: &Endpoint) -> AppResult<Endpoint> {
        if self.target.kind == TargetKind::Pod {
            return Ok(failed.clone());
        }
        let _resolving = self.resolving.lock().await;
        let current = self.endpoint();
        if current != *failed {
            // Another connection has already moved on.
            return Ok(current);
        }
        let fresh = self.target.resolve().await?;
        *self.endpoint.lock().expect("endpoint poisoned") = fresh.clone();
        Ok(fresh)
    }
}

fn bind_error(ip: IpAddr, port: u16, err: &io::Error) -> AppError {
    let addr = SocketAddr::new(ip, port);
    AppError::PortUnavailable(match err.kind() {
        io::ErrorKind::AddrInUse => format!("local port {port} is already in use ({addr})"),
        io::ErrorKind::PermissionDenied => format!("not allowed to listen on local port {port}"),
        _ => format!("cannot listen on {addr}: {err}"),
    })
}

/// The loopback listeners of a forward.
struct Listeners {
    port: u16,
    v4: TcpListener,
    v6: Option<TcpListener>,
}

impl Listeners {
    async fn bind(port: u16) -> AppResult<Listeners> {
        if port != 0 {
            return Listeners::bind_port(port).await;
        }
        let mut last = None;
        for _ in 0..AUTO_PORT_ATTEMPTS {
            match Listeners::bind_port(0).await {
                Ok(listeners) => return Ok(listeners),
                Err(err) => last = Some(err),
            }
        }
        Err(last.expect("AUTO_PORT_ATTEMPTS is not zero"))
    }

    /// Listens on 127.0.0.1 and, like kubectl, on ::1, so clients that
    /// resolve `localhost` to IPv6 first reach the forward too. A port taken
    /// on either address is unavailable: `localhost:<port>` must never lead
    /// to another program. Without an IPv6 loopback, 127.0.0.1 alone is used.
    async fn bind_port(port: u16) -> AppResult<Listeners> {
        let v4_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let v4 = TcpListener::bind((v4_ip, port))
            .await
            .map_err(|e| bind_error(v4_ip, port, &e))?;
        let port = v4
            .local_addr()
            .map_err(|e| bind_error(v4_ip, port, &e))?
            .port();
        let v6_ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let v6 = match TcpListener::bind((v6_ip, port)).await {
            Ok(listener) => Some(listener),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                return Err(bind_error(v6_ip, port, &err));
            }
            Err(err) => {
                tracing::debug!(%err, "no IPv6 loopback; forwarding on 127.0.0.1 only");
                None
            }
        };
        Ok(Listeners { port, v4, v6 })
    }

    async fn accept(&self) -> io::Result<TcpStream> {
        let v6 = async {
            match &self.v6 {
                Some(listener) => listener.accept().await,
                None => std::future::pending().await,
            }
        };
        let (stream, _) = tokio::select! {
            accepted = self.v4.accept() => accepted?,
            accepted = v6 => accepted?,
        };
        Ok(stream)
    }
}

/// A forward that listens locally and knows the pod to send connections to.
/// Created by [`Forward::start`], run by [`run_forward`].
pub struct Forward {
    listeners: Listeners,
    shared: Arc<Shared>,
}

impl Forward {
    /// Resolves the target, then listens on the local port. Problems found
    /// here (pod not running, port in use, RBAC) are returned to the caller
    /// rather than reported later.
    pub async fn start(client: kube::Client, request: ForwardRequest) -> AppResult<Forward> {
        if request.remote_port == 0 {
            return Err(AppError::InvalidRequest(
                "remote port must be between 1 and 65535".into(),
            ));
        }
        if request.name.is_empty() || request.namespace.is_empty() {
            return Err(AppError::InvalidRequest(
                "name and namespace are required".into(),
            ));
        }
        let target = Target {
            pods: Api::namespaced(client.clone(), &request.namespace),
            services: Api::namespaced(client, &request.namespace),
            kind: request.kind,
            name: request.name,
            port: request.remote_port,
        };
        let endpoint = target.resolve().await?;
        let listeners = Listeners::bind(request.local_port).await?;
        Ok(Forward {
            listeners,
            shared: Arc::new(Shared {
                target,
                endpoint: Mutex::new(endpoint),
                resolving: tokio::sync::Mutex::new(()),
            }),
        })
    }

    pub fn local_port(&self) -> u16 {
        self.listeners.port
    }
}

/// Accepts connections until the subscriber goes away (or the task is
/// aborted). Ending stops the listeners and every open connection.
pub async fn run_forward(forward: Forward, sink: Sink<ForwardStatus>) {
    let Forward { listeners, shared } = forward;
    let endpoint = shared.endpoint();
    let mut status = ForwardStatus {
        pod: endpoint.pod,
        pod_port: endpoint.port,
        active: 0,
        total: 0,
        error: None,
    };
    let mut published: Option<ForwardStatus> = None;
    let mut connections: JoinSet<Result<(), ErrorInfo>> = JoinSet::new();
    let mut tick = tokio::time::interval(STATUS_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            accepted = listeners.accept() => match accepted {
                Ok(stream) => {
                    status.total += 1;
                    connections.spawn(serve(stream, shared.clone()));
                }
                Err(err) => {
                    status.error = Some(ErrorInfo {
                        code: ErrorCode::Internal,
                        message: format!("cannot accept a connection: {err}"),
                    });
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                }
            },
            Some(done) = connections.join_next() => {
                status.error = match done {
                    Ok(result) => result.err(),
                    Err(err) => Some(ErrorInfo {
                        code: ErrorCode::Internal,
                        message: err.to_string(),
                    }),
                };
            }
            _ = tick.tick() => {
                let endpoint = shared.endpoint();
                status.pod = endpoint.pod;
                status.pod_port = endpoint.port;
                status.active = connections.len();
                if published.as_ref() != Some(&status) {
                    if !sink(status.clone()) {
                        break;
                    }
                    published = Some(status.clone());
                }
            }
        }
    }
}

/// Stops the forwarding task when a connection ends, also when it is
/// dropped midway because the forward was stopped. A task that has already
/// finished is unaffected.
struct ForwarderGuard(Portforwarder);

impl Drop for ForwarderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Carries one local connection to the pod and back.
async fn serve(mut local: TcpStream, shared: Arc<Shared>) -> Result<(), ErrorInfo> {
    // Interactive protocols (shells, database clients) send small writes
    // that should not wait for more data.
    if let Err(err) = local.set_nodelay(true) {
        tracing::debug!(%err, "cannot disable Nagle on a forwarded connection");
    }
    let (endpoint, forwarder) = shared.open().await?;
    let mut forwarder = ForwarderGuard(forwarder);
    let missing = || ErrorInfo {
        code: ErrorCode::Internal,
        message: format!("no stream for port {}", endpoint.port),
    };
    let mut remote = forwarder.0.take_stream(endpoint.port).ok_or_else(missing)?;
    // Resolves with the error the pod reports for the stream (for example,
    // nothing listens on the port), or with `None` once forwarding ends.
    let verdict = forwarder
        .0
        .take_error(endpoint.port)
        .ok_or_else(missing)?
        .shared();
    let failure = {
        let verdict = verdict.clone();
        async move {
            match verdict.await {
                Some(message) => message,
                // Ended without an error: the copy finishes on its own.
                None => std::future::pending().await,
            }
        }
    };

    let failed = tokio::select! {
        biased;
        message = failure => Some(message),
        copied = tokio::io::copy_bidirectional(&mut local, &mut remote) => {
            if let Err(err) = copied {
                // Clients reset connections routinely (a browser cancelling a request).
                tracing::debug!(%err, "forwarded connection ended");
            }
            None
        }
    };
    drop(local);
    drop(remote);
    let failed = match failed {
        Some(message) => Some(message),
        // Let the forwarding task deliver what the client sent last and
        // close the stream; the verdict resolves as it ends.
        None => tokio::time::timeout(CLOSE_TIMEOUT, verdict)
            .await
            .unwrap_or(None),
    };
    let Some(message) = failed else {
        return Ok(());
    };
    // A pod that is shutting down may still accept the stream and only then
    // fail it: send the next connections elsewhere.
    if let Err(err) = shared.retarget(&endpoint).await {
        tracing::debug!(%err, "cannot resolve the forward target again");
    }
    Err(ErrorInfo {
        code: ErrorCode::ForwardFailed,
        message: format!("{}:{}: {}", endpoint.pod, endpoint.port, message.trim()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn service(spec: serde_json::Value) -> Service {
        serde_json::from_value(json!({ "metadata": { "name": "web" }, "spec": spec })).unwrap()
    }

    fn pod(name: &str, created: &str, status: serde_json::Value) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": name, "creationTimestamp": created },
            "spec": {
                "containers": [{ "name": "app", "ports": [
                    { "name": "http", "containerPort": 8080 },
                    { "name": "dns", "containerPort": 53, "protocol": "UDP" }
                ] }],
                "initContainers": [
                    { "name": "setup", "ports": [{ "name": "setup", "containerPort": 9000 }] },
                    { "name": "proxy", "restartPolicy": "Always", "ports": [{ "name": "admin", "containerPort": 15000 }] }
                ]
            },
            "status": status
        }))
        .unwrap()
    }

    fn running(ready: bool) -> serde_json::Value {
        json!({
            "phase": "Running",
            "conditions": [{ "type": "Ready", "status": if ready { "True" } else { "False" } }]
        })
    }

    #[test]
    fn service_backend_maps_port_to_selector_and_target() {
        let svc = service(json!({
            "selector": { "app": "web", "tier": "front" },
            "ports": [
                { "name": "dns", "port": 53, "protocol": "UDP" },
                { "name": "http", "port": 80, "targetPort": "http" },
                { "port": 9090 }
            ]
        }));
        assert_eq!(
            service_backend(&svc, 80).unwrap(),
            Backend {
                selector: "app=web,tier=front".into(),
                target: IntOrString::String("http".into()),
            }
        );
        // Without targetPort, the pods serve the Service port itself.
        assert_eq!(
            service_backend(&svc, 9090).unwrap().target,
            IntOrString::Int(9090)
        );
        let udp_only = service_backend(&svc, 53).unwrap_err();
        assert_eq!(udp_only.code(), ErrorCode::InvalidRequest);
    }

    #[test]
    fn service_without_selector_has_no_pod() {
        let svc = service(json!({ "ports": [{ "port": 80 }] }));
        assert_eq!(
            service_backend(&svc, 80).unwrap_err().code(),
            ErrorCode::TargetUnavailable
        );
    }

    #[test]
    fn picks_a_ready_running_pod_then_the_oldest() {
        let mut terminating = pod("a-terminating", "2026-01-01T00:00:00Z", running(true));
        terminating.metadata.deletion_timestamp = terminating.metadata.creation_timestamp.clone();
        let pods = vec![
            terminating,
            pod(
                "b-pending",
                "2026-01-01T00:00:00Z",
                json!({ "phase": "Pending" }),
            ),
            pod("c-not-ready", "2026-01-01T00:00:00Z", running(false)),
            pod("d-ready-new", "2026-03-01T00:00:00Z", running(true)),
            pod("e-ready-old", "2026-02-01T00:00:00Z", running(true)),
        ];
        assert_eq!(pick_pod(&pods).unwrap().name_any(), "e-ready-old");
        assert_eq!(pick_pod(&pods[..3]).unwrap().name_any(), "c-not-ready");
        assert!(pick_pod(&pods[..2]).is_none());
    }

    #[test]
    fn resolves_named_target_ports_on_serving_containers() {
        let p = pod("p", "2026-01-01T00:00:00Z", running(true));
        let port = |t: IntOrString| container_port(&p, &t);
        assert_eq!(port(IntOrString::String("http".into())).unwrap(), 8080);
        // Native sidecars serve ports; plain init containers have exited.
        assert_eq!(port(IntOrString::String("admin".into())).unwrap(), 15000);
        let missing = |name: &str| port(IntOrString::String(name.into())).unwrap_err().code();
        assert_eq!(missing("setup"), ErrorCode::TargetUnavailable);
        assert_eq!(missing("dns"), ErrorCode::TargetUnavailable);
        assert_eq!(port(IntOrString::Int(3000)).unwrap(), 3000);
        assert_eq!(
            port(IntOrString::Int(70000)).unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
    }

    #[tokio::test]
    async fn listens_on_loopback_and_reports_a_taken_port() {
        let listeners = Listeners::bind(0).await.unwrap();
        assert_ne!(listeners.port, 0);
        assert!(listeners.v4.local_addr().unwrap().ip().is_loopback());
        if let Some(v6) = &listeners.v6 {
            assert!(v6.local_addr().unwrap().ip().is_loopback());
            assert_eq!(v6.local_addr().unwrap().port(), listeners.port);
        }

        let taken = Listeners::bind(listeners.port).await.err().unwrap();
        assert_eq!(taken.code(), ErrorCode::PortUnavailable);
        assert!(taken.to_string().contains("already in use"), "{taken}");
    }

    #[tokio::test]
    async fn accepts_on_both_loopback_addresses() {
        let listeners = Listeners::bind(0).await.unwrap();
        let port = listeners.port;
        let v4 = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
        let (accepted, connected) = tokio::join!(listeners.accept(), v4);
        assert!(accepted.is_ok() && connected.is_ok());
        if listeners.v6.is_some() {
            let v6 = TcpStream::connect((Ipv6Addr::LOCALHOST, port));
            let (accepted, connected) = tokio::join!(listeners.accept(), v6);
            assert!(accepted.is_ok() && connected.is_ok());
        }
    }
}
