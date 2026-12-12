//! EverSync 桌面应用（Tauri 2 壳，design.md §3 / T-13：唯一交付形态）。
//!
//! UI ↔ 引擎边界：Tauri command 只是薄适配层，引擎逻辑全在 eversync-core；
//! 后续 F-07 迭代在此注册同步触发、进度事件等 command。

// 运行方式（重要，踩过坑）：
// - debug 二进制在开发模式下加载 build.devUrl（http://localhost:5173）——直接
//   `cargo build` 后单跑二进制会依赖 vite dev server，没有服务即白屏；
// - 开发调试用 `tauri dev`（自动起 vite，热更新）；
// - 想要不依赖 dev server 的嵌入版：`tauri build --debug --bundles app`。
mod auto_sync;
mod commands;
mod history;
pub mod logging;
mod tray;

use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 单实例必须最先注册（FR-05）：第二实例聚焦已有窗口后由插件退出，
        // 避免多实例同时写同一任务索引 / head 条件写误判多写者（FR-20）
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        // 开机自启（FR-04）：macOS 走 LaunchAgent；只在用户点开关时写系统项
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_dialog::init())
        .manage(commands::RunningTasks::default())
        .manage(tray::TaskHealth::default())
        .manage(auto_sync::AutoSync::default())
        .manage(commands::UnlockCache::default())
        .manage(commands::SyncStatus::default())
        .setup(|app| {
            let handle = app.handle().clone();
            tray::install(&handle)?;
            auto_sync::restore_all(&handle);
            auto_sync::unlock_and_sync_on_start(&handle);
            // 关闭主窗口只隐藏不退出（FR-01：菜单栏常驻；退出走菜单项）
            if let Some(window) = app.get_webview_window("main") {
                let w = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::create_task,
            commands::list_tasks,
            commands::app_data_dir,
            commands::sync_task,
            commands::engine_state_dir,
            commands::list_task_snapshots,
            commands::restore_task,
            commands::export_diagnostics,
            commands::set_task_auto_sync,
            commands::set_task_paused,
            commands::run_gc,
            commands::task_keys_info,
            commands::change_password_task,
            commands::generate_task_keyfile,
            commands::delete_task,
            commands::running_task_ids,
            commands::sync_statuses,
            commands::locked_task_ids,
            commands::ui_log,
            commands::ui_probe,
            commands::scan_importable_tasks,
            commands::import_task,
            commands::list_sync_history,
            commands::set_task_retention,
            commands::update_task,
            commands::cancel_task,
            commands::list_deleted_files,
        ])
        .run(tauri::generate_context!())
        .expect("EverSync 应用启动失败");
}
