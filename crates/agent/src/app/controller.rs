//! The main-thread event loop that owns the tao window, the wry webview and the tray icon.

use super::annotate::OverlayManager;
use super::bar::{BarIpc, SessionBar};
use super::privacy::PrivacyManager;
use super::{
    branding_json, dispatch_connect, dispatch_disconnect, dispatch_send, key_fingerprint,
    request_reenroll, set_proxy, AppEvent, AppOptions, ConnectRequest, ConnectUi,
};
use crate::baked;
use crate::branding;
use anyhow::{Context, Result};
use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use protocol::channel::ChatParty;
use protocol::common::DeviceMode;
use protocol::config::LocalOverrides;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use tray_icon::{TrayIconBuilder, TrayIconEvent};
use wry::WebViewBuilder;

const INDEX: &str = include_str!("assets/index.html");
const CSS: &str = include_str!("assets/app.css");
const JS: &str = include_str!("assets/app.js");

/// Compose the single-file HTML (CSS + JS inlined) so no custom protocol / external origin is
/// involved — identical behaviour on WKWebView and WebView2.
fn page_html() -> String {
    INDEX
        .replace(
            "<link rel=\"stylesheet\" href=\"app://assets/app.css\" />",
            &format!("<style>{CSS}</style>"),
        )
        .replace(
            "<script src=\"app://assets/app.js\"></script>",
            &format!("<script>{JS}</script>"),
        )
}

/// Menu item ids.
const ID_OPEN: &str = "open";
const ID_CHAT: &str = "chat";
const ID_END: &str = "end";
const ID_QUIT: &str = "quit";
const ID_STATUS: &str = "status";

struct Controller {
    webview: wry::WebView,
    window: tao::window::Window,
    ready: bool,
    /// Buffered JS evaluated once the page reports ready.
    pending: Vec<String>,
    // last-known state, replayed to the page on (re)ready
    session_active: bool,
    /// Remote control paused by the device user (session bar switch).
    control_paused: bool,
    operator: String,
    transcript: Vec<(ChatParty, String, u64)>,
    console_connected: bool,
    device: (String, String),
    /// Last policy JSON pushed from the hub (replayed to the page on ready).
    policy: String,
    opts: AppOptions,
    /// Console this agent is enrolled with (set by the hub; the trailer is only a fallback).
    console_url: String,
    /// Last permission state pushed to the page (`(screen, accessibility)`).
    permissions: Option<(bool, bool)>,
    /// The Connect screen as last shown (`ConnectUi::Show`), while enrollment is pending.
    connect_form: Option<ConnectUi>,
    /// Progress on top of the form (`Busy` / `Failed`), replayed after it on ready.
    connect_progress: Option<ConnectUi>,
    /// Branded session bar (created on the first session).
    bar: Option<SessionBar>,
    /// Operator annotation overlays (one per display, lazily created).
    overlays: OverlayManager,
    /// Privacy-screen windows (one per display while engaged).
    privacy: PrivacyManager,
    location: crate::platform::ExeLocation,
    end_item: MenuItem,
    chat_item: MenuItem,
    status_item: MenuItem,
    tray: tray_icon::TrayIcon,
}

impl Controller {
    fn eval(&mut self, js: String) {
        if self.ready {
            let _ = self.webview.evaluate_script(&js);
        } else {
            self.pending.push(js);
        }
    }

    fn on_ready(&mut self) {
        if self.ready {
            return;
        }
        self.ready = true;
        let mut js = String::new();
        js.push_str(&format!("window.__app.setBranding({});", branding_json()));
        js.push_str(&format!(
            "window.__app.setAbout({},{});",
            serde_json::json!(crate::AGENT_VERSION),
            serde_json::json!(baked::get()
                .map(|b| key_fingerprint(&b.public_key))
                .unwrap_or_else(|| "unsigned build".to_string()))
        ));
        js.push_str(&format!(
            "window.__app.setInstallable({});",
            self.opts.installable
        ));
        js.push_str(&format!(
            "window.__app.setConsole({},{});",
            serde_json::json!(self.console_url),
            self.console_connected
        ));
        js.push_str(&format!(
            "window.__app.setDevice({},{});",
            serde_json::json!(self.device.0),
            serde_json::json!(self.device.1)
        ));
        if self.session_active {
            js.push_str(&format!(
                "window.__app.startSession({});",
                serde_json::json!(self.operator)
            ));
            if self.control_paused {
                js.push_str("window.__app.setControlPaused(true);");
            }
            for (from, text, ts) in &self.transcript {
                js.push_str(&push_js(*from, text, *ts));
            }
        } else {
            js.push_str("window.__app.endSession();");
        }
        if !self.policy.is_empty() {
            js.push_str(&format!("window.__app.setPolicy({});", self.policy));
        }
        js.push_str(&format!(
            "window.__app.setLocation({});",
            serde_json::json!({
                "movable": self.location.movable(),
                "translocated": self.location.translocated,
                "path": self.location.bundle.as_ref().map(|p| p.display().to_string()),
            })
        ));
        if let Some((screen, accessibility)) = self.permissions {
            js.push_str(&format!(
                "window.__app.setPermissions({});",
                serde_json::json!({ "supported": crate::platform::permissions_supported(), "screen": screen, "accessibility": accessibility })
            ));
        }
        for ui in self.connect_form.iter().chain(self.connect_progress.iter()) {
            js.push_str(&connect_js(ui));
        }
        // Developer aid for screenshots: open a specific screen at start.
        if let Ok(screen) = std::env::var("REMOTE_AGENT_START_SCREEN") {
            js.push_str(&format!(
                "window.__app.show({});",
                serde_json::json!(screen)
            ));
        }
        // Developer aid (debug builds): run a script file in the page once it is ready, to
        // drive the UI (fill forms, click) from an automated check.
        if cfg!(debug_assertions) {
            if let Some(script) = std::env::var_os("REMOTE_AGENT_DEV_SCRIPT")
                .and_then(|p| std::fs::read_to_string(p).ok())
            {
                js.push_str("setTimeout(function(){");
                js.push_str(&script);
                js.push_str("},0);");
            }
        }
        // Flush anything buffered before ready.
        let pending = std::mem::take(&mut self.pending);
        let _ = self.webview.evaluate_script(&js);
        for p in pending {
            let _ = self.webview.evaluate_script(&p);
        }
    }

    fn handle(&mut self, ev: AppEvent, target: &tao::event_loop::EventLoopWindowTarget<AppEvent>) {
        match ev {
            AppEvent::SessionStarted { operator } => {
                super::notify::prepare();
                self.session_active = true;
                self.control_paused = false;
                self.operator = operator.clone();
                self.transcript.clear();
                self.end_item.set_enabled(true);
                self.chat_item.set_enabled(true);
                self.refresh_tooltip();
                self.show_bar(target, &operator);
                self.eval(format!(
                    "window.__app.startSession({});",
                    serde_json::json!(operator)
                ));
            }
            AppEvent::SessionEnded => {
                super::notify::clear();
                self.session_active = false;
                self.control_paused = false;
                if self.overlays.clear_all() {
                    self.eval("window.__app.setAnnotations(false);".into());
                }
                // Belt and braces: the guard releases the screen itself, but a session that
                // ends must never leave a window up.
                self.privacy.disengage(crate::privacy::no_confirm());
                self.end_item.set_enabled(false);
                self.chat_item.set_enabled(false);
                self.refresh_tooltip();
                if let Some(bar) = self.bar.as_mut() {
                    bar.hide();
                }
                self.eval("window.__app.endSession();".into());
            }
            AppEvent::Chat { from, text, ts_ms } => {
                self.transcript.push((from, text.clone(), ts_ms));
                self.eval(push_js(from, &text, ts_ms));
                // A notification instead of pulling the window to the front: the person at the
                // device may be typing elsewhere. Opened as before when none can be shown.
                let view = super::notify::ChatView {
                    window_visible: self.window.is_visible(),
                    window_focused: self.window.is_focused(),
                    chat_screen: CURRENT_SCREEN.lock().as_str() == "chat",
                };
                if super::notify::should_notify(from, view)
                    && !super::notify::chat(&self.operator, &text)
                {
                    self.show(true);
                }
            }
            AppEvent::Show { chat } => self.show(chat),
            AppEvent::Hide => self.hide(),
            AppEvent::ConsoleStatus { connected } => {
                self.console_connected = connected;
                self.update_status_item();
                self.eval(format!(
                    "window.__app.setConsole({},{});",
                    serde_json::json!(self.console_url),
                    connected
                ));
            }
            AppEvent::ConsoleInfo { url } => {
                self.console_url = url;
                self.update_status_item();
                self.eval(format!(
                    "window.__app.setConsole({},{});",
                    serde_json::json!(self.console_url),
                    self.console_connected
                ));
            }
            AppEvent::Branding(json) => {
                self.apply_branding(&json);
            }
            AppEvent::Permissions {
                supported,
                screen,
                accessibility,
            } => {
                if self.permissions != Some((screen, accessibility)) {
                    self.permissions = Some((screen, accessibility));
                    self.eval(format!(
                        "window.__app.setPermissions({});",
                        serde_json::json!({ "supported": supported, "screen": screen, "accessibility": accessibility })
                    ));
                    self.refresh_tooltip();
                }
            }
            AppEvent::PermissionNeeded => {
                self.show(false);
                let _ = self
                    .webview
                    .evaluate_script("window.__app&&window.__app.show('home');");
            }
            AppEvent::Bar(msg) => self.on_bar(msg),
            AppEvent::ControlPaused { paused } => {
                self.control_paused = paused;
                if let Some(bar) = self.bar.as_mut() {
                    bar.set_paused(paused);
                }
                self.eval(format!("window.__app.setControlPaused({paused});"));
                self.refresh_tooltip();
            }
            AppEvent::TogglePause => {
                if self.session_active {
                    super::dispatch_pause(!self.control_paused);
                }
            }
            AppEvent::Annotate(ev) => {
                if self.overlays.apply(target, ev) {
                    self.eval(format!(
                        "window.__app.setAnnotations({});",
                        self.overlays.is_active()
                    ));
                }
            }
            AppEvent::AnnotationsEnded => {
                if self.overlays.clear_all() {
                    self.eval("window.__app.setAnnotations(false);".into());
                }
            }
            AppEvent::OverlayReady => { /* routed per window below */ }
            AppEvent::PrivacyEngage {
                info,
                displays,
                confirm,
            } => self.privacy.engage(target, info, displays, confirm),
            AppEvent::PrivacyDisengage { confirm } => self.privacy.disengage(confirm),
            AppEvent::PrivacyHeartbeat => self.privacy.heartbeat(),
            AppEvent::Privacy(msg) => self.privacy.on_ipc(msg),
            AppEvent::MoveResult { ok, message } => {
                self.eval(format!(
                    "window.__app.moveResult({},{});",
                    ok,
                    serde_json::json!(message)
                ));
            }
            AppEvent::DeviceInfo { name, id } => {
                self.device = (name.clone(), id.clone());
                self.eval(format!(
                    "window.__app.setDevice({},{});",
                    serde_json::json!(name),
                    serde_json::json!(id)
                ));
            }
            AppEvent::InstallResult { ok, message } => {
                if ok {
                    self.opts.installable = false;
                    self.eval("window.__app.setInstallable(false);".into());
                }
                self.eval(format!(
                    "window.__app.installResult({},{});",
                    ok,
                    serde_json::json!(message)
                ));
            }
            AppEvent::Policy(json) => {
                self.policy = json.clone();
                self.eval(format!("window.__app.setPolicy({json});"));
            }
            AppEvent::Connect(ui) => {
                match &ui {
                    ConnectUi::Show { .. } => {
                        self.connect_form = Some(ui.clone());
                        self.connect_progress = None;
                        // Not enrolled: no console, no device, no session possible.
                        self.console_connected = false;
                        self.device = (String::new(), String::new());
                        self.end_item.set_enabled(false);
                        self.chat_item.set_enabled(false);
                        // The user has to act; in app mode bring the window up (service mode
                        // stays in the tray, whose status line says what to do).
                        if self.opts.show_on_start {
                            self.show(false);
                        }
                    }
                    ConnectUi::Busy | ConnectUi::Failed { .. } => {
                        self.connect_progress = Some(ui.clone());
                    }
                    ConnectUi::Done => {
                        self.connect_form = None;
                        self.connect_progress = None;
                    }
                }
                self.update_status_item();
                self.refresh_tooltip();
                self.eval(connect_js(&ui));
            }
            AppEvent::UrlCheck { ok, message } => {
                self.eval(format!(
                    "window.__app.urlCheck({});",
                    serde_json::json!({ "ok": ok, "message": message })
                ));
            }
            AppEvent::Quit => { /* handled by the loop (shutdown request) */ }
            AppEvent::__Ready => self.on_ready(),
        }
    }

    /// Show the branded session bar (creating it on first use).
    fn show_bar(
        &mut self,
        target: &tao::event_loop::EventLoopWindowTarget<AppEvent>,
        operator: &str,
    ) {
        if self.bar.is_none() {
            match SessionBar::new(target, super::state_dir()) {
                Ok(b) => self.bar = Some(b),
                Err(e) => {
                    tracing::warn!("session bar unavailable: {e:#}");
                    return;
                }
            }
        }
        if let Some(bar) = self.bar.as_mut() {
            bar.show(operator);
        }
    }

    fn on_bar(&mut self, msg: BarIpc) {
        match msg {
            BarIpc::Ready => {
                if let Some(bar) = self.bar.as_mut() {
                    bar.on_ready();
                }
            }
            BarIpc::Open => self.show(false),
            BarIpc::End => dispatch_disconnect(),
            BarIpc::Pause => super::dispatch_pause(true),
            BarIpc::Resume => super::dispatch_pause(false),
            BarIpc::Collapse => {
                if let Some(bar) = self.bar.as_mut() {
                    bar.set_collapsed(true);
                }
            }
            BarIpc::Expand => {
                if let Some(bar) = self.bar.as_mut() {
                    bar.set_collapsed(false);
                }
            }
            BarIpc::Drag => {
                if let Some(bar) = self.bar.as_ref() {
                    bar.drag();
                }
            }
        }
    }

    /// Tray tooltip: product, session state, and a warning while Screen Recording is missing.
    fn refresh_tooltip(&self) {
        let product = branding::product_name();
        let mut text = if self.session_active && self.control_paused {
            format!(
                "{product} — Session active: {} is connected · remote control paused",
                self.operator
            )
        } else if self.session_active {
            format!("{product} — Session active: {} is connected", self.operator)
        } else {
            format!("{product} — No active session")
        };
        if matches!(self.permissions, Some((false, _))) {
            text = format!("{product} — Screen Recording permission required");
        }
        if self.connect_form.is_some() {
            text = format!("{product} — Not enrolled");
        }
        let _ = self.tray.set_tooltip(Some(text));
    }

    /// Status line of the tray menu: connected / disconnected and to which console.
    fn update_status_item(&self) {
        let host = console_host(&self.console_url);
        let text = if self.connect_form.is_some() {
            "Not connected — open to enroll".to_string()
        } else if self.console_connected {
            format!("Connected to {host}")
        } else if host.is_empty() {
            "Not connected".to_string()
        } else {
            format!("Disconnected from {host}")
        };
        self.status_item.set_text(text);
    }

    /// Re-brand everything the window owns: page, title, tray icon + tooltip, dock/window icon.
    fn apply_branding(&mut self, page_json: &str) {
        self.eval(format!("window.__app.setBranding({page_json});"));
        let product = branding::product_name();
        self.window.set_title(&product);
        self.refresh_tooltip();
        if let Some(bar) = self.bar.as_mut() {
            bar.rebrand();
        }
        self.privacy.rebrand();
        apply_tray_icon(&self.tray);
        apply_app_icons(&self.window);
    }

    fn show(&self, chat: bool) {
        self.window.set_visible(true);
        self.window.set_focus();
        if chat {
            let _ = self
                .webview
                .evaluate_script("window.__app&&window.__app.show('chat');");
        }
    }

    fn hide(&self) {
        self.window.set_visible(false);
    }
}

fn connect_js(ui: &ConnectUi) -> String {
    format!(
        "window.__app.setConnect({});",
        serde_json::to_string(ui).unwrap_or_else(|_| "{}".into())
    )
}

fn push_js(from: ChatParty, text: &str, ts_ms: u64) -> String {
    let from = match from {
        ChatParty::Operator => "operator",
        ChatParty::Device => "device",
    };
    format!(
        "window.__app.push({});",
        serde_json::json!({ "from": from, "text": text, "ts_ms": ts_ms })
    )
}

/// Run the application: builds the window/webview/tray, spawns `work` on a worker thread and
/// pumps the event loop on the calling (main) thread. Returns the worker's exit code.
pub fn run(work: impl FnOnce() -> i32 + Send + 'static, opts: AppOptions) -> i32 {
    #[cfg(target_os = "windows")]
    warn_without_webview2();
    // Handed to `build_and_run` by reference: it only takes the worker once the loop is about
    // to start, so a setup failure leaves it here for us to run without a UI.
    let mut work: Option<Worker> = Some(Box::new(work));
    match build_and_run(&mut work, opts) {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("app loop failed: {e:#}");
            // No window, webview or tray — a missing WebView2 runtime, no desktop to draw on,
            // a session with no window station. Run the agent headless rather than exiting
            // silently: an enrolled device stays reachable, which is the whole point of it.
            match work.take() {
                Some(work) => {
                    tracing::warn!("continuing without a UI");
                    work()
                }
                None => 0,
            }
        }
    }
}

/// Tell the person at the machine when the UI cannot possibly start, before it fails.
///
/// Every window here is a WebView2 surface. Windows 11 ships the runtime; Windows 10 usually
/// does not, and without it the agent falls back to running headless — from the desktop that
/// looks exactly like double-clicking the app and nothing happening. A dialog naming the
/// missing piece, with an offer to fetch it, beats a log line nobody reads.
#[cfg(target_os = "windows")]
fn warn_without_webview2() {
    if wry::webview_version().is_ok() {
        return;
    }
    tracing::error!("the Microsoft Edge WebView2 runtime is missing; the agent has no UI");
    // The service supervises a child in the user's session and would pop this dialog on every
    // restart; only an interactive launch asks.
    if std::env::var_os("REMOTE_AGENT_NO_UI_PROMPT").is_some() {
        return;
    }
    std::thread::spawn(|| {
        let product = branding::product_name();
        if crate::platform::windows::webview2_missing_dialog(&product) {
            // The Evergreen bootstrapper: a small downloader that installs the runtime.
            crate::platform::windows::open_url("https://go.microsoft.com/fwlink/p/?LinkId=2124703");
        }
    });
}

/// The agent worker, boxed so it can be handed back if the UI never starts.
type Worker = Box<dyn FnOnce() -> i32 + Send + 'static>;

fn build_and_run(work: &mut Option<Worker>, opts: AppOptions) -> Result<i32> {
    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let product = branding::product_name();
    // Tray-only app: the window never gets a taskbar button or Dock icon. It cannot be minimized
    // either (there would be nothing to restore it from); closing hides it to the tray.
    let builder = WindowBuilder::new()
        .with_title(&product)
        .with_inner_size(tao::dpi::LogicalSize::new(720.0, 520.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(560.0, 420.0))
        .with_minimizable(false)
        .with_visible(opts.show_on_start);
    #[cfg(target_os = "windows")]
    let builder = {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder.with_skip_taskbar(true)
    };
    let window = builder.build(&event_loop).context("creating app window")?;
    if hide_app_window_from_capture() {
        exclude_from_capture(&window);
    }
    apply_app_icons(&window);
    #[cfg(target_os = "macos")]
    crate::platform::macos::apply_debug_appearance();

    let ipc = move |req: wry::http::Request<String>| {
        let body = req.body();
        match serde_json::from_str::<IpcIn>(body) {
            Ok(IpcIn::Ready) => super::post(AppEvent::__Ready),
            Ok(IpcIn::Send { text }) => dispatch_send(text),
            Ok(IpcIn::Disconnect) => dispatch_disconnect(),
            Ok(IpcIn::PauseControl { paused }) => super::dispatch_pause(paused),
            Ok(IpcIn::OpenScreen { screen }) => *CURRENT_SCREEN.lock() = screen,
            Ok(IpcIn::SetOverrides { overrides }) => {
                super::dispatch_overrides(overrides.into_local());
            }
            Ok(IpcIn::Install) => spawn_install(),
            Ok(IpcIn::RequestPermission { which }) => {
                std::thread::spawn(move || {
                    match which.as_str() {
                        "screen" => {
                            crate::platform::request_screen_capture();
                        }
                        "accessibility" => {
                            crate::platform::request_accessibility();
                        }
                        _ => {}
                    }
                    post_permissions();
                });
            }
            Ok(IpcIn::OpenSettings { which }) => {
                let pane = if which == "accessibility" {
                    crate::platform::PrivacyPane::Accessibility
                } else {
                    crate::platform::PrivacyPane::ScreenCapture
                };
                crate::platform::open_privacy_settings(pane);
            }
            Ok(IpcIn::MoveToApplications) => {
                std::thread::spawn(|| {
                    let (ok, message) = match crate::platform::move_to_applications() {
                        Ok(m) => (true, m),
                        Err(e) => (false, format!("Move failed: {e:#}")),
                    };
                    super::post(AppEvent::MoveResult { ok, message });
                });
            }
            Ok(IpcIn::CheckUrl { server_url }) => {
                let (ok, message) = match crate::startup::validate_console_url(&server_url) {
                    Ok(_) => (true, String::new()),
                    Err(m) => (false, m),
                };
                super::post(AppEvent::UrlCheck { ok, message });
            }
            Ok(IpcIn::Connect {
                server_url,
                token,
                name,
            }) => dispatch_connect(ConnectRequest {
                server_url,
                token,
                name,
            }),
            Ok(IpcIn::Reenroll) => request_reenroll(),
            Err(e) => tracing::debug!("app IPC parse error: {e}"),
        }
    };

    let webview = WebViewBuilder::new()
        .with_html(page_html())
        .with_ipc_handler(ipc)
        .with_background_color((0, 0, 0, 0))
        .build(&window)
        .context("creating webview")?;

    // Tray icon + menu.
    let menu = Menu::new();
    let status_item = MenuItem::with_id(ID_STATUS, "Not connected", false, None);
    let open_item = MenuItem::with_id(ID_OPEN, "Open", true, None);
    let chat_item = MenuItem::with_id(ID_CHAT, "Open chat", false, None);
    let end_item = MenuItem::with_id(ID_END, "End session", false, None);
    let quit_item = MenuItem::with_id(ID_QUIT, "Quit", true, None);
    menu.append_items(&[
        &status_item,
        &PredefinedMenuItem::separator(),
        &open_item,
        &chat_item,
        &end_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ])
    .ok();
    let (tray_icon, tray_template) = tray_icon_for_platform();
    #[cfg(target_os = "macos")]
    crate::platform::macos::install_pause_hotkey();

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(format!("{product} — no active session"))
        .with_icon(tray_icon)
        .with_icon_as_template(tray_template)
        .build()
        .context("creating tray icon")?;

    // Everything fallible is up. Only now claim the UI loop: announcing it earlier would make
    // `app::is_running()` (and with it `privacy::support()`) report a live loop that will never
    // pump if construction above failed.
    set_proxy(event_loop.create_proxy());
    crate::platform::mark_main_loop_running();

    // Live re-branding: whenever the console branding changes, refresh the window.
    branding::on_change(|_| super::refresh_branding());

    // OS permission state: re-checked every 2 s (cheap TCC queries); the controller only
    // re-renders on change.
    if crate::platform::permissions_supported() {
        std::thread::Builder::new()
            .name("permissions".into())
            .spawn(|| loop {
                post_permissions();
                std::thread::sleep(std::time::Duration::from_secs(2));
            })
            .ok();
    }

    hide_from_dock(&event_loop);

    // Route tray + menu events into the loop via the proxy.
    let menu_rx = MenuEvent::receiver();
    let tray_rx = TrayIconEvent::receiver();

    let mut controller = Controller {
        webview,
        window,
        ready: false,
        pending: Vec::new(),
        session_active: false,
        control_paused: false,
        operator: String::new(),
        transcript: Vec::new(),
        console_connected: false,
        device: (String::new(), String::new()),
        policy: String::new(),
        opts,
        console_url: baked::get()
            .map(|b| b.config.server_url.clone())
            .unwrap_or_default(),
        permissions: None,
        connect_form: None,
        connect_progress: None,
        bar: None,
        overlays: OverlayManager::default(),
        privacy: PrivacyManager::default(),
        location: crate::platform::exe_location(),
        end_item,
        chat_item,
        status_item,
        tray,
    };

    // Worker thread runs the agent; it exits the process when done. Taken from the caller only
    // here, once the loop is guaranteed to start — see `run`.
    let worker_started = Arc::new(AtomicBool::new(false));
    let ws = Arc::clone(&worker_started);
    let mut work = work.take();

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;

        // Start the worker once the loop is live.
        if !ws.swap(true, Ordering::SeqCst) {
            if let Some(work) = work.take() {
                std::thread::Builder::new()
                    .name("agent".into())
                    .spawn(move || {
                        let code = work();
                        tracing::info!("agent worker finished with code {code}");
                        std::process::exit(code);
                    })
                    .expect("spawn agent worker");
            }
        }

        // Drain tray / menu events.
        while let Ok(ev) = menu_rx.try_recv() {
            match ev.id.as_ref() {
                ID_OPEN => controller.show(false),
                ID_CHAT => controller.show(true),
                ID_END => dispatch_disconnect(),
                // Clean shutdown: the worker ends the session and exits the process itself;
                // a backstop forces the exit if that takes too long.
                ID_QUIT => crate::shutdown::quit("tray quit"),
                _ => {}
            }
        }
        while let Ok(ev) = tray_rx.try_recv() {
            if let TrayIconEvent::DoubleClick { .. } = ev {
                controller.show(false);
            }
        }

        match event {
            Event::UserEvent(AppEvent::__Ready) => controller.on_ready(),
            Event::UserEvent(AppEvent::OverlayReady) => controller.overlays.mark_ready(),
            Event::UserEvent(AppEvent::Quit) => crate::shutdown::quit("app quit"),
            Event::UserEvent(ev) => controller.handle(ev, target),
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } => {
                let is_bar = controller.bar.as_ref().map(|b| b.window_id()) == Some(window_id);
                if is_bar
                    || controller.overlays.owns(window_id)
                    || controller.privacy.owns(window_id)
                {
                    // The bar, the overlays and the privacy screen have no close control; ignore.
                } else {
                    // Close hides the window; the session keeps running.
                    controller.hide();
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Moved(_),
                window_id,
                ..
            } => {
                if let Some(bar) = controller.bar.as_mut() {
                    if bar.window_id() == window_id && bar.is_visible() {
                        bar.moved();
                    }
                }
            }
            _ => {}
        }
    });
}

/// Screen the page shows (`chat`, `home`, …), as the page last reported it.
static CURRENT_SCREEN: parking_lot::Mutex<String> = parking_lot::Mutex::new(String::new());

/// JS → Rust IPC messages.
#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IpcIn {
    Ready,
    Send {
        text: String,
    },
    Disconnect,
    /// Session panel: pause / resume remote control.
    PauseControl {
        paused: bool,
    },
    OpenScreen {
        screen: String,
    },
    SetOverrides {
        overrides: UiOverrides,
    },
    Install,
    RequestPermission {
        which: String,
    },
    OpenSettings {
        which: String,
    },
    MoveToApplications,
    /// Connect screen: inline validation of the console URL field.
    CheckUrl {
        server_url: String,
    },
    /// Connect screen submitted.
    Connect {
        server_url: String,
        token: String,
        #[serde(default)]
        name: Option<String>,
    },
    /// Settings → "Enroll again".
    Reenroll,
}

/// The Settings toggles as the page reports them: each value is the *effective local choice*.
/// `require_approval = true` forces help-me; the `allow_*` values are the local allow decision.
/// Converted to a restrict-only [`LocalOverrides`] (a value that matches the console default
/// becomes `None`, since the local user can only tighten, never loosen).
#[derive(serde::Deserialize)]
struct UiOverrides {
    require_approval: bool,
    allow_input: bool,
    allow_audio: bool,
    allow_clipboard: bool,
    allow_file_transfer: bool,
    #[serde(default = "default_true")]
    allow_annotations: bool,
    #[serde(default = "default_true")]
    allow_privacy_screen: bool,
}

fn default_true() -> bool {
    true
}

impl UiOverrides {
    fn into_local(self) -> LocalOverrides {
        let restrict = |allow: bool| if allow { None } else { Some(false) };
        LocalOverrides {
            mode: if self.require_approval {
                Some(DeviceMode::HelpMe)
            } else {
                None
            },
            allow_input: restrict(self.allow_input),
            allow_audio: restrict(self.allow_audio),
            allow_clipboard: restrict(self.allow_clipboard),
            allow_file_transfer: restrict(self.allow_file_transfer),
            allow_annotations: restrict(self.allow_annotations),
            allow_privacy_screen: restrict(self.allow_privacy_screen),
        }
    }
}

/// Query the OS permissions and post them to the UI thread.
fn post_permissions() {
    super::post(AppEvent::Permissions {
        supported: crate::platform::permissions_supported(),
        screen: crate::platform::screen_capture_allowed(),
        accessibility: crate::platform::accessibility_allowed(),
    });
}

/// Elevate and install the service on a worker thread, reporting the result back to the UI.
fn spawn_install() {
    std::thread::spawn(|| {
        let (ok, message) = match crate::service::install_elevated() {
            Ok(msg) => (true, msg),
            Err(e) => (false, format!("Install failed: {e}")),
        };
        super::post(AppEvent::InstallResult { ok, message });
    });
}

/// Tray / menu-bar icon: a template (alpha-only) image on macOS so the system tints it for
/// light and dark menu bars; the coloured logo or a theme-aware glyph elsewhere.
fn tray_icon_for_platform() -> (tray_icon::Icon, bool) {
    #[cfg(target_os = "macos")]
    {
        // 36 px → rendered at 18 pt, crisp on Retina.
        let img = branding::template_icon(36);
        (
            tray_icon::Icon::from_rgba(img.data, img.width, img.height).expect("valid tray icon"),
            true,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let dark = crate::platform::dark_theme();
        let img = branding::tray_icon_colored(32, dark);
        (
            tray_icon::Icon::from_rgba(img.data, img.width, img.height).expect("valid tray icon"),
            false,
        )
    }
}

fn apply_tray_icon(tray: &tray_icon::TrayIcon) {
    let (icon, template) = tray_icon_for_platform();
    if let Err(e) = tray.set_icon_with_as_template(Some(icon), template) {
        tracing::debug!("tray icon update failed: {e}");
    }
}

/// Dock icon (macOS) / window + taskbar icon (Windows) from the branding logo or the default mark.
fn apply_app_icons(window: &tao::window::Window) {
    let icon = branding::dock_icon(256);
    #[cfg(target_os = "macos")]
    {
        let png = branding::encode_png(&branding::dock_icon(512));
        crate::platform::set_dock_icon(&png);
        let _ = (window, icon);
    }
    #[cfg(not(target_os = "macos"))]
    {
        match tao::window::Icon::from_rgba(icon.data, icon.width, icon.height) {
            Ok(i) => window.set_window_icon(Some(i)),
            Err(e) => tracing::debug!("window icon: {e}"),
        }
    }
}

/// `https://console.example.com:8443/` → `console.example.com:8443`.
fn console_host(url: &str) -> String {
    let s = url.trim();
    let s = s.split("://").nth(1).unwrap_or(s);
    s.split('/').next().unwrap_or("").to_string()
}

/// Whether to hide the *app window* from screen capture. Off unless asked for.
///
/// `WDA_EXCLUDEFROMCAPTURE` (and `sharingType = none`) hides a window from every capture path,
/// not just the operator's stream. When the person at the device views their own machine
/// through anything capture-based — Parsec, Sunshine, RDP, a Teams share — an excluded app
/// window is invisible to *them*, and the agent appears to start with nothing but a tray icon.
///
/// The session bar, the annotation overlays and the privacy screen stay excluded
/// unconditionally: there, not being captured is the guarantee rather than a nicety. For this
/// window the trade is the other way round — the operator glimpsing the device user's own
/// control panel costs little, being unable to reach it costs everything.
fn hide_app_window_from_capture() -> bool {
    std::env::var_os("REMOTE_AGENT_HIDE_APP_WINDOW").is_some()
}

/// Exclude our window from the screen capture the operator sees.
pub(super) fn exclude_from_capture(window: &tao::window::Window) {
    if std::env::var_os("REMOTE_AGENT_SHOW_WINDOWS").is_some() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::WindowExtMacOS;
        crate::platform::macos::exclude_ns_window_from_capture(window.ns_window());
    }
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        crate::platform::windows::exclude_hwnd_from_capture(window.hwnd());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = window;
    }
}

/// macOS: a menu-bar (accessory) app, never a Dock icon — also for a bare binary without the
/// bundle's `LSUIElement`. No-op elsewhere (Windows windows skip the taskbar when built).
fn hide_from_dock(target: &tao::event_loop::EventLoopWindowTarget<AppEvent>) {
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopWindowTargetExtMacOS};
        target.set_activation_policy_at_runtime(ActivationPolicy::Accessory);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = target;
    }
}
