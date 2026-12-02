#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! photoflow 桌面版入口。
//!
//! 两支用法共用一个可执行文件：
//!   - 正常启动 → 开窗口；
//!   - `photoflow __cli <子命令> ...` → 跑命令行（界面把自己当子进程调时走这条）；
//!   - `photoflow __thumb <尺寸> <文件...>` → 批量生成缩略图（独立子进程，崩溃不带走界面）。
//!
//! 这样界面和命令行是同一份代码、同一个 exe，不存在「哪个版本行为不一样」的问题。

mod commands;
mod thumbs;

use std::time::Duration;
use tauri::Manager;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();

    if argv.first().map(|s| s.as_str()) == Some("__thumb") {
        std::process::exit(thumbs::run_helper(&argv[1..]));
    }

    if argv.first().map(|s| s.as_str()) == Some("__cli") {
        std::process::exit(photoflow_rs::cli::run(argv[1..].to_vec()));
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::save_settings,
            commands::list_batches,
            commands::list_batch,
            commands::batch_status,
            commands::root_status,
            commands::set_batch,
            commands::run_command,
            commands::cancel_run,
            commands::pick_directory,
            commands::open_path,
            commands::thumbnails,
            commands::notify,
            commands::reveal_path,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if !commands::is_running() {
                    return;
                }
                // 关窗不能把任务留在后台继续跑：先拦下关闭、取消子进程，
                // 等它真的退出后再关窗。最多等 20 秒，避免卡死在关窗上。
                api.prevent_close();
                commands::cancel_run();
                let app = window.app_handle().clone();
                let label = window.label().to_string();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        if !commands::is_running() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if let Some(w) = app.get_webview_window(&label) {
                        let _ = w.close();
                    }
                });
            }
        })
        .run(tauri::generate_context!())
        .expect("photoflow 启动失败");
}
