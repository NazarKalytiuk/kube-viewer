//! KubeViewer backend.

pub mod cluster;
pub mod commands;
pub mod error;
pub mod kubeconfig;
pub mod logs;
pub mod portforward;
pub mod resources;
pub mod shell_env;
pub mod subscriptions;
pub mod view;

use tracing_subscriber::EnvFilter;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("KUBEVIEWER_LOG")
                .unwrap_or_else(|_| EnvFilter::new("kube_viewer_lib=info,warn")),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(commands::AppState::default())
        .invoke_handler(tauri::generate_handler![
            commands::resource_kinds,
            commands::list_contexts,
            commands::connect,
            commands::list_namespaces,
            commands::open_view,
            commands::set_view_query,
            commands::get_rows,
            commands::row_index,
            commands::open_detail,
            commands::open_logs,
            commands::set_log_query,
            commands::get_log_lines,
            commands::find_log_match,
            commands::save_loaded_logs,
            commands::copy_log_lines,
            commands::download_logs,
            commands::default_log_path,
            commands::start_port_forward,
            commands::close_subscription,
            commands::reset_subscriptions,
            commands::reveal_secret,
        ])
        .run(tauri::generate_context!())
        .expect("error while running KubeViewer");
}
