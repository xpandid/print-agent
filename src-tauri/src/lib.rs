// Xpand Printer Agent — Tauri shell around the agent-core daemon.
// The daemon (localhost print server) runs from `agent-core`; this
// shell only owns the tray icon + config window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            use tauri::Manager;
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

            // Single instance: if the daemon port is already bound,
            // another instance owns it — exit before opening a dead window.
            let port = agent_core::configured_port();
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
                eprintln!("xpand-printer-agent: 127.0.0.1:{port} already in use; another instance is running, exiting");
                app.handle().exit(0);
                return Ok(());
            }

            // Start the print daemon alongside the shell.
            tauri::async_runtime::spawn(async {
                agent_core::serve().await;
            });

            // On a non-default port the embedded page polls 9101; load the
            // daemon-served page (same markup) so the UI talks to this port.
            if port != 9101 {
                if let Some(window) = app.get_webview_window("main") {
                    if let Ok(url) = format!("http://127.0.0.1:{port}/").parse() {
                        let _ = window.navigate(url);
                    }
                }
            }

            let open_item = MenuItem::with_id(app, "open", "Open settings", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_item, &quit_item])?;
            let _tray = TrayIconBuilder::with_id("main")
                .tooltip("Xpand Printer Agent")
                .icon(app.default_window_icon().cloned().expect("default icon"))
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                })
                .build(app)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
