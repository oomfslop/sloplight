//! Application state: one `Root` entity owns everything the window shows.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{App, ClipboardItem, Context, Entity, FocusHandle, Focusable, KeyDownEvent, Pixels, Point, Window, actions, prelude::*};

use crate::backend::{HostManager, ManagerEvent};
use gamestream::{Address, App as NvApp, AppKey, Host, Identity};
use crate::settings::Settings;
use crate::stream::{self, HelperEvent, StreamEvent, StreamProcess};
use crate::ui::{InputKind, TextInput, TextInputEvent, ToastKind};

actions!(
    sloplight,
    [Quit, OpenSettings, AddHost, Refresh, FocusFilter, ToggleInspector, CopyHostAddress, ToggleHiddenApps, QuickLaunch, LaunchOnHost, ShowHostWindows, Back, CloseWindow, SetupGuide, Troubleshooting, Discord, About]
);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Region {
    Sidebar,
    Grid,
}


/// Pairing in progress for one host, shown inline on its Details tab.
pub struct InlinePairing {
    pub uuid: String,
    pub pin: String,
    pub otp: bool,
    pub in_progress: bool,
    pub error: Option<String>,
    pub otp_pin: Entity<TextInput>,
    pub otp_pass: Entity<TextInput>,
    pub reveal: bool,
}

/// What an input dialog does with its text.
#[derive(Clone, Debug)]
pub enum InputPurpose {
    AddHost,
    Rename { uuid: String },
    EditAddresses { uuid: String },
    /// A new variant of `key`'s app, or a new name for the variant `key`
    VariantName { uuid: String, key: AppKey, duplicate: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    Main,
    Settings,
}

#[derive(Clone, Debug)]
pub enum ConfirmAction {
    QuitApp { uuid: String },
    QuitAndStart { uuid: String, next: AppKey },
    EndSessionAndStart { uuid: String, next: AppKey },
    RemoveHost { uuid: String },
    QuitWhileStreaming,
}

pub enum Dialog {
    Confirm {
        title: String,
        body: String,
        primary: String,
        danger: bool,
        action: ConfirmAction,
        /// A second, non-destructive way to proceed: label and action
        secondary: Option<(String, ConfirmAction)>,
    },
    Error {
        title: String,
        body: Vec<String>,
        details: String,
        permission: bool,
        host_uuid: Option<String>,
    },
    /// A single text field with Cancel / primary action (add host, rename).
    Input {
        purpose: InputPurpose,
        title: String,
        help: Option<String>,
        primary: String,
        input: Entity<TextInput>,
        in_progress: bool,
        error: Option<String>,
        /// The OS refused the connection (macOS Local Network permission).
        blocked_by_os: bool,
    },
}

#[derive(Clone, Debug)]
pub enum PopupKind {
    HostMenu(String),
    /// The ⌘I info popover for a host.
    HostInfo(String),
    AppMenu(String, AppKey),
    Dropdown(crate::views::settings::Dropdown),
}

pub struct Popup {
    pub kind: PopupKind,
    pub position: Point<Pixels>,
    pub highlighted: Option<usize>,
}

pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub text: String,
}

#[allow(dead_code)]
pub struct StreamState {
    pub process: StreamProcess,
    pub host_uuid: String,
    pub host_name: String,
    pub app: AppKey,
    pub app_name: String,
    pub is_resume: bool,
    pub stage: String,
    pub warnings: Vec<String>,
    pub connected: bool,
    pub quitting: bool,
    pub error_lines: Vec<String>,
    pub finished: bool,
    pub network_path_changed: bool,
}

pub struct PendingLaunch {
    pub uuid: String,
    pub app: AppKey,
}

pub struct AppSettingsScope {
    pub uuid: String,
    pub app: AppKey,
    pub app_name: String,
    /// What the entry's settings follow: the shared settings, or for a variant its app's
    pub base: Settings,
    pub base_name: Option<String>,
    /// `base` with the entry's overrides on top
    pub settings: Settings,
}

pub struct Root {
    pub focus_handle: FocusHandle,
    pub manager: Arc<HostManager>,
    pub identity: Arc<Identity>,
    pub settings: Settings,
    pub config_dir: PathBuf,
    pub hosts: Vec<Host>,
    pub selected_host: Option<String>,
    pub region: Region,
    pub grid_selected: Option<usize>,
    pub filter: Entity<TextInput>,
    pub details_more: bool,
    /// Content pane size from the last render, for popups anchored to the header.
    pub last_content_w: f32,
    pub last_body_h: f32,
    pub pairings: Vec<InlinePairing>,
    pub waking: std::collections::HashMap<String, Instant>,
    pub view: ViewMode,
    pub settings_view: crate::views::settings::SettingsViewState,
    /// The settings view shows this app's settings
    pub app_settings: Option<AppSettingsScope>,
    pub dialog: Option<Dialog>,
    pub popup: Option<Popup>,
    pub toasts: Vec<Toast>,
    pub next_toast_id: u64,
    pub stream: Option<StreamState>,
    /// Host and app of a stream waiting for the host's address to answer
    pub connecting: Option<(String, AppKey)>,
    pub stream_tx: UnboundedSender<StreamEvent>,
    /// App-window streaming: window list of the selected host and the streamed windows
    pub windows: crate::appwindows::WindowsState,
    /// The app launcher's list of the host it was opened for
    pub launchables: crate::launcher::LaunchablesState,
    pub launcher: Option<crate::views::launcher::LauncherState>,
    pub window_picker: Option<crate::views::window_picker::WindowPickerState>,
    pub desk_stream: Option<crate::appwindows::DeskStream>,
    pub desk_opening: Option<crate::appwindows::DeskOpening>,
    /// A launch from the launcher waiting for its window (the loader card)
    pub launch_pending: Option<crate::appwindows::PendingLaunch>,
    pub windows_tx: crate::appwindows::WindowsSender,
    /// Stops the "new host windows" watcher that runs while windows are streamed
    pub window_watch_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The host kept ready for window streaming (its card in the app grid),
    /// until Sloplight quits
    pub standby: Option<String>,
    /// Standing by for windows: when to try again after the desk stream failed
    pub standby_retry_at: Option<Instant>,
    pub standby_failures: u32,
    /// A regular stream waiting for the standby desk stream to end
    pub after_standby: Option<(String, AppKey)>,
    /// Local ports relaying to each host's web UI
    pub web_ui_ports: HashMap<String, u16>,
    /// The system-wide launcher shortcut, as registered
    pub hotkeys: [Option<crate::hotkey::HotKey>; 2],
    pub hotkey_bindings: [String; 2],
    /// Settings: the next keystroke becomes the launcher shortcut
    pub recording_hotkey: Option<crate::views::panel::PanelKind>,
    pub cache_dir: PathBuf,
    pub pending_launch: Option<PendingLaunch>,
    /// Launched (through the usual prompts) once the current stream has ended
    pub launch_after_stream: Option<PendingLaunch>,
    pub box_art_requested: HashSet<(String, i32)>,
    pub helper_path: Option<PathBuf>,
    pub window_active: bool,
    pub polling_paused: bool,
    pub inactivity_deadline: Option<Instant>,
    pub direct_launch_done: HashSet<String>,
    pub palette: Option<crate::views::palette::PaletteState>,
    pub startup: bool,
    pub filter_text: String,
    pub needs_focus: bool,
    pub pending_focus: Option<FocusHandle>,
    pub grid_columns: usize,
    pub pending_add_host: bool,
    /// Open the app launcher of this host at the next render (needs the window)
    pub pending_launcher: Option<String>,
    /// Open the window picker of this host at the next render
    pub pending_window_picker: Option<String>,
    /// `SLOPLIGHT_DEBUG_STATE`: open a UI state right after the first poll (for screenshots)
    pub debug_state: Option<String>,
    /// A press on the header that becomes a window move with the next pointer motion
    #[cfg(target_os = "linux")]
    pub header_pressed: bool,
    pub debug_state_applied: bool,
}

impl Root {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, config_dir: PathBuf, cache_dir: PathBuf, settings: Settings, identity: Arc<Identity>) -> Self {
        let (tx, rx) = unbounded::<ManagerEvent>();
        let manager = HostManager::new(config_dir.clone(), cache_dir.clone(), identity.clone(), tx, settings.enable_mdns);
        let (stream_tx, stream_rx) = unbounded::<StreamEvent>();
        let (windows_tx, windows_rx) = unbounded::<crate::appwindows::WindowsEvent>();
        let cache_dir_copy = cache_dir.clone();

        let filter = cx.new(|cx| TextInput::new(cx, "Filter apps", InputKind::Text));
        cx.subscribe(&filter, Self::on_filter_event).detach();

        let hosts = manager.snapshot();
        let selected_host = if hosts.iter().any(|h| h.uuid == settings.last_host_uuid) {
            Some(settings.last_host_uuid.clone())
        } else {
            hosts.first().map(|h| h.uuid.clone())
        };

        let settings_view = crate::views::settings::SettingsViewState::new(cx, &settings);
        let helper_path = stream::find_helper(&settings);
        if helper_path.is_none() {
            log::warn!("Streaming helper (moonlight binary) not found");
        }

        let mut root = Root {
            focus_handle: cx.focus_handle(),
            manager,
            identity,
            details_more: false,
            last_content_w: 776.,
            last_body_h: 584.,
            pairings: Vec::new(),
            waking: std::collections::HashMap::new(),
            settings,
            config_dir,
            hosts,
            selected_host,
            region: Region::Grid,
            grid_selected: None,
            filter,
            view: ViewMode::Main,
            settings_view,
            app_settings: None,
            dialog: None,
            popup: None,
            toasts: Vec::new(),
            next_toast_id: 1,
            stream: None,
            connecting: None,
            stream_tx,
            pending_launch: None,
            launch_after_stream: None,
            box_art_requested: HashSet::new(),
            windows: Default::default(),
            launchables: Default::default(),
            launcher: None,
            window_picker: None,
            desk_stream: None,
            desk_opening: None,
            launch_pending: None,
            windows_tx,
            window_watch_stop: None,
            standby: None,
            standby_retry_at: None,
            standby_failures: 0,
            after_standby: None,
            web_ui_ports: HashMap::new(),
            hotkeys: [None, None],
            hotkey_bindings: [String::new(), String::new()],
            recording_hotkey: None,
            cache_dir: cache_dir_copy,
            helper_path,
            window_active: true,
            polling_paused: false,
            inactivity_deadline: None,
            direct_launch_done: HashSet::new(),
            palette: None,
            startup: true,
            filter_text: String::new(),
            needs_focus: true,
            pending_focus: None,
            grid_columns: 5,
            pending_add_host: false,
            pending_launcher: None,
            pending_window_picker: None,
            debug_state: None,
            #[cfg(target_os = "linux")]
            header_pressed: false,
            debug_state_applied: false,
        };
        root.spawn_event_pumps(rx, stream_rx, cx);
        // The system-wide launcher shortcut
        let (hotkey_tx, mut hotkey_rx) = futures::channel::mpsc::unbounded();
        crate::hotkey::listen(hotkey_tx);
        cx.spawn(async move |this, cx| {
            while let Some(id) = hotkey_rx.next().await {
                let Some(kind) = crate::views::panel::PanelKind::from_index(id) else { continue };
                if this.update(cx, |root, cx| crate::views::panel::toggle(root, kind, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        root.sync_hotkey(cx);
        cx.spawn(async move |this, cx| {
            let mut windows_rx = windows_rx;
            while let Some(event) = windows_rx.next().await {
                if this.update(cx, |root, cx| root.on_windows_event(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        root.manager.start_polling();

        // Closing the only window quits the app there
        #[cfg(not(target_os = "macos"))]
        {
            let root = cx.entity();
            window.on_window_should_close(cx, move |window, cx| {
                root.update(cx, |root, cx| root.action_quit(&Quit, window, cx));
                false
            });
        }
        cx.observe_window_activation(window, |this, window, cx| {
            this.window_active = window.is_window_active();
            this.update_polling(cx);
        })
        .detach();
        cx.observe_window_bounds(window, |this, window, cx| {
            let b = window.bounds();
            this.settings.window_width = f32::from(b.size.width);
            this.settings.window_height = f32::from(b.size.height);
            let _ = cx;
        })
        .detach();
        cx.on_app_quit(|this, _cx| {
            this.settings.save(&this.config_dir);
            if let Some(stream) = &this.stream {
                stream.process.terminate();
            }
            futures::future::ready(())
        })
        .detach();
        root
    }

    fn spawn_event_pumps(&mut self, mut rx: UnboundedReceiver<ManagerEvent>, mut stream_rx: UnboundedReceiver<StreamEvent>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Some(event) = rx.next().await {
                if this.update(cx, |root, cx| root.on_manager_event(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Some(event) = stream_rx.next().await {
                if this.update(cx, |root, cx| root.on_stream_event(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Tick for toasts and the polling inactivity timer
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |root, cx| root.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        self.ensure_standby(cx);
        self.sync_hotkey(cx);
        let before = self.waking.len();
        self.waking.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        if self.waking.len() != before {
            cx.notify();
        }
        if let Some(deadline) = self.inactivity_deadline
            && Instant::now() >= deadline && !self.window_active && !self.polling_paused {
                self.manager.stop_polling();
                self.polling_paused = true;
                self.inactivity_deadline = None;
                cx.notify();
            }
    }

    /// Registers the system-wide shortcuts the settings name (none while one
    /// is being recorded, so pressing a current one records it)
    pub fn sync_hotkey(&mut self, cx: &mut Context<Self>) {
        for kind in crate::views::panel::PanelKind::ALL {
            let i = kind.index();
            let wanted = if self.recording_hotkey.is_some() { String::new() } else { kind.binding(&self.settings).clone() };
            if wanted == self.hotkey_bindings[i] {
                continue;
            }
            self.hotkeys[i] = None;
            self.hotkey_bindings[i] = wanted.clone();
            if wanted.is_empty() {
                continue;
            }
            match crate::hotkey::HotKey::register(&wanted, i as u32) {
                Ok(h) => self.hotkeys[i] = Some(h),
                Err(e) => self.toast(ToastKind::Warning, format!("Couldn't use {} as the {} shortcut: {e}", crate::hotkey::display(&wanted), kind.name()), cx),
            }
        }
    }

    /// Polls hosts again (paused while the window was in the background)
    pub fn resume_polling(&mut self) {
        if self.polling_paused {
            self.polling_paused = false;
            self.manager.start_polling();
        }
        if !self.window_active {
            self.inactivity_deadline = Some(Instant::now() + Duration::from_secs(5 * 60));
        }
    }

    fn update_polling(&mut self, cx: &mut Context<Self>) {
        if self.window_active {
            self.inactivity_deadline = None;
            if self.polling_paused {
                self.polling_paused = false;
                self.manager.start_polling();
            }
        } else if self.stream.is_some() {
            // Streaming: stop polling right away like the Qt app does when hidden
            if !self.polling_paused {
                self.manager.stop_polling();
                self.polling_paused = true;
            }
        } else if self.inactivity_deadline.is_none() {
            self.inactivity_deadline = Some(Instant::now() + Duration::from_secs(5 * 60));
        }
        cx.notify();
    }

    // ------------------------------------------------------------ helpers

    pub fn selected(&self) -> Option<&Host> {
        let uuid = self.selected_host.as_ref()?;
        self.hosts.iter().find(|h| &h.uuid == uuid)
    }

    pub fn host_by_uuid(&self, uuid: &str) -> Option<&Host> {
        self.hosts.iter().find(|h| h.uuid == uuid)
    }

    /// Apps of the selected host after the hidden filter and the text filter.
    /// Apps in grid order: visible ones first, then (when shown) the hidden
    /// ones, keeping the host's order within each group.
    pub fn visible_apps(&self) -> Vec<NvApp> {
        let Some(host) = self.selected() else { return Vec::new() };
        let filter = self.filter_text.clone();
        let matches = |a: &NvApp| filter.is_empty() || fuzzy_match(&a.name, &filter);
        let entries = host.app_entries();
        let mut out: Vec<NvApp> = entries.iter().filter(|a| !a.local.hidden && matches(a)).cloned().collect();
        if host.show_hidden_apps {
            out.extend(entries.into_iter().filter(|a| a.local.hidden && matches(a)));
        }
        out
    }

    /// How many of `visible_apps()` are not hidden (the hidden section starts there).
    pub fn visible_count(&self) -> usize {
        self.visible_apps().iter().filter(|a| !a.local.hidden).count()
    }

    /// Hidden apps on the selected host that match the filter, shown or not.
    pub fn hidden_matching(&self) -> usize {
        let Some(host) = self.selected() else { return 0 };
        let filter = self.filter_text.clone();
        host.app_entries().iter().filter(|a| a.local.hidden && (filter.is_empty() || fuzzy_match(&a.name, &filter))).count()
    }

    pub fn clamp_grid_selection(&mut self) {
        let n = self.visible_apps().len();
        self.grid_selected = match self.grid_selected {
            Some(_) if n == 0 => None,
            Some(i) => Some(i.min(n - 1)),
            None => None,
        };
    }

    pub fn save_settings(&mut self) {
        self.settings.last_host_uuid = self.selected_host.clone().unwrap_or_default();
        self.settings.save(&self.config_dir);
    }

    /// Whether the selected host has a browsable app grid.
    pub fn host_browsable(&self) -> bool {
        self.selected().map(|h| h.is_online() && h.is_paired() && h.is_supported_server_version && !(h.apps.is_empty() && h.app_list_error.is_some())).unwrap_or(false)
    }

    pub fn pairing_for(&self, uuid: &str) -> Option<&InlinePairing> {
        self.pairings.iter().find(|p| p.uuid == uuid)
    }

    pub fn toast(&mut self, kind: ToastKind, text: impl Into<String>, cx: &mut Context<Self>) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toasts.push(Toast { id, kind, text: text.into() });
        if self.toasts.len() > 2 {
            self.toasts.remove(0);
        }
        // Errors stay until dismissed
        if matches!(kind, ToastKind::Error | ToastKind::Warning) {
            cx.notify();
            return;
        }
        let ttl = 3;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(ttl)).await;
            this.update(cx, |root, cx| {
                root.toasts.retain(|t| t.id != id);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn copy_to_clipboard(&mut self, label: &str, value: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(value.to_string()));
        self.toast(ToastKind::Success, format!("Copied {label}"), cx);
    }

    pub fn select_host(&mut self, uuid: Option<String>, cx: &mut Context<Self>) {
        if self.selected_host != uuid {
            self.selected_host = uuid;
            self.grid_selected = None;
            self.details_more = false;
            if matches!(self.popup, Some(Popup { kind: PopupKind::HostInfo(_), .. })) {
                self.popup = None;
            }
            self.set_filter(String::new(), cx);
            self.save_settings();
            cx.notify();
        }
    }

    pub fn select_host_index(&mut self, index: usize, cx: &mut Context<Self>) {
        let order = self.sidebar_order();
        if let Some(uuid) = order.get(index) {
            self.select_host(Some(uuid.clone()), cx);
        }
    }

    /// Hosts in sidebar order: paired first (by name), then unpaired.
    pub fn sidebar_order(&self) -> Vec<String> {
        let mut paired: Vec<&Host> = self.hosts.iter().filter(|h| h.is_paired() || h.pair_state == gamestream::PairState::Unknown).collect();
        let mut unpaired: Vec<&Host> = self.hosts.iter().filter(|h| h.pair_state == gamestream::PairState::NotPaired).collect();
        paired.sort_by_cached_key(|h| h.name.to_lowercase());
        unpaired.sort_by_cached_key(|h| h.name.to_lowercase());
        paired.into_iter().chain(unpaired).map(|h| h.uuid.clone()).collect()
    }

    // ------------------------------------------------------------ manager events

    fn on_manager_event(&mut self, event: ManagerEvent, cx: &mut Context<Self>) {
        match event {
            ManagerEvent::HostsChanged | ManagerEvent::HostAdded { .. } | ManagerEvent::HostRemoved { .. } => {
                self.hosts = self.manager.snapshot();
                if self.debug_state.is_none() && !self.debug_state_applied
                    && let Ok(state) = std::env::var("SLOPLIGHT_DEBUG_STATE")
                        && self.selected().map(|h| h.state != gamestream::HostState::Unknown).unwrap_or(true) {
                            self.debug_state = Some(state);
                            self.debug_state_applied = true;
                        }
                if let ManagerEvent::HostAdded { uuid } = &event
                    && self.selected_host.is_none() {
                        self.selected_host = Some(uuid.clone());
                    }
                if let Some(sel) = &self.selected_host {
                    if !self.hosts.iter().any(|h| &h.uuid == sel) {
                        self.selected_host = self.sidebar_order().first().cloned();
                        self.grid_selected = None;
                    }
                } else if !self.hosts.is_empty() {
                    self.selected_host = self.sidebar_order().first().cloned();
                }
                let online: Vec<String> = self.hosts.iter().filter(|h| h.is_online()).map(|h| h.uuid.clone()).collect();
                self.waking.retain(|u, _| !online.contains(u));
                self.clamp_grid_selection();
                self.maybe_direct_launch(cx);
                self.try_pending_launch(cx);
                cx.notify();
            }
            ManagerEvent::AddCompleted { address, result } => {
                if let Some(Dialog::Input { purpose: InputPurpose::AddHost, in_progress, error, blocked_by_os, input, .. }) = &mut self.dialog {
                    *in_progress = false;
                    match result {
                        Ok(uuid) => {
                            self.dialog = None;
                            self.hosts = self.manager.snapshot();
                            self.select_host(Some(uuid), cx);
                            self.region = Region::Sidebar;
                            self.focus_main(cx);
                        }
                        Err(e) => {
                            log::warn!("Adding {address} failed: {}", e.message);
                            let mut msg = if e.port_blocked {
                                format!("Couldn't reach {address}. This network is blocking Moonlight.")
                            } else {
                                format!("Couldn't reach {address}: {}", e.message)
                            };
                            if e.resolution.is_some() {
                                msg.push('.');
                            }
                            *error = Some(msg);
                            *blocked_by_os = e.resolution.is_some();
                            input.update(cx, |t, cx| {
                                t.invalid = true;
                                t.disabled = false;
                                t.select_all_text(cx);
                            });
                        }
                    }
                }
                cx.notify();
            }
            ManagerEvent::PairingCompleted { uuid, error } => {
                self.hosts = self.manager.snapshot();
                match error {
                    None => {
                        self.pairings.retain(|p| p.uuid != uuid);
                        self.focus_main(cx);
                    }
                    Some(e) if e == crate::backend::manager::CANCELLED => self.pairings.retain(|p| p.uuid != uuid),
                    Some(e) => {
                        if let Some(p) = self.pairings.iter_mut().find(|p| p.uuid == uuid) {
                            p.in_progress = false;
                            p.error = Some(e);
                        } else {
                            self.toast(ToastKind::Warning, e, cx);
                        }
                    }
                }
                cx.notify();
            }
            ManagerEvent::QuitCompleted { uuid, keep_app, error } => {
                self.hosts = self.manager.snapshot();
                if let Some(e) = error {
                    let name = self.host_by_uuid(&uuid).and_then(|h| h.running_app().map(|a| a.name.clone())).unwrap_or_else(|| "the app".into());
                    self.pending_launch = None;
                    let title = if keep_app { format!("Couldn't end the {name} session") } else { format!("Couldn't quit {name}") };
                    self.dialog = Some(Dialog::Error { title, body: vec![e.clone()], details: e, permission: false, host_uuid: Some(uuid) });
                } else {
                    self.try_pending_launch(cx);
                }
                cx.notify();
            }
            ManagerEvent::BoxArtLoaded { .. } => cx.notify(),
            ManagerEvent::AddressResolved { uuid, address } => {
                let Some((_, key)) = self.connecting.take_if(|(u, _)| *u == uuid) else { return };
                let Some(mut host) = self.host_by_uuid(&uuid).cloned() else { return };
                match address {
                    Some(address) => {
                        host.active_address = Some(address);
                        self.launch_stream(&host, &key, cx);
                    }
                    None => {
                        let tried = host.unique_addresses().iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
                        self.dialog = Some(Dialog::Error {
                            title: format!("Couldn't reach {}", host.name),
                            body: vec![format!("It didn't answer at any of its addresses ({tried}).")],
                            details: String::new(),
                            permission: false,
                            host_uuid: None,
                        });
                        cx.activate(true);
                    }
                }
                cx.notify();
            }
        }
    }

    /// Direct launch applies once, to the host that was selected when the app
    /// was last closed, as soon as its first poll has completed.
    fn maybe_direct_launch(&mut self, cx: &mut Context<Self>) {
        if !self.startup || self.stream.is_some() {
            return;
        }
        if std::env::var_os("SLOPLIGHT_DEBUG_STATE").is_some() {
            // Screenshot runs must not start a stream.
            self.startup = false;
            return;
        }
        let last = self.settings.last_host_uuid.clone();
        let Some(host) = self.host_by_uuid(&last).cloned() else {
            self.startup = false;
            return;
        };
        if host.state == gamestream::HostState::Unknown {
            return;
        }
        self.startup = false;
        if !host.is_online() || !host.is_paired() || host.apps.is_empty() || self.direct_launch_done.contains(&host.uuid) {
            return;
        }
        if host.current_game_id == 0
            && let Some(app) = host.direct_launch_app() {
                self.direct_launch_done.insert(host.uuid.clone());
                self.launch(&host.uuid, &app.key(), cx);
            }
    }

    // ------------------------------------------------------------ launching

    /// Starts or resumes an app, asking to quit a different running app first.
    pub fn launch(&mut self, uuid: &str, key: &AppKey, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid).cloned() else { return };
        if let Some(stream) = &self.stream {
            if stream.host_uuid == uuid && stream.app == *key {
                if let Some(pid) = stream.process.pid() {
                    crate::backend::platform::activate_app(pid);
                }
                return;
            }
            if stream.host_uuid != uuid {
                // The app streamed from the other host keeps running there
                self.launch_after_stream = Some(PendingLaunch { uuid: uuid.to_string(), app: key.clone() });
                self.cancel_stream(cx);
                return;
            }
        }
        if host.running_key().is_some_and(|running| running != *key) {
            if host.running_app().is_some_and(|a| !a.has_process) {
                self.confirm(ConfirmAction::QuitAndStart { uuid: uuid.to_string(), next: key.clone() }, cx);
                return;
            }
            let running = host.running_app().map(|a| a.name.clone()).unwrap_or_else(|| "the running app".into());
            let next = host.app(key).map(|a| a.name).unwrap_or_default();
            self.dialog = Some(Dialog::Confirm {
                title: format!("Quit {running} and start {next}?"),
                body: format!("Unsaved progress in {running} will be lost."),
                primary: "Quit and start".into(),
                danger: true,
                action: ConfirmAction::QuitAndStart { uuid: uuid.to_string(), next: key.clone() },
                secondary: host.keep_app_on_cancel.then(|| {
                    ("End session and start".to_string(), ConfirmAction::EndSessionAndStart { uuid: uuid.to_string(), next: key.clone() })
                }),
            });
            cx.notify();
            return;
        }
        self.start_stream(&host, key, cx);
    }

    pub(crate) fn start_stream(&mut self, host: &Host, key: &AppKey, cx: &mut Context<Self>) {
        // The standby desk stream gives way first
        if self.end_standby_for(&host.uuid, key, cx) || self.connecting.is_some() {
            return;
        }
        self.connecting = Some((host.uuid.clone(), key.clone()));
        self.manager.verify_address(&host.uuid);
        cx.notify();
    }

    fn launch_stream(&mut self, host: &Host, key: &AppKey, cx: &mut Context<Self>) {
        let Some(app) = host.app(key) else { return };
        let helper = self.helper_path.clone().or_else(|| stream::find_helper(&self.settings));
        let Some(helper) = helper else {
            self.dialog = Some(Dialog::Error {
                title: format!("Couldn't start {}", app.name),
                body: vec![
                    "The streaming helper (sloplight-stream) wasn't found.".into(),
                    "Reinstall Sloplight, or set its path in Settings > Advanced > Streaming helper.".into(),
                ],
                details: String::new(),
                permission: false,
                host_uuid: None,
            });
            cx.notify();
            return;
        };
        self.helper_path = Some(helper.clone());
        let is_resume = host.running_key().as_ref() == Some(key);
        match stream::start(&helper, &self.identity, host, &app, &self.settings, None, self.stream_tx.clone()) {
            Ok(process) => {
                self.stream = Some(StreamState {
                    process,
                    host_uuid: host.uuid.clone(),
                    host_name: host.name.clone(),
                    app: key.clone(),
                    app_name: app.name.clone(),
                    is_resume,
                    stage: String::new(),
                    warnings: Vec::new(),
                    connected: false,
                    quitting: false,
                    error_lines: Vec::new(),
                    finished: false,
                    network_path_changed: false,
                });
                self.popup = None;
                self.dialog = None;
            }
            Err(e) => {
                self.dialog = Some(Dialog::Error { title: format!("Couldn't start {}", app.name), body: vec![e.clone()], details: e, permission: false, host_uuid: None });
                cx.activate(true);
            }
        }
        cx.notify();
    }

    fn try_pending_launch(&mut self, cx: &mut Context<Self>) {
        if self.stream.is_some() || self.connecting.is_some() {
            return;
        }
        let Some(pending) = &self.pending_launch else { return };
        let Some(host) = self.host_by_uuid(&pending.uuid).cloned() else {
            self.pending_launch = None;
            return;
        };
        if host.current_game_id == 0 && host.pending_quit.is_none() {
            let key = pending.app.clone();
            self.pending_launch = None;
            self.start_stream(&host, &key, cx);
        }
    }

    pub fn cancel_stream(&mut self, cx: &mut Context<Self>) {
        self.connecting = None;
        if let Some(stream) = &self.stream {
            stream.process.terminate();
        }
        cx.notify();
    }

    fn on_stream_event(&mut self, event: StreamEvent, cx: &mut Context<Self>) {
        if event.window.is_some() {
            self.on_desk_stream_event(event, cx);
            return;
        }
        let Some(stream) = &mut self.stream else { return };
        if stream.host_uuid != event.host_uuid || stream.app.id != event.app_id {
            return;
        }
        match event.event {
            HelperEvent::Warnings { warnings } => stream.warnings = warnings,
            HelperEvent::StageStarting { stage } => stream.stage = format!("Starting {stage}…"),
            HelperEvent::StageFailed { stage, error_code, failing_ports } => {
                stream.error_lines.push(format!("Starting {stage} failed: Error {error_code}"));
                if !failing_ports.is_empty() {
                    stream.error_lines.push(format!("Check your firewall and port forwarding rules for port(s): {failing_ports}"));
                }
            }
            HelperEvent::ConnectionStarted => {
                stream.connected = true;
                let uuid = stream.host_uuid.clone();
                self.manager.note_app_running(&uuid, &stream.app);
                // Get out of the way of the stream window
                cx.hide();
            }
            HelperEvent::LaunchError { text } => stream.error_lines.push(text),
            HelperEvent::QuitStarting => {
                stream.quitting = true;
                stream.stage = format!("Quitting {}…", stream.app_name);
            }
            HelperEvent::NetworkPathChanged => stream.network_path_changed = true,
            HelperEvent::SessionFinished { port_test_result } => {
                stream.finished = true;
                if port_test_result != 0 && port_test_result != -1 && !stream.error_lines.is_empty() {
                    stream.error_lines.push("This network is blocking Moonlight. Streaming over the Internet may not work here.".into());
                }
            }
            HelperEvent::TestInput { .. } => {}
            HelperEvent::AppWindow { .. } => {}
            HelperEvent::Exited { code, stderr_tail } => {
                let stream = self.stream.take().unwrap();
                if stream.network_path_changed {
                    log::info!("Network path to {} changed, resuming {}", stream.host_name, stream.app_name);
                    if let Some(host) = self.host_by_uuid(&stream.host_uuid).cloned() {
                        self.start_stream(&host, &stream.app, cx);
                    }
                    cx.notify();
                    return;
                }
                if !stream.finished && stream.error_lines.is_empty() && code != Some(0) {
                    // Crashed or killed before reporting
                    if code.is_some() {
                        self.dialog = Some(Dialog::Error {
                            title: if stream.connected { "Stream ended".into() } else { format!("Couldn't start {}", stream.app_name) },
                            body: vec![format!("The streaming helper exited unexpectedly (code {}).", code.unwrap())],
                            details: stderr_tail,
                            permission: false,
                            host_uuid: Some(stream.host_uuid.clone()),
                        });
                    }
                } else if !stream.error_lines.is_empty() {
                    let permission = stream.error_lines.iter().any(|l| l.contains("403"));
                    let (title, body) = if permission {
                        (
                            format!("{} denied this request", stream.host_name),
                            vec!["This client doesn't have the \"Launch apps\" permission. Grant it in Apollo's web UI under the client list, then try again.".to_string()],
                        )
                    } else {
                        (if stream.connected { "Stream ended".to_string() } else { format!("Couldn't start {}", stream.app_name) }, stream.error_lines.clone())
                    };
                    let details = format!("{}\n\nHost: {}\nProfile: {}\n\n{}", stream.error_lines.join("\n"), stream.host_name, self.settings.profile_summary(true), stderr_tail);
                    self.dialog = Some(Dialog::Error { title, body, details, permission, host_uuid: Some(stream.host_uuid.clone()) });
                }
                // Select the app we just streamed
                if self.selected_host.as_deref() == Some(&stream.host_uuid) {
                    let apps = self.visible_apps();
                    self.grid_selected = apps.iter().position(|a| a.key() == stream.app);
                    self.region = Region::Grid;
                }
                cx.activate(true);
                self.focus_main(cx);
                self.manager.refresh();
                if self.polling_paused {
                    self.polling_paused = false;
                    self.manager.start_polling();
                }
                self.try_pending_launch(cx);
                if let Some(next) = self.launch_after_stream.take() {
                    self.launch(&next.uuid, &next.app, cx);
                }
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------ dialogs

    pub fn close_dialog(&mut self, cx: &mut Context<Self>) {
        self.dialog = None;
        self.focus_main(cx);
        cx.notify();
    }

    /// Returns keyboard focus to the main view on the next render.
    pub fn focus_main(&mut self, cx: &mut Context<Self>) {
        self.needs_focus = true;
        cx.notify();
    }

    pub fn confirm(&mut self, action: ConfirmAction, cx: &mut Context<Self>) {
        self.dialog = None;
        match action {
            ConfirmAction::QuitApp { uuid } => {
                self.manager.quit_running_app(&uuid, false);
            }
            ConfirmAction::QuitAndStart { uuid, next } => {
                self.pending_launch = Some(PendingLaunch { uuid: uuid.clone(), app: next });
                self.cancel_stream(cx);
                self.manager.quit_running_app(&uuid, false);
            }
            ConfirmAction::EndSessionAndStart { uuid, next } => {
                self.pending_launch = Some(PendingLaunch { uuid: uuid.clone(), app: next });
                self.cancel_stream(cx);
                self.manager.quit_running_app(&uuid, true);
            }
            ConfirmAction::RemoveHost { uuid } => {
                let name = self.host_by_uuid(&uuid).map(|h| h.name.clone()).unwrap_or_default();
                self.manager.delete_host(&uuid);
                self.toast(ToastKind::Info, format!("Removed {name}"), cx);
            }
            ConfirmAction::QuitWhileStreaming => {
                if let Some(s) = &self.stream {
                    s.process.terminate();
                }
                cx.quit();
            }
        }
        self.focus_main(cx);
        cx.notify();
    }

    fn new_otp_inputs(&self, cx: &mut Context<Self>) -> (Entity<TextInput>, Entity<TextInput>) {
        let otp_pin = cx.new(|cx| {
            let mut t = TextInput::new(cx, "PIN", InputKind::Numeric { decimal: false, negative: false });
            t.max_len = Some(4);
            t
        });
        let otp_pass = cx.new(|cx| TextInput::new(cx, "Passphrase (optional)", InputKind::Password));
        cx.subscribe(&otp_pin, Self::on_otp_pin_event).detach();
        cx.subscribe(&otp_pass, Self::on_otp_pass_event).detach();
        (otp_pin, otp_pass)
    }

    /// Starts standard PIN pairing; the PIN is shown inline on the Details tab.
    pub fn start_pin_pairing(&mut self, uuid: &str, cx: &mut Context<Self>) {
        if self.host_by_uuid(uuid).is_none() {
            return;
        }
        self.pairings.retain(|p| p.uuid != uuid);
        let pin = HostManager::generate_pin();
        self.manager.pair_host(uuid, pin.clone());
        let (otp_pin, otp_pass) = self.new_otp_inputs(cx);
        self.pairings.push(InlinePairing { uuid: uuid.to_string(), pin, otp: false, in_progress: true, error: None, otp_pin, otp_pass, reveal: false });
        self.select_host(Some(uuid.to_string()), cx);
        self.popup = None;
        cx.notify();
    }

    /// Shows the one-time-PIN form in the host's state panel.
    pub fn open_otp_pairing(&mut self, uuid: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_by_uuid(uuid).is_none() {
            return;
        }
        self.pairings.retain(|p| p.uuid != uuid);
        let (otp_pin, otp_pass) = self.new_otp_inputs(cx);
        let pin_focus = otp_pin.read(cx).focus_handle.clone();
        window.focus(&pin_focus, cx);
        self.pairings.push(InlinePairing { uuid: uuid.to_string(), pin: String::new(), otp: true, in_progress: false, error: None, otp_pin, otp_pass, reveal: false });
        self.select_host(Some(uuid.to_string()), cx);
        self.popup = None;
        cx.notify();
    }

    pub fn cancel_pairing(&mut self, uuid: &str, cx: &mut Context<Self>) {
        if self.pairing_for(uuid).map(|p| p.in_progress).unwrap_or(false) {
            self.manager.cancel_pairing(uuid);
        }
        self.pairings.retain(|p| p.uuid != uuid);
        self.focus_main(cx);
        cx.notify();
    }

    pub fn submit_otp(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(p) = self.pairings.iter_mut().find(|p| p.uuid == uuid && p.otp) else { return };
        let pin = p.otp_pin.read(cx).text().to_string();
        if pin.len() != 4 || !pin.chars().all(|c| c.is_ascii_digit()) || p.in_progress {
            return;
        }
        let pass = p.otp_pass.read(cx).text().to_string();
        p.in_progress = true;
        p.error = None;
        self.manager.pair_host_with_otp(uuid, pin, pass);
        cx.notify();
    }

    fn pairing_uuid_for_input(&self, input: &Entity<TextInput>) -> Option<String> {
        self.pairings.iter().find(|p| &p.otp_pin == input || &p.otp_pass == input).map(|p| p.uuid.clone())
    }

    fn on_otp_pin_event(&mut self, input: Entity<TextInput>, event: &TextInputEvent, cx: &mut Context<Self>) {
        let Some(uuid) = self.pairing_uuid_for_input(&input) else { return };
        match event {
            TextInputEvent::Submit => {
                if let Some(p) = self.pairing_for(&uuid) {
                    self.pending_focus = Some(p.otp_pass.read(cx).focus_handle.clone());
                    cx.notify();
                }
            }
            TextInputEvent::Escape => self.cancel_pairing(&uuid, cx),
            TextInputEvent::Changed => cx.notify(),
            _ => {}
        }
    }

    fn on_otp_pass_event(&mut self, input: Entity<TextInput>, event: &TextInputEvent, cx: &mut Context<Self>) {
        let Some(uuid) = self.pairing_uuid_for_input(&input) else { return };
        match event {
            TextInputEvent::Submit => self.submit_otp(&uuid, cx),
            TextInputEvent::Escape => self.cancel_pairing(&uuid, cx),
            _ => {}
        }
    }

    /// Opens the "Add host" dialog.
    pub fn open_add_host(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.view != ViewMode::Main {
            return;
        }
        if let Some(Dialog::Input { purpose: InputPurpose::AddHost, input, .. }) = &self.dialog {
            self.pending_focus = Some(input.read(cx).focus_handle.clone());
            return;
        }
        let input = cx.new(|cx| TextInput::new(cx, "192.168.1.20 or host:port", InputKind::Mono));
        cx.subscribe(&input, Self::on_input_dialog_event).detach();
        self.pending_focus = Some(input.read(cx).focus_handle.clone());
        self.dialog = Some(Dialog::Input {
            purpose: InputPurpose::AddHost,
            title: "Add host".into(),
            help: Some("IP address or host name. The port is only needed when it isn't 47989.".into()),
            primary: "Add".into(),
            input,
            in_progress: false,
            error: None,
            blocked_by_os: false,
        });
        self.popup = None;
        cx.notify();
    }

    fn on_input_dialog_event(&mut self, _input: Entity<TextInput>, event: &TextInputEvent, cx: &mut Context<Self>) {
        match event {
            TextInputEvent::Submit => self.submit_input_dialog(cx),
            TextInputEvent::Escape => self.close_dialog(cx),
            TextInputEvent::Changed => {
                if let Some(Dialog::Input { error, blocked_by_os, input, .. }) = &mut self.dialog {
                    *error = None;
                    *blocked_by_os = false;
                    input.update(cx, |t, _| t.invalid = false);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    /// Runs the primary action of the open input dialog.
    pub fn submit_input_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Input { purpose, input, in_progress, error, blocked_by_os, .. }) = &mut self.dialog else { return };
        let text = input.read(cx).text().trim().to_string();
        if *in_progress || (text.is_empty() && !matches!(purpose, InputPurpose::EditAddresses { .. })) {
            return;
        }
        match purpose.clone() {
            InputPurpose::AddHost => {
                *in_progress = true;
                *error = None;
                *blocked_by_os = false;
                input.update(cx, |t, _| t.disabled = true);
                self.manager.add_host_manually(&text);
            }
            InputPurpose::Rename { uuid } => {
                self.manager.rename_host(&uuid, text.clone());
                self.hosts = self.manager.snapshot();
                self.close_dialog(cx);
                self.toast(ToastKind::Success, format!("Renamed to {text}"), cx);
            }
            InputPurpose::VariantName { uuid, key, duplicate } => {
                self.close_dialog(cx);
                if duplicate {
                    let key = self.manager.add_app_variant(&uuid, &key, text);
                    self.hosts = self.manager.snapshot();
                    self.open_app_settings(&uuid, &key, cx);
                } else {
                    self.manager.rename_app_variant(&uuid, &key, text);
                }
            }
            InputPurpose::EditAddresses { uuid } => {
                let parts: Vec<&str> = text.split([',', ' ']).filter(|p| !p.is_empty()).collect();
                let mut addresses: Vec<Address> = Vec::new();
                for part in parts {
                    match Address::parse_user_input(part) {
                        Some(a) if !addresses.contains(&a) => addresses.push(a),
                        Some(_) => {}
                        None => {
                            *error = Some(format!("\"{part}\" doesn't look like a valid address."));
                            input.update(cx, |t, _| t.invalid = true);
                            cx.notify();
                            return;
                        }
                    }
                }
                self.manager.set_manual_addresses(&uuid, addresses);
                self.hosts = self.manager.snapshot();
                self.close_dialog(cx);
            }
        }
        cx.notify();
    }

    pub fn confirm_remove_host(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid) else { return };
        self.dialog = Some(Dialog::Confirm {
            title: format!("Remove {}?", host.name),
            body: "You'll need to pair again to use it.".into(),
            primary: "Remove".into(),
            danger: true,
            action: ConfirmAction::RemoveHost { uuid: uuid.to_string() },
            secondary: None,
        });
        self.popup = None;
        cx.notify();
    }

    pub fn confirm_quit_app(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid) else { return };
        if host.running_app().is_some_and(|a| !a.has_process) {
            self.confirm(ConfirmAction::QuitApp { uuid: uuid.to_string() }, cx);
            return;
        }
        let app = host.running_app().map(|a| a.name.clone()).unwrap_or_else(|| "the running app".into());
        self.dialog = Some(Dialog::Confirm {
            title: format!("Quit {app} on {}?", host.name),
            body: "Unsaved progress will be lost.".into(),
            primary: "Quit".into(),
            danger: true,
            action: ConfirmAction::QuitApp { uuid: uuid.to_string() },
            secondary: None,
        });
        self.popup = None;
        cx.notify();
    }

    pub fn wake(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let manager = self.manager.clone();
        let uuid_s = uuid.to_string();
        self.popup = None;
        self.waking.insert(uuid.to_string(), Instant::now());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let u = uuid_s.clone();
            let result = cx.background_executor().spawn(async move { manager.wake_host(&u) }).await;
            this.update(cx, |root, cx| {
                if let Err(e) = result {
                    root.waking.remove(&uuid_s);
                    root.toast(ToastKind::Error, e, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Settings view for one app: what changes there is the app's own
    pub fn open_app_settings(&mut self, uuid: &str, key: &AppKey, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid) else { return };
        let Some(app) = host.app(key) else { return };
        let parent = key.variant.as_ref().and_then(|_| host.app(&AppKey { id: key.id, variant: None }));
        let base = parent.as_ref().map_or_else(|| self.settings.clone(), |p| self.settings.with_overrides(&p.local.settings_overrides));
        self.app_settings = Some(AppSettingsScope {
            uuid: uuid.to_string(),
            app: key.clone(),
            app_name: app.name.clone(),
            base_name: parent.map(|p| p.name),
            settings: self.settings.with_overrides(&app.local.settings_overrides),
            base,
        });
        self.view = ViewMode::Settings;
        self.popup = None;
        if !crate::views::settings::section_shown(self, crate::views::settings::SECTIONS[self.settings_view.section].id) {
            self.settings_view.section = 0;
        }
        self.settings_view.open(self.app_settings.as_ref().map_or(&self.settings, |a| &a.settings), cx);
        self.focus_main(cx);
        cx.notify();
    }

    /// Settings view for every app (also on leaving the settings view)
    pub fn close_app_settings(&mut self, cx: &mut Context<Self>) {
        if self.app_settings.take().is_some() {
            self.settings_view.open(&self.settings, cx);
            cx.notify();
        }
    }

    /// The settings the settings view shows: an app's, or the shared ones
    pub fn edited_settings(&self) -> &Settings {
        self.app_settings.as_ref().map_or(&self.settings, |a| &a.settings)
    }

    pub fn edited_settings_mut(&mut self) -> &mut Settings {
        match &mut self.app_settings {
            Some(a) => &mut a.settings,
            None => &mut self.settings,
        }
    }

    /// An app's settings are kept as what differs from the shared ones
    pub fn save_edited_settings(&mut self) {
        match &self.app_settings {
            Some(a) => self.manager.set_app_settings_overrides(&a.uuid, &a.app, a.base.overrides_for(&a.settings)),
            None => self.save_settings(),
        }
    }

    pub fn start_rename(&mut self, uuid: &str, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid).cloned() else { return };
        let input = cx.new(|cx| {
            let mut t = TextInput::new(cx, host.name.clone(), InputKind::Text);
            t.set_text(host.name.clone(), cx);
            t.select_all_text(cx);
            t
        });
        cx.subscribe(&input, Self::on_input_dialog_event).detach();
        self.pending_focus = Some(input.read(cx).focus_handle.clone());
        self.dialog = Some(Dialog::Input {
            purpose: InputPurpose::Rename { uuid: uuid.to_string() },
            title: format!("Rename {}", host.name),
            help: None,
            primary: "Rename".into(),
            input,
            in_progress: false,
            error: None,
            blocked_by_os: false,
        });
        self.popup = None;
        cx.notify();
    }

    pub fn open_web_ui(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid) else { return };
        if !gamestream::apollo::has(host.apollo_permissions, gamestream::apollo::ADMIN) {
            self.toast(ToastKind::Error, format!("Turn on \"Allow web UI access\" for this Mac in {}'s web UI", host.name), cx);
            return;
        }
        let port = match self.web_ui_ports.get(uuid) {
            Some(port) => *port,
            None => match crate::backend::web_ui::start(self.manager.clone(), self.identity.clone(), uuid.to_string()) {
                Ok(port) => *self.web_ui_ports.entry(uuid.to_string()).or_insert(port),
                Err(e) => {
                    self.toast(ToastKind::Error, format!("Couldn't open the web UI: {e}"), cx);
                    return;
                }
            },
        };
        cx.open_url(&format!("http://127.0.0.1:{port}/"));
    }

    pub fn start_variant_name(&mut self, uuid: &str, key: &AppKey, duplicate: bool, cx: &mut Context<Self>) {
        let Some(app) = self.host_by_uuid(uuid).and_then(|h| h.app(key)) else { return };
        let input = cx.new(|cx| {
            let mut t = TextInput::new(cx, app.name.clone(), InputKind::Text);
            t.set_text(app.name.clone(), cx);
            t.select_all_text(cx);
            t
        });
        cx.subscribe(&input, Self::on_input_dialog_event).detach();
        self.pending_focus = Some(input.read(cx).focus_handle.clone());
        self.dialog = Some(Dialog::Input {
            purpose: InputPurpose::VariantName { uuid: uuid.to_string(), key: key.clone(), duplicate },
            title: if duplicate { format!("Duplicate {}", app.name) } else { format!("Rename {}", app.name) },
            help: None,
            primary: if duplicate { "Duplicate".into() } else { "Rename".into() },
            input,
            in_progress: false,
            error: None,
            blocked_by_os: false,
        });
        self.popup = None;
        cx.notify();
    }

    pub fn start_edit_addresses(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid).cloned() else { return };
        let text = host.manual_addresses.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
        let input = cx.new(|cx| {
            let mut t = TextInput::new(cx, "192.168.1.20, 100.64.0.5", InputKind::Mono);
            t.set_text(text, cx);
            t.select_all_text(cx);
            t
        });
        cx.subscribe(&input, Self::on_input_dialog_event).detach();
        self.pending_focus = Some(input.read(cx).focus_handle.clone());
        self.dialog = Some(Dialog::Input {
            purpose: InputPurpose::EditAddresses { uuid: uuid.to_string() },
            title: format!("Addresses for {}", host.name),
            help: Some("Comma-separated, tried in order after the LAN address found automatically. Use this for VPN addresses like Tailscale.".into()),
            primary: "Save".into(),
            input,
            in_progress: false,
            error: None,
            blocked_by_os: false,
        });
        self.popup = None;
        cx.notify();
    }

    /// Primary action for a host: open, pair or wake.
    pub fn activate_host(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host_by_uuid(uuid).cloned() else { return };
        self.select_host(Some(uuid.to_string()), cx);
        if host.is_online() {
            if !host.is_supported_server_version {
                return;
            }
            if host.is_paired() {
                if host.current_game_id == 0
                    && let Some(app) = host.direct_launch_app() {
                        self.launch(uuid, &app.key(), cx);
                        return;
                    }
                self.region = Region::Grid;
                if self.grid_selected.is_none() && !self.visible_apps().is_empty() {
                    self.grid_selected = Some(0);
                }
            } else if self.pairing_for(uuid).is_none() {
                self.start_pin_pairing(uuid, cx);
            }
        } else if !host.mac.is_empty() && !self.waking.contains_key(uuid) {
            self.wake(uuid, cx);
        }
        cx.notify();
    }

    // ------------------------------------------------------------ filter

    fn on_filter_event(&mut self, input: Entity<TextInput>, event: &TextInputEvent, cx: &mut Context<Self>) {
        match event {
            TextInputEvent::Changed => {
                self.filter_text = input.read(cx).text().to_string();
                let apps = self.visible_apps();
                self.grid_selected = if apps.is_empty() { None } else { Some(0) };
                cx.notify();
            }
            TextInputEvent::Submit => {
                let apps = self.visible_apps();
                if apps.len() == 1 {
                    if let Some(uuid) = self.selected_host.clone() {
                        self.launch(&uuid, &apps[0].key(), cx);
                    }
                } else if !apps.is_empty() {
                    self.grid_selected = Some(self.grid_selected.unwrap_or(0).min(apps.len() - 1));
                    self.region = Region::Grid;
                    self.focus_main(cx);
                }
            }
            TextInputEvent::Arrow(1) => {
                let apps = self.visible_apps();
                if !apps.is_empty() {
                    self.grid_selected = Some(self.grid_selected.unwrap_or(0).min(apps.len() - 1));
                    self.region = Region::Grid;
                    self.focus_main(cx);
                }
            }
            TextInputEvent::Escape => {
                self.set_filter(String::new(), cx);
                self.focus_main(cx);
            }
            _ => {}
        }
    }

    pub fn set_filter(&mut self, text: String, cx: &mut Context<Self>) {
        self.filter_text = text.clone();
        self.filter.update(cx, |f, cx| f.set_text(text, cx));
        let apps = self.visible_apps();
        self.grid_selected = if apps.is_empty() { None } else { Some(0) };
        cx.notify();
    }

    // ------------------------------------------------------------ keyboard

    pub fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let key = ks.key.as_str();
        let cmd = ks.modifiers.secondary(cx);

        // Settings: recording a system-wide shortcut (Esc: as it was, Delete: none)
        if let Some(kind) = self.recording_hotkey {
            let no_modifiers = !(ks.modifiers.platform || ks.modifiers.control || ks.modifiers.alt || ks.modifiers.shift);
            match key {
                "escape" if no_modifiers => self.recording_hotkey = None,
                "backspace" | "delete" if no_modifiers => {
                    self.recording_hotkey = None;
                    kind.binding_mut(&mut self.settings).clear();
                    self.save_settings();
                }
                _ => match crate::hotkey::binding_of(ks) {
                    Some(binding) => {
                        self.recording_hotkey = None;
                        // (one shortcut opens one thing)
                        for other in crate::views::panel::PanelKind::ALL {
                            if other != kind && *other.binding(&self.settings) == binding {
                                other.binding_mut(&mut self.settings).clear();
                            }
                        }
                        *kind.binding_mut(&mut self.settings) = binding;
                        self.save_settings();
                    }
                    // (needs Command, Control or Option: keep listening)
                    None => {}
                },
            }
            self.sync_hotkey(cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }

        // Text inputs handle their own keys
        if let Some(focused) = window.focused(cx)
            && focused != self.focus_handle {
                return;
            }

        if self.popup.is_some() {
            match key {
                "escape" => {
                    self.popup = None;
                    cx.notify();
                }
                "up" | "down" => {
                    let count = self.popup_entry_count(cx);
                    if let Some(p) = &mut self.popup {
                        let delta: isize = if key == "up" { -1 } else { 1 };
                        let cur = p.highlighted.map(|h| h as isize).unwrap_or(-1);
                        if count > 0 {
                            p.highlighted = Some(((cur + delta).rem_euclid(count as isize)) as usize);
                        }
                    }
                    cx.notify();
                }
                "enter" => self.activate_popup_entry(window, cx),
                _ => {}
            }
            cx.stop_propagation();
            return;
        }

        if self.launcher.as_ref().is_some_and(|l| l.panel.is_none()) {
            crate::views::launcher::handle_key(self, event, window, cx);
            cx.stop_propagation();
            return;
        }
        if self.window_picker.as_ref().is_some_and(|p| p.panel.is_none()) {
            crate::views::window_picker::handle_key(self, event, window, cx);
            cx.stop_propagation();
            return;
        }
        if self.palette.is_some() {
            crate::views::palette::handle_key(self, event, window, cx);
            cx.stop_propagation();
            return;
        }

        if self.dialog.is_some() {
            match key {
                "escape" => self.close_dialog(cx),
                "enter" => self.dialog_primary(window, cx),
                _ => {}
            }
            cx.stop_propagation();
            return;
        }

        // Inline pairing: copy the PIN, cancel with Esc
        if let Some(p) = self.selected_host.as_ref().and_then(|u| self.pairing_for(u)) {
            let uuid = p.uuid.clone();
            let pin = p.pin.clone();
            if cmd && key == "c" && !p.otp {
                self.copy_to_clipboard("PIN", &pin, cx);
                return;
            }
            if key == "escape" {
                self.cancel_pairing(&uuid, cx);
                return;
            }
        }

        if self.view == ViewMode::Settings {
            crate::views::settings::handle_key(self, event, window, cx);
            return;
        }

        // Cmd+1..9 select host
        if cmd && key.len() == 1 && key.as_bytes()[0].is_ascii_digit() && key != "0" {
            let n = (key.as_bytes()[0] - b'1') as usize;
            self.select_host_index(n, cx);
            self.region = Region::Grid;
            return;
        }
        if cmd && (key == "[" || key == "]") {
            let order = self.sidebar_order();
            if let Some(cur) = self.selected_host.as_ref().and_then(|s| order.iter().position(|u| u == s)) {
                let next = if key == "[" { (cur + order.len() - 1) % order.len() } else { (cur + 1) % order.len() };
                self.select_host_index(next, cx);
            }
            return;
        }
        if cmd && key == "backspace" {
            match self.region {
                Region::Sidebar => {
                    if let Some(uuid) = self.selected_host.clone() {
                        self.confirm_remove_host(&uuid, cx);
                    }
                }
                _ => {
                    if let Some(host) = self.selected().cloned()
                        && host.current_game_id != 0 {
                            self.confirm_quit_app(&host.uuid, cx);
                        }
                }
            }
            return;
        }
        if cmd {
            return;
        }

        // State panel: Esc cancels a pairing in progress, ⏎ runs the primary action
        if !self.host_browsable() {
            if let Some(uuid) = self.selected_host.clone() {
                if key == "escape" && self.pairing_for(&uuid).is_some() {
                    self.cancel_pairing(&uuid, cx);
                    return;
                }
                if key == "enter" && !ks.modifiers.shift {
                    self.run_primary_action(window, cx);
                    cx.notify();
                    return;
                }
            }
        }
        match self.region {
            Region::Sidebar => self.sidebar_key(key, ks.modifiers.shift, window, cx),
            Region::Grid => self.grid_key(event, window, cx),
        }
    }

    fn sidebar_key(&mut self, key: &str, _shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.sidebar_order();
        let cur = self.selected_host.as_ref().and_then(|s| order.iter().position(|u| u == s));
        match key {
            "up" | "down" | "home" | "end" => {
                if order.is_empty() {
                    return;
                }
                let next = match key {
                    "up" => cur.map(|c| c.saturating_sub(1)).unwrap_or(0),
                    "down" => cur.map(|c| (c + 1).min(order.len() - 1)).unwrap_or(0),
                    "home" => 0,
                    _ => order.len() - 1,
                };
                self.select_host_index(next, cx);
            }
            "enter" => {
                if let Some(uuid) = self.selected_host.clone() {
                    self.activate_host(&uuid, cx);
                }
            }
            "right" | "tab" => {
                self.region = Region::Grid;
                cx.notify();
            }
            "f2" => {
                if let Some(uuid) = self.selected_host.clone() {
                    self.start_rename(&uuid, window, cx);
                }
            }
            "delete" => {
                if let Some(uuid) = self.selected_host.clone() {
                    self.confirm_remove_host(&uuid, cx);
                }
            }
            "menu" | "f10" => {
                if let Some(uuid) = self.selected_host.clone() {
                    self.popup = Some(Popup { kind: PopupKind::HostMenu(uuid), position: window.mouse_position(), highlighted: Some(0) });
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn grid_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let key = ks.key.as_str();
        let apps = self.visible_apps();
        let cols = self.grid_columns.max(1);
        let n = apps.len();
        let sel = self.grid_selected;
        let set = |this: &mut Self, idx: usize, cx: &mut Context<Self>| {
            if n > 0 {
                this.grid_selected = Some(idx.min(n - 1));
                cx.notify();
            }
        };
        match key {
            "left" => match sel {
                Some(i) if i % cols > 0 => set(self, i - 1, cx),
                Some(_) | None => {
                    if sel.is_none() && n > 0 {
                        set(self, 0, cx);
                    } else {
                        self.region = Region::Sidebar;
                        cx.notify();
                    }
                }
            },
            "right" => match sel {
                Some(i) if i + 1 < n => set(self, i + 1, cx),
                None => set(self, 0, cx),
                _ => {}
            },
            "up" | "down" => {
                // Two wraps (visible, hidden) with their own rows; ↑/↓ cross the
                // section break keeping the column.
                let split = self.visible_count().min(n);
                let section = |i: usize| if i < split { (0usize, split) } else { (split, n - split) };
                match sel {
                    None => set(self, 0, cx),
                    Some(i) => {
                        let (st, len) = section(i);
                        let local = i - st;
                        let (row, col) = (local / cols, local % cols);
                        let rows = len.div_ceil(cols);
                        let target = if key == "up" {
                            if row > 0 {
                                Some(i - cols)
                            } else if st > 0 {
                                // top of hidden section → last row of visible, same column
                                let last_row = (split - 1) / cols;
                                Some((last_row * cols + col).min(split - 1))
                            } else {
                                None
                            }
                        } else if row + 1 < rows {
                            Some((i + cols).min(st + len - 1))
                        } else if st == 0 && split < n {
                            // bottom of visible section → first row of hidden, same column
                            Some((split + col).min(n - 1))
                        } else {
                            None
                        };
                        if let Some(t) = target {
                            set(self, t, cx);
                        }
                    }
                }
            }
            "home" => set(self, 0, cx),
            "end" => set(self, n.saturating_sub(1), cx),
            "pageup" => set(self, sel.unwrap_or(0).saturating_sub(cols * 3), cx),
            "pagedown" => set(self, sel.unwrap_or(0) + cols * 3, cx),
            "enter" => {
                if let (Some(i), Some(uuid)) = (sel, self.selected_host.clone()) {
                    if let Some(app) = apps.get(i) {
                        self.launch(&uuid, &app.key(), cx);
                    }
                } else if let Some(uuid) = self.selected_host.clone() {
                    self.activate_host(&uuid, cx);
                }
            }
            "tab" => {
                self.region = Region::Sidebar;
                cx.notify();
            }
            "escape" => {
                if self.stream.as_ref().map(|s| !s.connected).unwrap_or(false) {
                    self.cancel_stream(cx);
                } else if !self.filter_text.is_empty() {
                    self.set_filter(String::new(), cx);
                    self.grid_selected = None;
                } else {
                    self.grid_selected = None;
                }
                cx.notify();
            }
            "backspace" => {
                let text = self.filter_text.clone();
                if !text.is_empty() {
                    let mut chars = text.chars();
                    chars.next_back();
                    let t = chars.as_str().to_string();
                    self.set_filter(t, cx);
                }
            }
            "menu" | "f10" => {
                if let (Some(i), Some(uuid)) = (sel, self.selected_host.clone())
                    && let Some(app) = apps.get(i) {
                        self.popup = Some(Popup { kind: PopupKind::AppMenu(uuid, app.key()), position: window.mouse_position(), highlighted: Some(0) });
                        cx.notify();
                    }
            }
            _ => {
                // Type-to-filter
                if let Some(ch) = ks.key_char.as_ref().filter(|c| !c.is_empty() && !ks.modifiers.control && !ks.modifiers.alt)
                    && ch.chars().all(|c| !c.is_control()) {
                        let text = format!("{}{}", self.filter_text, ch);
                        self.set_filter(text, cx);
                    }
            }
        }
    }

    fn dialog_primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        match &self.dialog {
            Some(Dialog::Confirm { action, .. }) => {
                let action = action.clone();
                self.confirm(action, cx);
            }
            Some(Dialog::Error { .. }) => self.close_dialog(cx),
            Some(Dialog::Input { .. }) => self.submit_input_dialog(cx),
            _ => {}
        }
    }

    /// Development aid: `SLOPLIGHT_DEBUG_STATE=settings|settings:N|dropdown:res|dropdown:fps|inspector|pairing|otp|add-host|error|confirm|palette|launcher|windows|host-menu|app-menu|toast`.
    pub fn apply_debug_state(&mut self, state: &str, window: &mut Window, cx: &mut Context<Self>) {
        let uuid = self.selected_host.clone().unwrap_or_default();
        match state.split(':').next().unwrap_or("") {
            "settings" => {
                self.view = ViewMode::Settings;
                self.app_settings = None;
                self.settings_view.open(&self.settings, cx);
                if let Some(n) = state.split(':').nth(1).and_then(|n| n.parse::<usize>().ok()) {
                    self.settings_view.section = n;
                }
            }
            "dropdown" => {
                self.view = ViewMode::Settings;
                self.app_settings = None;
                self.settings_view.open(&self.settings, cx);
                let kind = match state.split(':').nth(1).unwrap_or("res") {
                    "fps" => crate::views::settings::Dropdown::Fps,
                    _ => crate::views::settings::Dropdown::Resolution,
                };
                self.popup = Some(Popup { kind: PopupKind::Dropdown(kind), position: gpui::point(gpui::px(0.), gpui::px(0.)), highlighted: None });
            }
            "inspector" | "details" | "info" => self.open_host_info(cx),
            "pairing" => {
                let (otp_pin, otp_pass) = self.new_otp_inputs(cx);
                self.pairings.push(InlinePairing { uuid: uuid.clone(), pin: "4817".into(), otp: false, in_progress: true, error: None, otp_pin, otp_pass, reveal: false });
            }
            "otp" => self.open_otp_pairing(&uuid, window, cx),
            "add-host" => self.open_add_host(window, cx),
            "rename" => self.start_rename(&uuid, window, cx),
            "grid" => {
                self.region = Region::Grid;
                self.grid_selected = state.split(':').nth(1).and_then(|n| n.parse().ok()).or(Some(0));
                if state.ends_with(":none") {
                    self.grid_selected = None;
                    self.region = Region::Sidebar;
                }
            }
            "error" => {
                self.dialog = Some(Dialog::Error {
                    title: "Couldn't start Cyberpunk 2077".into(),
                    body: vec!["Starting RTSP handshake failed: Error 61".into(), "Check your firewall and port forwarding rules for port(s): TCP 48010, UDP 48000, UDP 48010".into()],
                    details: "details".into(),
                    permission: false,
                    host_uuid: Some(uuid.clone()),
                })
            }
            "confirm" => self.confirm_quit_app(&uuid, cx),
            "palette" => crate::views::palette::open(self, window, cx),
            "launcher" => self.pending_launcher = Some(uuid.clone()),
            "windows" => self.pending_window_picker = Some(uuid.clone()),
            "host-menu" => self.popup = Some(Popup { kind: PopupKind::HostMenu(uuid.clone()), position: gpui::point(gpui::px(120.), gpui::px(120.)), highlighted: Some(0) }),
            "app-menu" => {
                let key = self.visible_apps().first().map(|a| a.key()).unwrap_or_default();
                self.popup = Some(Popup { kind: PopupKind::AppMenu(uuid.clone(), key), position: gpui::point(gpui::px(400.), gpui::px(200.)), highlighted: Some(0) });
            }
            "toast" => {
                self.toast(ToastKind::Success, "Paired with desk-pc", cx);
                self.toast(ToastKind::Warning, "Wake-on-LAN packet sent to laptop", cx);
            }
            _ => {}
        }
        cx.notify();
    }

    // ------------------------------------------------------------ actions

    pub fn action_settings(&mut self, _: &OpenSettings, _window: &mut Window, cx: &mut Context<Self>) {
        self.view = if self.view == ViewMode::Settings { ViewMode::Main } else { ViewMode::Settings };
        self.popup = None;
        self.app_settings = None;
        self.settings_view.open(&self.settings, cx);
        self.focus_main(cx);
        cx.notify();
    }

    pub fn action_add_host(&mut self, _: &AddHost, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == ViewMode::Main && self.dialog.is_none() {
            self.open_add_host(window, cx);
        }
    }

    pub fn action_refresh(&mut self, _: &Refresh, _window: &mut Window, cx: &mut Context<Self>) {
        if self.polling_paused {
            self.polling_paused = false;
            self.manager.start_polling();
        }
        self.manager.refresh();
        cx.notify();
    }

    pub fn action_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        let handle = match self.view {
            ViewMode::Main => self.filter.read(cx).focus_handle.clone(),
            ViewMode::Settings => self.settings_view.filter.read(cx).focus_handle.clone(),
        };
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Anchor for popups opened from the host title button (under its left edge).
    pub fn host_title_anchor(&self) -> gpui::Point<gpui::Pixels> {
        let pad = crate::theme::layout(self.last_content_w, self.last_body_h).pad;
        gpui::point(gpui::px(crate::theme::SIDEBAR_W + pad - 6.), gpui::px(crate::theme::HEADER_H))
    }

    /// Opens the ⌘I info popover for the selected host.
    pub fn open_host_info(&mut self, cx: &mut Context<Self>) {
        if self.view != ViewMode::Main {
            return;
        }
        let Some(uuid) = self.selected_host.clone() else { return };
        self.details_more = false;
        self.popup = Some(Popup { kind: PopupKind::HostInfo(uuid), position: self.host_title_anchor(), highlighted: None });
        cx.notify();
    }

    pub fn action_toggle_host_info(&mut self, _: &ToggleInspector, _window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.popup, Some(Popup { kind: PopupKind::HostInfo(_), .. })) {
            self.popup = None;
            cx.notify();
        } else {
            self.open_host_info(cx);
        }
    }

    pub fn action_copy_host_address(&mut self, _: &CopyHostAddress, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.selected().cloned() else { return };
        if let Some(a) = host.active_address.clone().or_else(|| host.unique_addresses().into_iter().next()) {
            self.copy_to_clipboard("address", &a.host, cx);
        }
    }

    pub fn action_toggle_hidden(&mut self, _: &ToggleHiddenApps, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.selected().cloned() else { return };
        if !host.app_entries().iter().any(|a| a.local.hidden) {
            return;
        }
        let show = !host.show_hidden_apps;
        self.manager.set_show_hidden_apps(&host.uuid, show);
        if !show {
            // Collapsing with a hidden tile selected: move to the last visible tile.
            let visible = self.visible_count();
            if let Some(i) = self.grid_selected
                && i >= visible {
                    self.grid_selected = if visible == 0 { None } else { Some(visible - 1) };
                }
        }
        cx.notify();
    }

    /// Hides or unhides an app; unhiding the last hidden app collapses the section.
    pub fn set_app_hidden(&mut self, uuid: &str, key: &AppKey, hidden: bool) {
        self.manager.set_app_hidden(uuid, key, hidden);
        if !hidden
            && let Some(host) = self.host_by_uuid(uuid)
                && !host.app_entries().iter().any(|a| a.local.hidden && a.key() != *key) {
                    self.manager.set_show_hidden_apps(uuid, false);
                }
    }

    pub fn action_back(&mut self, _: &Back, _window: &mut Window, cx: &mut Context<Self>) {
        if self.popup.is_some() {
            self.popup = None;
        } else if self.launcher.as_ref().is_some_and(|l| l.panel.is_none()) {
            self.launcher = None;
        } else if self.window_picker.as_ref().is_some_and(|p| p.panel.is_none()) {
            self.window_picker = None;
        } else if self.palette.is_some() {
            self.palette = None;
        } else if self.dialog.is_some() {
            self.close_dialog(cx);
        } else if self.view == ViewMode::Settings {
            if self.settings_view.filter.read(cx).is_empty() {
                self.view = ViewMode::Main;
                self.close_app_settings(cx);
                self.focus_main(cx);
            } else {
                self.settings_view.filter.update(cx, |f, cx| f.clear(cx));
            }
        }
        cx.notify();
    }

    pub fn action_quit(&mut self, _: &Quit, _window: &mut Window, cx: &mut Context<Self>) {
        if self.stream.is_some() {
            self.dialog = Some(Dialog::Confirm {
                title: "Quit Moonlight?".into(),
                body: "The stream will end.".into(),
                primary: "Quit".into(),
                danger: true,
                action: ConfirmAction::QuitWhileStreaming,
                secondary: None,
            });
            cx.notify();
        } else {
            cx.quit();
        }
    }

    pub fn action_quick_launch(&mut self, _: &QuickLaunch, window: &mut Window, cx: &mut Context<Self>) {
        crate::views::palette::open(self, window, cx);
    }

    pub fn action_launch_on_host(&mut self, _: &LaunchOnHost, window: &mut Window, cx: &mut Context<Self>) {
        crate::views::launcher::open(self, None, window, cx);
    }

    pub fn action_show_host_windows(&mut self, _: &ShowHostWindows, window: &mut Window, cx: &mut Context<Self>) {
        crate::views::window_picker::open(self, None, window, cx);
    }

}

/// Simple subsequence match, case-insensitive, with a word-prefix bonus.
pub fn fuzzy_match(haystack: &str, needle: &str) -> bool {
    fuzzy_score(haystack, needle).is_some()
}

pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    let h: Vec<char> = haystack.to_lowercase().chars().collect();
    let n: Vec<char> = needle.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    if n.is_empty() {
        return Some(0);
    }
    let mut score = 0;
    let mut hi = 0;
    let mut prev_match: Option<usize> = None;
    for &c in &n {
        let mut found = None;
        while hi < h.len() {
            if h[hi] == c {
                found = Some(hi);
                hi += 1;
                break;
            }
            hi += 1;
        }
        let pos = found?;
        score += 10;
        if pos == 0 || !h[pos - 1].is_alphanumeric() {
            score += 15;
        }
        if let Some(p) = prev_match
            && p + 1 == pos {
                score += 8;
            }
        prev_match = Some(pos);
    }
    if haystack.to_lowercase().starts_with(&needle.to_lowercase()) {
        score += 30;
    }
    Some(score)
}

impl Focusable for Root {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
