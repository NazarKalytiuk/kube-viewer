// Port forwarding: the form in a pod's or Service's details, and the list of
// running forwards shown there and in the sidebar.

import { openUrl } from "@tauri-apps/plugin-opener";
import { For, Show, createMemo, createSignal } from "solid-js";
import { toAppError } from "../lib/api";
import type { AppError, ForwardKind, PortRef } from "../lib/types";
import { type PortForward, portForwards } from "../stores/portForwards";
import { session } from "../stores/session";
import { ErrorNotice } from "./ErrorNotice";

const OTHER = "other";

/** A port number typed by the user, or null when it is not one. */
function parsePort(text: string): number | null {
  const port = Number(text.trim());
  return Number.isInteger(port) && port >= 1 && port <= 65535 ? port : null;
}

function portLabel(port: PortRef): string {
  let label = String(port.port);
  if (port.name) label += ` · ${port.name}`;
  if (port.container) label += ` (${port.container})`;
  if (port.target && port.target !== String(port.port)) label += ` → ${port.target}`;
  return label;
}

/** Status-tab section of a pod or Service: forward one of its ports. */
export function ForwardPorts(props: { context: string; kind: ForwardKind; namespace: string; name: string; ports: PortRef[] }) {
  const first = props.ports[0];
  const [choice, setChoice] = createSignal(first ? String(first.port) : OTHER);
  const [custom, setCustom] = createSignal("");
  // null: follow the remote port.
  const [local, setLocal] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<AppError | null>(null);

  const remotePort = () => parsePort(choice() === OTHER ? custom() : choice());
  const localText = () => local() ?? String(remotePort() ?? "");
  // Empty: any free port.
  const localPort = () => (localText().trim() === "" ? 0 : parsePort(localText()));

  const running = createMemo(() =>
    portForwards
      .list()
      .filter(
        (f) =>
          f.context === props.context &&
          f.request.kind === props.kind &&
          f.request.namespace === props.namespace &&
          f.request.name === props.name,
      ),
  );

  async function start(e: SubmitEvent) {
    e.preventDefault();
    const remote = remotePort();
    const localValue = localPort();
    if (remote === null || localValue === null || busy()) return;
    setBusy(true);
    try {
      await portForwards.start(props.context, {
        namespace: props.namespace,
        kind: props.kind,
        name: props.name,
        remotePort: remote,
        localPort: localValue,
      });
      setError(null);
    } catch (err) {
      setError(toAppError(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section aria-label="Port forwarding">
      <h2 class="mb-1 text-[11px] font-semibold uppercase tracking-wide text-muted">Port forwarding</h2>
      <form class="flex flex-wrap items-end gap-2" onSubmit={(e) => void start(e)}>
        <div>
          <div class="mb-0.5 text-[11px] text-muted">{props.kind === "service" ? "Service port" : "Pod port"}</div>
          <div class="flex gap-1">
            <Show when={props.ports.length}>
              <select
                aria-label="Remote port"
                class="h-7 max-w-64 rounded border border-line bg-canvas px-2"
                onChange={(e) => setChoice(e.currentTarget.value)}
              >
                <For each={props.ports}>
                  {(port) => (
                    <option value={String(port.port)} selected={choice() === String(port.port)}>
                      {portLabel(port)}
                    </option>
                  )}
                </For>
                <Show when={props.kind === "pod"}>
                  <option value={OTHER} selected={choice() === OTHER}>
                    Other port…
                  </option>
                </Show>
              </select>
            </Show>
            <Show when={choice() === OTHER}>
              <input
                aria-label="Remote port number"
                inputmode="numeric"
                placeholder="8080"
                class="h-7 w-20 rounded border border-line bg-canvas px-2 tabular-nums"
                value={custom()}
                onInput={(e) => setCustom(e.currentTarget.value)}
              />
            </Show>
          </div>
        </div>
        <label class="block">
          <span class="mb-0.5 block text-[11px] text-muted">Local port</span>
          <input
            aria-label="Local port"
            inputmode="numeric"
            placeholder="any free"
            class="h-7 w-24 rounded border border-line bg-canvas px-2 tabular-nums"
            value={localText()}
            onInput={(e) => setLocal(e.currentTarget.value)}
          />
        </label>
        <button
          type="submit"
          class="h-7 rounded border border-line px-3 hover:bg-hover disabled:opacity-50 disabled:hover:bg-transparent"
          disabled={remotePort() === null || localPort() === null || busy()}
        >
          {busy() ? "Starting…" : "Forward"}
        </button>
      </form>
      <Show when={error()}>
        {(e) => (
          <div class="mt-2">
            <ErrorNotice compact error={e()} title="Cannot forward" />
          </div>
        )}
      </Show>
      <Show when={running().length}>
        <ul class="mt-2 space-y-1.5">
          <For each={running()}>{(forward) => <ForwardItem forward={forward} />}</For>
        </ul>
      </Show>
    </section>
  );
}

/** Sidebar list of every running forward, across objects and contexts. */
export function ActiveForwards() {
  return (
    <Show when={portForwards.list().length}>
      <section aria-label="Port forwards" class="border-t border-line px-3 py-2">
        <div class="mb-1 text-[11px] font-medium uppercase tracking-wide text-muted">Port forwards</div>
        <ul class="max-h-48 space-y-1.5 overflow-y-auto">
          <For each={portForwards.list()}>{(forward) => <ForwardItem forward={forward} showWhere />}</For>
        </ul>
      </section>
    </Show>
  );
}

function ForwardItem(props: { forward: PortForward; showWhere?: boolean }) {
  const status = () => props.forward.status();
  const address = () => `localhost:${props.forward.localPort}`;
  const target = () => {
    const { kind, name, remotePort } = props.forward.request;
    return `${kind === "service" ? "svc" : "pod"}/${name}:${remotePort}`;
  };
  const where = () => {
    const parts = [props.forward.request.namespace];
    if (props.forward.context !== session.state.context) parts.push(props.forward.context);
    return parts.join(" · ");
  };
  const summary = () => {
    const s = status();
    if (!s) return "starting…";
    const via = props.forward.request.kind === "service" ? `via ${s.pod}:${s.podPort} · ` : "";
    return `${via}${s.active} open`;
  };

  return (
    <li class="text-[12px]">
      <div class="flex items-center gap-1.5">
        <span
          aria-hidden="true"
          class="inline-block h-2 w-2 shrink-0 rounded-full"
          classList={{ "bg-ok": !status()?.error, "bg-warn": !!status()?.error }}
        />
        <span class="selectable min-w-0 flex-1 truncate font-mono" title={`${address()} → ${target()}`}>
          {address()}
        </span>
        <button
          class="rounded px-1.5 text-muted hover:bg-hover hover:text-fg"
          title="Open in browser"
          aria-label={`Open ${address()} in browser`}
          onClick={() => void openUrl(`http://${address()}/`)}
        >
          ↗
        </button>
        <button
          class="rounded px-1.5 text-muted hover:bg-hover hover:text-fg"
          title="Stop forwarding"
          aria-label={`Stop forwarding ${address()}`}
          onClick={() => portForwards.stop(props.forward.id)}
        >
          ×
        </button>
      </div>
      <div class="truncate pl-3.5 text-[11px] text-muted" title={target()}>
        → {target()}
        <Show when={props.showWhere}> · {where()}</Show>
      </div>
      <div class="truncate pl-3.5 text-[11px]" classList={{ "text-warn": !!status()?.error, "text-muted": !status()?.error }} title={status()?.error?.message ?? ""}>
        {status()?.error?.message ?? summary()}
      </div>
    </li>
  );
}
