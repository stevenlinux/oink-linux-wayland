//! Linux product shell.
//!
//! The macOS and Windows shells own native trays, menus and panel windows.
//! Wayland has none of those contracts, so this shell is deliberately small:
//! one main window (plus about/panel windows), the authenticated backend IPC
//! proxy, and desktop integration through `xdg-open`.
//!
//! The UI spawns the same executable with `--backend`; `main.rs` turns that
//! into the headless service process. That keeps the AppImage a single binary.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use oink_agent::{
    api::{AgentApi, ApiError, Reply, Request},
    remote::RemoteApi,
};
use serde_json::Value;
use tauri::{
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
};

use crate::boot::BootInfo;

const EVENT: &str = "agent-event";
const TRAY_ID: &str = "oink";

struct BackendState {
    api: Option<Arc<dyn AgentApi>>,
    remote: RemoteApi,
    boot: BootInfo,
    ready: AtomicBool,
    starting: AtomicBool,
    tray: Mutex<Option<TrayIcon>>,
    _ui_lock: Option<oink_agent::instance::InstanceLock>,
}

pub fn run() {
    oink_agent::logs::init_ui();
    tracing::info!(pid = std::process::id(), "Linux UI process starting");
    let data_dir = oink_foundation::paths::data_dir();
    let ui_lock = match oink_agent::instance::acquire_ui(&data_dir) {
        Ok(lock) => Some(lock),
        Err(error) => {
            if error.downcast_ref::<oink_agent::instance::AlreadyRunning>().is_some() {
                let api = RemoteApi::new(data_dir.clone());
                let _ = api.show_window();
            } else {
                tracing::error!(%error, "UI single-instance lock failed");
            }
            return;
        }
    };

    let ready = ensure_backend(&data_dir);
    let remote = RemoteApi::new(data_dir.clone());
    let api: Arc<dyn AgentApi> = Arc::new(remote.clone());
    let boot = BootInfo::new(ready);

    let result = tauri::Builder::default()
        .manage(BackendState {
            api: Some(api),
            remote,
            boot,
            ready: AtomicBool::new(ready),
            starting: AtomicBool::new(false),
            tray: Mutex::new(None),
            _ui_lock: ui_lock,
        })
        .invoke_handler(tauri::generate_handler![
            boot_info,
            startup_status,
            startup_retry,
            startup_details,
            startup_open_logs,
            startup_open_services,
            frontend_error,
            frontend_notice,
            api_call,
            shell_open,
            shell_close,
            shell_ready,
            shell_titlebar_center,
            shell_start_title_drag,
            shell_resize_panel,
            shell_show_panel,
            shell_quit,
            shell_open_url,
            read_attribution,
            open_cache_folder,
            open_diagnostics_folder,
            shell_set_status_icon,
            shell_set_log_level,
            shell_set_language,
            shell_alignment_haptic,
            shell_sponsor_list,
            live_views,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let remote = app.state::<BackendState>().remote.clone();
            if let Some(api) = app.state::<BackendState>().api.clone() {
                api.subscribe(Arc::new(move |event| {
                    // The single-instance path asks the running backend to show
                    // its window; the shell owns that window, not the WebView.
                    if matches!(event, oink_agent::api::ApiEvent::ShowWindow) {
                        show_main(&handle);
                    }
                    if let Err(error) = handle.emit(EVENT, event) {
                        tracing::debug!(%error, "could not forward backend event");
                    }
                }));
            }
            // Registering a sink is not enough: the IPC event stream only
            // delivers while one thread follows it. macOS/Windows do this in
            // service.rs; without it the WebView never receives layout,
            // device-card or clipboard pushes and only sees stale API reads.
            let (connected_tx, connected_rx) = std::sync::mpsc::channel();
            let follow_handle = app.handle().clone();
            let follow_remote = remote.clone();
            std::thread::Builder::new().name("oink-events".into()).spawn(move || {
                let data_dir = follow_remote.data_dir().to_path_buf();
                loop {
                    let handle = follow_handle.clone();
                    let tx = connected_tx.clone();
                    let data_dir = data_dir.clone();
                    let end = follow_remote.follow_events(move |_| {
                        if let Ok(client) = oink_agent::ipc::Client::connect(&data_dir) {
                            let _ = client.ui_ready();
                        }
                        let _ = tx.send(());
                        tracing::info!("backend event stream attached");
                        // A late first connection (or a reload after an
                        // earlier missed window) starts from live state.
                        for window in handle.webview_windows().values() {
                            if let Err(error) = window.eval("window.location.reload()") {
                                tracing::warn!(%error, label = window.label(), "view reload after subscribe failed");
                            }
                        }
                    });
                    match end {
                        // A lagging subscription is replaced; events in
                        // between were lost, so subscribe and reload again.
                        oink_agent::remote::EventsEnd::Lagged => continue,
                        // A different build owns the endpoint, or the backend
                        // is intentionally stopping: do not reconnect.
                        oink_agent::remote::EventsEnd::BuildMismatch
                        | oink_agent::remote::EventsEnd::Stopping
                        | oink_agent::remote::EventsEnd::Cancelled => break,
                        // The backend may still be assembling. Retry until it
                        // accepts the subscription (macOS waits via its broker;
                        // the Linux shell starts the backend itself).
                        oink_agent::remote::EventsEnd::Lost(_) => {
                            std::thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
            })?;
            // Let the subscription attach before the WebView starts its initial
            // reads, so changes during load are already queued as events.
            let _ = connected_rx.recv_timeout(Duration::from_secs(5));
            // A login-item launch (`--background`) keeps sharing alive in the
            // tray without opening the window. `--drop` opens the file
            // transfer window directly (also reaches the tray's menu item).
            if std::env::args().any(|arg| arg == "--drop") {
                tracing::info!("opening the file transfer window from --drop");
                open_view(&app.handle().clone(), "drop")?;
            } else if oink_autostart::launched_at_login() {
                tracing::info!("started in the background by the login entry");
            } else {
                open_view(&app.handle().clone(), "main")?;
            }
            match install_tray(app) {
                Ok(tray) => {
                    *app.state::<BackendState>()
                        .tray
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(tray);
                }
                // A missing libayatana-appindicator or a desktop without a
                // StatusNotifier host leaves the app usable without a tray.
                Err(error) => tracing::warn!(%error, "system tray unavailable"),
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let has_tray = window
                    .app_handle()
                    .state::<BackendState>()
                    .tray
                    .lock()
                    .map(|tray| tray.is_some())
                    .unwrap_or(false);
                if has_tray {
                    // Closing the window keeps sharing alive in the tray; the
                    // tray menu is the explicit Quit path.
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    let remote = window.app_handle().state::<BackendState>().remote.clone();
                    std::thread::spawn(move || {
                        let _ = remote.request_stop();
                    });
                }
            }
        })
        .run(tauri::generate_context!());
    if let Err(error) = result {
        tracing::error!(%error, "Linux UI failed");
        eprintln!("Oink UI failed: {error}");
    }
}

/// Starts `this --backend` when no service is listening, then waits for IPC.
fn ensure_backend(data_dir: &Path) -> bool {
    if oink_agent::instance::is_running(data_dir) == Some(true) && wait_ipc(data_dir, Duration::from_millis(300)) {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut command = std::process::Command::new(exe);
    command.arg("--backend");
    if let Some(home) = std::env::var_os("OINK_HOME") {
        command.env("OINK_HOME", home);
    }
    match oink_agent::backend::launch::spawn_detached(&mut command) {
        Ok(child) => tracing::info!(pid = child.id(), "spawned Linux backend"),
        Err(error) => {
            tracing::error!(%error, "could not spawn Linux backend");
            return false;
        }
    }
    wait_ipc(data_dir, Duration::from_secs(10))
}

fn wait_ipc(data_dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if oink_agent::ipc::Client::connect(data_dir).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn open_view(app: &AppHandle, view: &str) -> tauri::Result<()> {
    let (label, width, height) = match view {
        "about" => ("about", 760.0, 620.0),
        "panel" => ("panel", 400.0, 640.0),
        "drop" => ("drop", 420.0, 300.0),
        _ => ("main", 1100.0, 760.0),
    };
    if let Some(window) = app.get_webview_window(label) {
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }
    let url = format!("index.html?view={view}");
    let mut builder = WebviewWindowBuilder::new(app, label, WebviewUrl::App(url.into()))
        .title("Oink")
        .inner_size(width, height)
        .visible(true);
    builder = if view == "drop" {
        // 文件传送区要能一直浮在其它窗口上面，方便随手把文件拖进来。
        builder
            .title("发送文件到其它电脑")
            .min_inner_size(320.0, 220.0)
            .always_on_top(true)
    } else {
        builder.min_inner_size(640.0, 480.0)
    };
    let window = builder.build()?;
    if view == "drop" {
        install_drop_receiver(&window, app);
    }
    tracing::info!(view, "opened view");
    Ok(())
}

/// 文件传送区：在 GTK 层接收拖放。
///
/// wry 0.57 的 `connect_drag_drop` 只在 `Leaving` 状态才发出 `Drop` 事件，
/// 而 GTK 的正常顺序是 `drag-drop` 先于 `drag-leave`，所以在窗口内放下文件
/// 时前端永远收不到 drop。这里自己连接信号：`drag-data-received` 保存
/// `text/uri-list` 解析出的路径，`drag-drop` 时通过后端 API 把它们发布成
/// 剪贴板，再 `emit` 结果给前端。
fn install_drop_receiver(window: &tauri::WebviewWindow, app: &AppHandle) {
    use gtk::prelude::*;
    use std::{cell::RefCell, rc::Rc};
    use tauri::Manager;

    let Ok(gtk_window) = window.gtk_window() else {
        tracing::warn!("no GTK window for the file transfer view");
        return;
    };
    let Some(webview) = find_webview(gtk_window.upcast_ref::<gtk::Widget>()) else {
        tracing::warn!("could not locate the GTK webview for file transfer");
        return;
    };
    let pending: Rc<RefCell<Vec<std::path::PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let store = pending.clone();
    webview.connect_drag_data_received(move |_, _, _, _, data, info, _| {
        if info == 2 {
            let paths = data
                .uris()
                .iter()
                .filter_map(|uri| gtk::glib::filename_from_uri(uri).ok().map(|(path, _)| path))
                .collect();
            *store.borrow_mut() = paths;
        }
    });
    let take = pending;
    let remote = app.state::<BackendState>().remote.clone();
    let handle = window.clone();
    // A cancelled drag leaves its file list behind; only the drag that still
    // offers text/uri-list may publish it. (Clearing on drag-leave would lose
    // the list when the pointer briefly leaves the window and comes back.)
    let uri_target = gtk::gdk::Atom::intern("text/uri-list");
    webview.connect_drag_drop(move |_, context, _, _, time| {
        let targets = context.list_targets();
        if !targets.is_empty() && !targets.contains(&uri_target) {
            return false;
        }
        let paths = std::mem::take(&mut *take.borrow_mut());
        if paths.is_empty() {
            return false;
        }
        context.drop_finish(true, time);
        let remote = remote.clone();
        let handle = handle.clone();
        std::thread::spawn(move || {
            let count = paths.len();
            let paths: Vec<String> = paths.iter().map(|path| path.to_string_lossy().into_owned()).collect();
            let reply = match remote.send_files(paths) {
                Ok(()) => FilesDropped {
                    ok: true,
                    count,
                    message: None,
                },
                Err(error) => FilesDropped {
                    ok: false,
                    count,
                    message: Some(format!("{error:?}")),
                },
            };
            let _ = handle.emit("oink-files-dropped", reply);
        });
        true
    });
}

#[derive(Clone, serde::Serialize)]
struct FilesDropped {
    ok: bool,
    count: usize,
    message: Option<String>,
}

fn find_webview(widget: &gtk::Widget) -> Option<webkit2gtk::WebView> {
    use gtk::prelude::*;
    if let Some(view) = widget.downcast_ref::<webkit2gtk::WebView>() {
        return Some(view.clone());
    }
    let container = widget.downcast_ref::<gtk::Container>()?;
    for child in container.children() {
        if let Some(view) = find_webview(&child) {
            return Some(view);
        }
    }
    None
}

/// Brings the main window back from the tray or a second launch.
fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    } else if let Err(error) = open_view(app, "main") {
        tracing::warn!(%error, "could not open the main window");
    }
}

/// StatusNotifierItem tray through libayatana-appindicator. Left click opens
/// the menu on most Linux hosts; the menu's first item shows the window.
fn install_tray(app: &tauri::App) -> tauri::Result<TrayIcon> {
    let show = MenuItem::with_id(app, "show", "显示 Oink", true, None::<&str>)?;
    let send = MenuItem::with_id(app, "send", "文件传送区…", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出 Oink", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &send, &quit_item])?;
    let icon = app.default_window_icon().cloned().unwrap_or_else(|| {
        tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png")).expect("embedded tray icon decodes")
    });
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("Oink")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "send" => {
                if let Err(error) = open_view(app, "drop") {
                    tracing::warn!(%error, "could not open the file transfer window");
                }
            }
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)
}

#[tauri::command]
fn boot_info(state: State<'_, BackendState>) -> BootInfo {
    state.boot.clone()
}

#[tauri::command]
async fn startup_status(state: State<'_, BackendState>) -> Result<String, ()> {
    if state.ready.load(Ordering::Acquire) {
        Ok("ready".into())
    } else {
        Ok("stopped".into())
    }
}

#[tauri::command]
async fn startup_retry(state: State<'_, BackendState>) -> Result<(), ()> {
    if state.starting.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let data_dir = oink_foundation::paths::data_dir();
    let ready = ensure_backend(&data_dir);
    state.ready.store(ready, Ordering::Release);
    state.starting.store(false, Ordering::Release);
    Ok(())
}

#[tauri::command]
fn startup_details() -> String {
    let data_dir = oink_foundation::paths::data_dir();
    format!(
        "data: {}\nlogs: {}\nbackend: {}",
        data_dir.display(),
        oink_foundation::paths::log_dir().display(),
        match oink_agent::instance::is_running(&data_dir) {
            Some(true) => "running",
            Some(false) => "stopped",
            None => "unknown",
        }
    )
}

#[tauri::command]
async fn startup_open_logs() -> Result<(), String> {
    open_folder(oink_foundation::paths::log_dir())
}

#[tauri::command]
fn startup_open_services() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn frontend_error(message: String) {
    tracing::warn!(%message, "frontend script error");
}

#[tauri::command]
fn frontend_notice(code: String) {
    tracing::info!(%code, "frontend notice");
}

#[tauri::command]
async fn api_call(
    _window: tauri::WebviewWindow,
    state: State<'_, BackendState>,
    request: Value,
) -> Result<Reply, ApiError> {
    let request: Request = serde_json::from_value(request).map_err(|error| ApiError::InvalidState {
        message: format!("invalid backend request: {error}"),
    })?;
    if !state.ready.load(Ordering::Acquire) {
        return Err(ApiError::Unavailable {
            message: "后台服务尚未启动".into(),
        });
    }
    let api = state.api.clone().ok_or_else(|| ApiError::Unavailable {
        message: "后台服务不可用".into(),
    })?;
    tauri::async_runtime::spawn_blocking(move || oink_agent::api::dispatch(api.as_ref(), request))
        .await
        .map_err(|error| ApiError::Unavailable {
            message: error.to_string(),
        })?
}

#[tauri::command]
async fn shell_open(app: AppHandle, view: String) -> Result<(), String> {
    if view == "quit" {
        quit(&app);
        return Ok(());
    }
    open_view(&app, &view).map_err(|error| error.to_string())
}

#[tauri::command]
fn shell_close(app: AppHandle, window: tauri::WebviewWindow) {
    if window.label() == "main" {
        let has_tray = app
            .state::<BackendState>()
            .tray
            .lock()
            .map(|tray| tray.is_some())
            .unwrap_or(false);
        if has_tray {
            let _ = window.hide();
        } else {
            quit(&app);
        }
    } else {
        let _ = window.close();
    }
}

#[tauri::command]
fn shell_ready() {}

#[tauri::command]
fn shell_titlebar_center() -> Option<f64> {
    None
}

#[tauri::command]
fn shell_start_title_drag(window: tauri::WebviewWindow) -> Result<(), String> {
    window.start_dragging().map_err(|error| error.to_string())
}

#[tauri::command]
fn shell_resize_panel(window: tauri::WebviewWindow, width: f64, height: f64) -> Result<(), String> {
    window
        .set_size(tauri::LogicalSize::new(width, height))
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn shell_show_panel(app: AppHandle) -> Result<(), String> {
    open_view(&app, "panel").map_err(|error| error.to_string())
}

#[tauri::command]
fn shell_quit(app: AppHandle) -> Result<(), String> {
    quit(&app);
    Ok(())
}

fn quit(app: &AppHandle) {
    let remote = app.state::<BackendState>().remote.clone();
    std::thread::spawn(move || {
        let _ = remote.request_stop();
    });
    app.exit(0);
}

#[tauri::command]
fn shell_open_url(url: String) -> Result<(), String> {
    let parsed = tauri::Url::parse(&url).map_err(|_| "invalid URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("invalid URL".into());
    }
    spawn_open(parsed.as_str())
}

#[tauri::command]
fn read_attribution(app: AppHandle, path: String) -> Result<String, String> {
    let allowed = matches!(
        path.as_str(),
        "third-party-licenses.json" | "THIRD_PARTY_LICENSES.md" | "NOTICE" | "LICENSE" | "LICENSE-ADDITIONAL-TERMS.md"
    ) || (path.starts_with("licenses/texts/") && path.ends_with(".txt"));
    if !allowed
        || Path::new(&path)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err("invalid attribution path".into());
    }
    let root = app.path().resource_dir().map_err(|error| error.to_string())?;
    std::fs::read_to_string(root.join(path)).map_err(|error| error.to_string())
}

#[tauri::command]
fn open_cache_folder() -> Result<(), String> {
    open_folder(oink_foundation::paths::cache_dir())
}

#[tauri::command]
fn open_diagnostics_folder() -> Result<(), String> {
    open_folder(oink_foundation::paths::log_dir())
}

#[tauri::command]
fn shell_set_status_icon(state: State<'_, BackendState>, visible: bool) -> Result<(), String> {
    if let Some(tray) = state.tray.lock().unwrap_or_else(|error| error.into_inner()).as_ref() {
        tray.set_visible(visible).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn shell_set_log_level(_level: String) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn shell_set_language(_language: String) {}

#[tauri::command]
fn shell_alignment_haptic() {}

#[tauri::command]
fn shell_sponsor_list() -> Option<Vec<Value>> {
    None
}

#[tauri::command]
fn live_views(_window: tauri::WebviewWindow, _views: Value) {}

fn open_folder(path: PathBuf) -> Result<(), String> {
    spawn_open(&path.to_string_lossy())
}

fn spawn_open(target: &str) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}
