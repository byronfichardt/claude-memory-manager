use tauri::{Emitter, Manager};

mod commands;
mod models;
mod services;
mod store;

/// Run in stdio MCP server mode (no GUI, no Tauri).
pub fn run_mcp_server() -> std::io::Result<()> {
    services::mcp_server::run()
}

/// Run as a Claude Code UserPromptSubmit hook.
/// Reads a JSON event from stdin, writes memory context to stdout.
pub fn run_hook() -> Result<(), String> {
    services::hook::run()
}

/// Take the app out of every Claude Code profile (hook, permission, MCP
/// server, CLAUDE.md section) without a window and without touching the
/// memory store.
pub fn run_disconnect() {
    for step in services::installer::disconnect_everywhere() {
        if let Some(error) = step.error {
            eprintln!("{}: {}", step.label, error);
        }
    }
}

/// Emitted to the window when the background first-run setup has finished, so
/// a dashboard that was already open stops saying "not set up yet".
const EVENT_SETUP_FINISHED: &str = "setup-finished";

/// Set to any value to let a second copy of the tray app start, e.g. a
/// development build next to the installed one.
#[cfg(windows)]
const ENV_ALLOW_SECOND_COPY: &str = "CLAUDE_MEMORY_ALLOW_SECOND_COPY";

fn show_dashboard(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(e) = store::init() {
        eprintln!("Failed to init store: {}", e);
    }

    let builder = tauri::Builder::default();

    // Windows: one copy of the tray app. Starting it again hands over to the
    // copy that is already running, which brings its window forward. This has
    // to be the first plugin. `--hook`, `--mcp-server` and `--disconnect`
    // never get here (see main.rs), so they still run side by side.
    #[cfg(windows)]
    let builder = if std::env::var_os(ENV_ALLOW_SECOND_COPY).is_some() {
        builder
    } else {
        builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // A second sign-in start has nothing to show.
            if !argv.iter().any(|a| a == services::autostart::AUTOSTART_FLAG) {
                show_dashboard(app);
            }
        }))
    };

    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .invoke_handler(tauri::generate_handler![
            commands::autopilot::get_bootstrap_status,
            commands::autopilot::get_startup_errors,
            commands::autopilot::run_first_time_setup,
            commands::autopilot::store_list_memories,
            commands::autopilot::store_list_memories_by_topic,
            commands::autopilot::fetch_memory,
            commands::autopilot::search_memories_fts,
            commands::autopilot::list_topics,
            commands::autopilot::store_add_memory,
            commands::autopilot::store_update_memory,
            commands::autopilot::store_delete_memory,
            commands::autopilot::register_mcp_server,
            commands::autopilot::unregister_mcp_server,
            commands::autopilot::get_mcp_server_status,
            commands::autopilot::run_organize_pass,
            commands::autopilot::run_consolidate_topics,
            commands::autopilot::undo_last_organize,
            commands::autopilot::list_history,
            commands::autopilot::get_auto_organize,
            commands::autopilot::set_auto_organize,
            commands::autopilot::get_split_threshold,
            commands::autopilot::set_split_threshold,
            commands::autopilot::get_organizer_config_dir,
            commands::autopilot::set_organizer_config_dir,
            commands::autopilot::get_organizer_auth_status,
            commands::autopilot::open_organizer_login,
            commands::autopilot::get_custom_db_dir,
            commands::autopilot::set_custom_db_dir,
            commands::autopilot::get_hook_status,
            commands::autopilot::install_hook,
            commands::autopilot::uninstall_hook,
            commands::autopilot::set_claude_profile_enabled,
            commands::autopilot::get_related_memories,
            commands::autopilot::store_memory_count,
            commands::autopilot::uninstall_everything,
            commands::autopilot::get_launch_at_login,
            commands::autopilot::set_launch_at_login,
            commands::autopilot::get_os,
            commands::autopilot::quit_app,
            commands::autopilot::export_memories,
            commands::autopilot::import_memories,
            commands::autopilot::get_repo_graph,
            commands::autopilot::list_repo_namespaces,
            commands::autopilot::add_repo_edge,
            commands::autopilot::delete_repo_edge,
            commands::autopilot::scan_repos_in_directory,
            commands::autopilot::bulk_delete_memories,
            commands::autopilot::list_memories_since,
            commands::autopilot::get_embedding_status,
            commands::autopilot::enable_semantic_search,
            commands::autopilot::disable_semantic_search,
            commands::autopilot::trigger_embedding_sweep,
            commands::autopilot::run_dream_pass,
            commands::autopilot::list_dream_proposals,
            commands::autopilot::get_dream_proposal_count,
            commands::autopilot::apply_dream_proposal,
            commands::autopilot::dismiss_dream_proposal,
            commands::autopilot::resolve_conflict_proposal,
            commands::autopilot::explain_conflict_proposals,
            commands::workplace::workplace_preview,
            commands::workplace::workplace_latest,
            commands::workplace::workplace_start,
            commands::workplace::workplace_run,
            commands::workplace::workplace_stop,
            commands::workplace::workplace_unsure,
            commands::workplace::workplace_settle,
            commands::workplace::workplace_undo,
            commands::workplace::list_archived_memories,
            commands::workplace::restore_memory,
        ])
        .setup(|app| {
            // On macOS, set as accessory app so it doesn't appear in the Dock
            #[cfg(target_os = "macos")]
            {
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }

            services::maintenance::spawn(Some(app.handle().clone()));

            // macOS: a menu-bar app. Force-hide the main window on launch,
            // because state restoration can re-show it after a restart,
            // overriding the `visible: false` config.
            #[cfg(target_os = "macos")]
            {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }

            // Windows / Linux: starting the app opens the dashboard, with its
            // taskbar button; the notification-area icon alone looks like
            // nothing happened. A start at sign-in stays in the tray.
            #[cfg(not(target_os = "macos"))]
            {
                if !services::autostart::started_at_sign_in() {
                    show_dashboard(app.handle());
                }
            }

            let startup_entry = app.package_info().name.clone();

            // Build a right-click context menu for the tray icon
            let menu = tauri::menu::MenuBuilder::new(app)
                .item(&tauri::menu::MenuItem::with_id(
                    app,
                    "open_dashboard",
                    "Open Dashboard",
                    true,
                    None::<&str>,
                )?)
                .separator()
                .item(&tauri::menu::MenuItem::with_id(
                    app,
                    "quit",
                    "Quit",
                    true,
                    None::<&str>,
                )?)
                .build()?;

            if let Some(tray) = app.tray_by_id("main") {
                tray.set_menu(Some(menu))?;

                // macOS: a menu-bar item opens its menu on click.
                #[cfg(target_os = "macos")]
                let _ = tray.set_show_menu_on_left_click(true);

                // Windows / Linux: the configured tray icon is a black template
                // image that only macOS recolours, so it vanishes on a dark
                // taskbar — use the full-colour app icon. A notification-area
                // icon opens its app on left click and its menu on right click.
                #[cfg(not(target_os = "macos"))]
                {
                    if let Some(icon) = app.default_window_icon() {
                        let _ = tray.set_icon(Some(icon.clone()));
                    }
                    let _ = tray.set_show_menu_on_left_click(false);
                    tray.on_tray_icon_event(|tray, event| {
                        if let tauri::tray::TrayIconEvent::Click {
                            button: tauri::tray::MouseButton::Left,
                            button_state: tauri::tray::MouseButtonState::Up,
                            ..
                        } = event
                        {
                            show_dashboard(tray.app_handle());
                        }
                    });
                }

                let app_handle = app.handle().clone();
                tray.on_menu_event(move |_app, event| {
                    match event.id().as_ref() {
                        "open_dashboard" => show_dashboard(&app_handle),
                        "quit" => {
                            store::shutdown();
                            std::process::exit(0);
                        }
                        _ => {}
                    }
                });
            }

            // Kick off first-run auto-bootstrap on a background thread so it
            // doesn't block the tray/window init. Idempotent via a marker
            // file at <data_dir>/first-run.json.
            let setup_handle = app.handle().clone();
            std::thread::spawn(move || {
                services::installer::maybe_auto_bootstrap();
                services::installer::upgrade_installed_hooks();
                services::installer::upgrade_default_profile_registration();
                services::autostart::apply_saved_choice(&startup_entry);
                let _ = setup_handle.emit(EVENT_SETUP_FINISHED, ());
            });

            // Start background model download + sweep if semantic search was
            // previously enabled. No-op when disabled (the default).
            services::embeddings::maybe_init_on_startup();

            Ok(())
        })
        .on_window_event(|window, event| {
            // Intercept close to hide the window instead of quitting
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
