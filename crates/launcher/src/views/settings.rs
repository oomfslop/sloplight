//! Settings view: section list + rows, with a filter across all sections.

use gpui::{AnyElement, Context, Entity, IntoElement, KeyDownEvent, ParentElement, Styled, Window, anchored, deferred, div, prelude::*, px};

use crate::app::{Popup, PopupKind, Root};
use crate::assets::icon;
use crate::views::panel::PanelKind;
use crate::settings::{self, AudioConfig, BackgroundQuality, CaptureSysKeys, LANGUAGES, Renderer, Settings, SystemPreset, UiDisplayMode, VideoCodec, VideoDecoder, WindowDensity, WindowMode};
use crate::theme::{Theme, type_scale};
use crate::ui::*;

#[allow(dead_code)]
pub struct Section {
    pub id: &'static str,
    pub title: &'static str,
    pub icon: &'static str,
    pub description: &'static str,
}

pub const SECTIONS: [Section; 11] = [
    Section { id: "stream", title: "Stream", icon: icon::MONITOR_PLAY, description: "Values your PC or network can't handle cause lag, stutter or errors." },
    Section { id: "display", title: "Display", icon: icon::MONITOR, description: "" },
    Section { id: "bandwidth", title: "Bandwidth", icon: icon::ZAP, description: "" },
    Section { id: "appwindows", title: "App windows", icon: icon::APP_WINDOW, description: "" },
    Section { id: "audio", title: "Audio", icon: icon::VOLUME, description: "" },
    Section { id: "input", title: "Mouse & keyboard", icon: icon::KEYBOARD, description: "" },
    Section { id: "gamepad", title: "Gamepad", icon: icon::GAMEPAD, description: "" },
    Section { id: "session", title: "Session", icon: icon::SERVER, description: "" },
    Section { id: "interface", title: "Interface", icon: icon::LAYOUT_GRID, description: "" },
    Section { id: "advanced", title: "Advanced", icon: icon::SLIDERS, description: "" },
    Section { id: "about", title: "About", icon: icon::INFO, description: "" },
];

/// Row labels per section (for the palette and the filter).
pub fn section_rows(id: &str) -> Vec<&'static str> {
    match id {
        "stream" => vec!["Preset", "Resolution", "Frame rate", "Bitrate", "Unlock bitrate", "Codec", "HDR", "YUV 4:4:4", "Render scale", "Virtual display"],
        "display" => vec!["Display mode", "Exclusive fullscreen", "V-Sync", "Frame pacing", "Stats overlay", "Keep awake"],
        "bandwidth" => vec!["Efficient encoding", "Quiet when idle", "Capture on present"],
        "appwindows" => vec!["Launcher shortcut", "Window picker shortcut", "Size", "Density", "Window bitrate", "Background fps", "Background quality", "Skip covered", "Follow new windows"],
        "audio" => vec!["Channels", "Mute host", "Mute when unfocused"],
        "input" => vec!["Desktop mouse", "Local cursor", "Mouse sensitivity", "Trackpad gestures", "System shortcuts", "Touchscreen as trackpad", "Swap buttons", "Reverse scroll"],
        "gamepad" => vec!["Swap A/B and X/Y", "Force gamepad 1", "Gamepad mouse", "Background input"],
        "session" => vec!["Sync clipboard", "Quit on disconnect", "Quit Desktop too"],
        "interface" => vec!["Language", "Window at launch", "Connection warnings", "Config warnings", "Discord status"],
        "advanced" => vec!["Decoder", "Renderer", "LAN discovery", "Detect blocking", "Streaming helper"],
        "about" => vec!["Version", "Setup guide", "Troubleshooting", "Log file", "Gamepad mapping", "Moonlight Discord"],
        _ => vec![],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropdown {
    Preset,
    Resolution,
    Fps,
    Language,
    Renderer,
}

pub struct SettingsViewState {
    pub section: usize,
    pub filter: Entity<TextInput>,
    pub filter_text: String,
    pub bitrate: Entity<TextInput>,
    pub scale: Entity<TextInput>,
    pub custom_fps: Entity<TextInput>,
    pub width: Entity<TextInput>,
    pub height: Entity<TextInput>,
    pub helper: Entity<TextInput>,
    pub mouse_x: Entity<TextInput>,
    pub mouse_y: Entity<TextInput>,
    /// Horizontal and vertical mouse sensitivity change together
    pub mouse_linked: bool,
    /// The name of a preset being saved ("Save as new preset…")
    pub preset_name: Entity<TextInput>,
    pub naming_preset: bool,
    pub custom_res: bool,
    pub custom_fps_mode: bool,
    pub last_change: Option<Settings>,
}

const PRESET_RES: [(&str, i32, i32); 4] = [("720p", 1280, 720), ("1080p", 1920, 1080), ("1440p", 2560, 1440), ("4K", 3840, 2160)];
const PRESET_FPS: [i32; 2] = [30, 60];

fn numeric(cx: &mut Context<Root>, decimal: bool, width: f32) -> Entity<TextInput> {
    cx.new(|cx| {
        let mut t = TextInput::new(cx, "", InputKind::Numeric { decimal, negative: false });
        t.align_right = true;
        let _ = width;
        t
    })
}

impl SettingsViewState {
    pub fn new(cx: &mut Context<Root>, settings: &Settings) -> Self {
        let filter = cx.new(|cx| TextInput::new(cx, "Filter settings", InputKind::Text));
        let bitrate = numeric(cx, true, 72.);
        let scale = numeric(cx, false, 72.);
        let custom_fps = numeric(cx, true, 72.);
        let width = numeric(cx, false, 64.);
        let height = numeric(cx, false, 64.);
        let helper = cx.new(|cx| TextInput::new(cx, "Auto-detect", InputKind::Mono));
        let mouse_x = numeric(cx, true, 52.);
        let mouse_y = numeric(cx, true, 52.);
        let preset_name = cx.new(|cx| TextInput::new(cx, "Preset name", InputKind::Text));

        cx.subscribe(&preset_name, |this: &mut Root, input, ev: &TextInputEvent, cx| match ev {
            TextInputEvent::Submit => {
                let name = input.read(cx).text().to_string();
                this.save_preset_as(&name, cx);
            }
            TextInputEvent::Escape => {
                this.settings_view.naming_preset = false;
                this.focus_main(cx);
                cx.notify();
            }
            _ => {}
        })
        .detach();

        cx.subscribe(&filter, |this: &mut Root, input, ev: &TextInputEvent, cx| match ev {
            TextInputEvent::Changed => {
                this.settings_view.filter_text = input.read(cx).text().to_string();
                cx.notify();
            }
            TextInputEvent::Escape => {
                this.settings_view.filter_text.clear();
                input.update(cx, |t, cx| t.clear(cx));
                this.focus_main(cx);
            }
            TextInputEvent::Arrow(1) | TextInputEvent::Submit => this.focus_main(cx),
            _ => {}
        })
        .detach();

        macro_rules! commit_on {
            ($entity:expr, $apply:expr) => {
                cx.subscribe(&$entity, |this: &mut Root, input, ev: &TextInputEvent, cx| match ev {
                    TextInputEvent::Submit | TextInputEvent::Blur => {
                        let text = input.read(cx).text().to_string();
                        let apply: fn(&mut Root, &str, &mut Context<Root>) = $apply;
                        apply(this, &text, cx);
                        this.sync_settings_view(cx);
                        this.save_edited_settings();
                        if matches!(ev, TextInputEvent::Submit) {
                            this.focus_main(cx);
                        }
                        cx.notify();
                    }
                    TextInputEvent::Escape => {
                        this.sync_settings_view(cx);
                        this.focus_main(cx);
                    }
                    _ => {}
                })
                .detach();
            };
        }
        commit_on!(bitrate, |root, text, _cx| {
            if let Ok(mbps) = text.trim().parse::<f64>() {
                let max = root.edited_settings_mut().max_bitrate_kbps();
                let kbps = ((mbps * 1000.0).round() as i32).clamp(500, max);
                if kbps != root.edited_settings_mut().bitrate_kbps {
                    root.edited_settings_mut().bitrate_kbps = kbps;
                    root.edited_settings_mut().auto_adjust_bitrate = false;
                }
            }
        });
        commit_on!(scale, |root, text, _cx| {
            if let Ok(v) = text.trim().parse::<i32>() {
                root.edited_settings_mut().resolution_scale_factor = (v.clamp(50, 200) / 5) * 5;
            }
        });
        commit_on!(custom_fps, |root, text, _cx| {
            if let Ok(v) = text.trim().parse::<f64>()
                && (10.0..=9999.0).contains(&v) {
                    if (v - v.round()).abs() < 1e-6 {
                        root.edited_settings_mut().fps = v.round() as i32;
                        root.edited_settings_mut().fractional_fps = 0.0;
                    } else {
                        root.edited_settings_mut().fps = v.round() as i32;
                        root.edited_settings_mut().fractional_fps = v;
                    }
                    root.edited_settings_mut().apply_auto_bitrate();
                }
        });
        commit_on!(width, |root, text, _cx| {
            if let Ok(v) = text.trim().parse::<i32>() {
                root.edited_settings_mut().width = v.clamp(256, 8192);
                root.edited_settings_mut().primary_display_resolution = false;
                root.edited_settings_mut().apply_auto_bitrate();
            }
        });
        commit_on!(height, |root, text, _cx| {
            if let Ok(v) = text.trim().parse::<i32>() {
                root.edited_settings_mut().height = v.clamp(256, 8192);
                root.edited_settings_mut().primary_display_resolution = false;
                root.edited_settings_mut().apply_auto_bitrate();
            }
        });
        commit_on!(helper, |root, text, _cx| {
            root.settings.helper_path = text.trim().to_string();
            root.helper_path = crate::stream::find_helper(&root.settings);
        });

        for (input, vertical) in [(&mouse_x, false), (&mouse_y, true)] {
            cx.subscribe(input, move |this: &mut Root, input, ev: &TextInputEvent, cx| match ev {
                TextInputEvent::Submit | TextInputEvent::Blur => {
                    if let Ok(v) = input.read(cx).text().trim().parse::<f64>()
                        && v > 0.
                    {
                        this.set_mouse_sensitivity(vertical, v);
                    }
                    this.after_settings_change(cx);
                    if matches!(ev, TextInputEvent::Submit) {
                        this.focus_main(cx);
                    }
                }
                TextInputEvent::Escape => {
                    this.sync_settings_view(cx);
                    this.focus_main(cx);
                }
                _ => {}
            })
            .detach();
        }

        let mut state = SettingsViewState {
            section: 0,
            filter,
            filter_text: String::new(),
            bitrate,
            scale,
            custom_fps,
            width,
            height,
            helper,
            mouse_x,
            mouse_y,
            mouse_linked: true,
            preset_name,
            naming_preset: false,
            custom_res: false,
            custom_fps_mode: false,
            last_change: None,
        };
        state.open(settings, cx);
        state
    }

    /// Fresh view state for these settings (the shared ones or an app's)
    pub fn open(&mut self, s: &Settings, cx: &mut Context<Root>) {
        self.custom_res = false;
        self.custom_fps_mode = false;
        self.naming_preset = false;
        self.mouse_linked = s.mouse_sensitivity_x == s.mouse_sensitivity_y;
        self.sync_from(s, cx);
    }

    /// Copies setting values into the text fields.
    pub fn sync_from(&mut self, s: &Settings, cx: &mut Context<Root>) {
        let bitrate = settings::format_mbps(s.bitrate_kbps);
        self.bitrate.update(cx, |t, cx| t.set_text(bitrate, cx));
        self.scale.update(cx, |t, cx| t.set_text(s.resolution_scale_factor.to_string(), cx));
        self.custom_fps.update(cx, |t, cx| t.set_text(s.fps_label(), cx));
        self.width.update(cx, |t, cx| t.set_text(s.width.to_string(), cx));
        self.height.update(cx, |t, cx| t.set_text(s.height.to_string(), cx));
        self.helper.update(cx, |t, cx| t.set_text(s.helper_path.clone(), cx));
        self.mouse_x.update(cx, |t, cx| t.set_text(format!("{:.2}", s.mouse_sensitivity_x), cx));
        self.mouse_y.update(cx, |t, cx| t.set_text(format!("{:.2}", s.mouse_sensitivity_y), cx));
        if !s.primary_display_resolution && !is_preset_res(s.width, s.height) {
            self.custom_res = true;
        }
        if s.fractional_fps > 0.0 || !is_preset_fps(s.fps) {
            self.custom_fps_mode = true;
        }
    }
}

fn res_label(s: &Settings) -> String {
    if s.primary_display_resolution {
        return format!("Primary display ({}×{})", s.width, s.height);
    }
    for (name, w, h) in PRESET_RES {
        if w == s.width && h == s.height {
            return format!("{name} ({w}×{h})");
        }
    }
    for (name, (w, h)) in crate::display::display_resolutions() {
        if w == s.width && h == s.height {
            return format!("{name} ({w}×{h})");
        }
    }
    format!("Custom ({}×{})", s.width, s.height)
}

fn is_preset_res(w: i32, h: i32) -> bool {
    PRESET_RES.iter().any(|(_, pw, ph)| *pw == w && *ph == h) || crate::display::display_resolutions().iter().any(|(_, s)| *s == (w, h))
}

fn is_preset_fps(fps: i32) -> bool {
    PRESET_FPS.contains(&fps) || crate::display::display_refresh_rates().iter().any(|(_, r)| *r == fps)
}

fn fps_label(s: &Settings) -> String {
    if s.fractional_fps == 0.0 && is_preset_fps(s.fps) {
        format!("{} FPS", s.fps)
    } else {
        format!("Custom ({} fps)", s.fps_label())
    }
}

pub fn dropdown_entries(root: &mut Root, kind: Dropdown, cx: &mut Context<Root>) -> Vec<MenuEntry> {
    let s = root.edited_settings().clone();
    let mut entries = Vec::new();
    let close = |this: &mut Root, cx: &mut Context<Root>| {
        this.popup = None;
        this.sync_settings_view(cx);
        this.save_edited_settings();
        cx.notify();
    };
    match kind {
        Dropdown::Preset => {
            for p in SystemPreset::ALL {
                entries.push(
                    MenuEntry::new(p.name(), cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().apply_preset(p.id());
                        close(this, cx);
                    }))
                    .checked(s.active_preset == p.id()),
                );
            }
            for (i, c) in s.custom_presets.iter().enumerate() {
                let id = format!("custom:{}", c.name);
                let checked = s.active_preset == id;
                let mut entry = MenuEntry::new(c.name.clone(), cx.listener(move |this, _, _, cx| {
                    this.edited_settings_mut().apply_preset(&id);
                    close(this, cx);
                }))
                .checked(checked);
                if i == 0 {
                    entry = entry.separator();
                }
                entries.push(entry);
            }
            entries.push(
                MenuEntry::new("Save as new preset…", cx.listener(move |this, _, _, cx| {
                    this.popup = None;
                    this.settings_view.naming_preset = true;
                    this.settings_view.preset_name.update(cx, |t, cx| t.clear(cx));
                    let h = this.settings_view.preset_name.read(cx).focus_handle.clone();
                    this.pending_focus = Some(h);
                    cx.notify();
                }))
                .separator(),
            );
            if let Some(name) = s.active_preset.strip_prefix("custom:").map(str::to_string) {
                if s.preset_modified() {
                    let n = name.clone();
                    entries.push(MenuEntry::new(format!("Save changes to “{name}”"), cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().save_custom_preset(&n);
                        close(this, cx);
                    })));
                }
                entries.push(
                    MenuEntry::new(format!("Delete “{name}”"), cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().delete_custom_preset(&name);
                        close(this, cx);
                    }))
                    .destructive(),
                );
            }
        }
        Dropdown::Resolution => {
            if let Some((w, h)) = crate::display::primary_display().map(|d| d.native) {
                entries.push(
                    MenuEntry::new(format!("Primary display  {w}×{h}"), cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().primary_display_resolution = true;
                        this.edited_settings_mut().resolve_primary_display_resolution();
                        this.settings_view.custom_res = false;
                        close(this, cx);
                    }))
                    .checked(s.primary_display_resolution),
                );
            }
            for (i, (name, w, h)) in PRESET_RES.into_iter().enumerate() {
                let cur = s.width == w && s.height == h && !s.primary_display_resolution && !root.settings_view.custom_res;
                let mut entry = MenuEntry::new(format!("{name}  {w}×{h}"), cx.listener(move |this, _, _, cx| {
                    this.edited_settings_mut().width = w;
                    this.edited_settings_mut().height = h;
                    this.edited_settings_mut().primary_display_resolution = false;
                    this.edited_settings_mut().apply_auto_bitrate();
                    this.settings_view.custom_res = false;
                    close(this, cx);
                }))
                .checked(cur);
                if i == 0 {
                    entry = entry.separator();
                }
                entries.push(entry);
            }
            for (i, (name, (w, h))) in crate::display::display_resolutions().into_iter().enumerate() {
                let cur = s.width == w && s.height == h && !s.primary_display_resolution && !root.settings_view.custom_res;
                let mut entry = MenuEntry::new(format!("{name}  {w}×{h}"), cx.listener(move |this, _, _, cx| {
                    this.edited_settings_mut().width = w;
                    this.edited_settings_mut().height = h;
                    this.edited_settings_mut().primary_display_resolution = false;
                    this.edited_settings_mut().apply_auto_bitrate();
                    this.settings_view.custom_res = false;
                    close(this, cx);
                }))
                .checked(cur);
                if i == 0 {
                    entry = entry.separator();
                }
                entries.push(entry);
            }
            let custom = root.settings_view.custom_res;
            entries.push(
                MenuEntry::new("Custom…", cx.listener(move |this, _, _, cx| {
                    this.edited_settings_mut().primary_display_resolution = false;
                    this.settings_view.custom_res = true;
                    this.popup = None;
                    let h = this.settings_view.width.read(cx).focus_handle.clone();
                    this.pending_focus = Some(h);
                    cx.notify();
                }))
                .checked(custom)
                .separator(),
            );
        }
        Dropdown::Fps => {
            for fps in PRESET_FPS {
                let cur = s.fps == fps && s.fractional_fps == 0.0 && !root.settings_view.custom_fps_mode;
                entries.push(
                    MenuEntry::new(format!("{fps} FPS"), cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().fps = fps;
                        this.edited_settings_mut().fractional_fps = 0.0;
                        this.edited_settings_mut().apply_auto_bitrate();
                        this.settings_view.custom_fps_mode = false;
                        close(this, cx);
                    }))
                    .checked(cur),
                );
            }
            let mut first_display_rate = true;
            for (name, fps) in crate::display::display_refresh_rates() {
                if PRESET_FPS.contains(&fps) {
                    continue;
                }
                let cur = s.fps == fps && s.fractional_fps == 0.0 && !root.settings_view.custom_fps_mode;
                let mut entry = MenuEntry::new(format!("{fps} FPS  {name}"), cx.listener(move |this, _, _, cx| {
                    this.edited_settings_mut().fps = fps;
                    this.edited_settings_mut().fractional_fps = 0.0;
                    this.edited_settings_mut().apply_auto_bitrate();
                    this.settings_view.custom_fps_mode = false;
                    close(this, cx);
                }))
                .checked(cur);
                if first_display_rate {
                    entry = entry.separator();
                    first_display_rate = false;
                }
                entries.push(entry);
            }
            let custom = root.settings_view.custom_fps_mode;
            entries.push(
                MenuEntry::new("Custom…", cx.listener(move |this, _, _, cx| {
                    this.settings_view.custom_fps_mode = true;
                    this.popup = None;
                    let h = this.settings_view.custom_fps.read(cx).focus_handle.clone();
                    this.pending_focus = Some(h);
                    cx.notify();
                }))
                .checked(custom)
                .separator(),
            );
        }
        Dropdown::Language => {
            for (i, (_, name)) in LANGUAGES.iter().enumerate() {
                let cur = s.language == i as i32;
                entries.push(
                    MenuEntry::new(*name, cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().language = i as i32;
                        close(this, cx);
                    }))
                    .checked(cur),
                );
            }
        }
        Dropdown::Renderer => {
            for r in Renderer::ALL {
                let r = *r;
                entries.push(
                    MenuEntry::new(r.label(), cx.listener(move |this, _, _, cx| {
                        this.edited_settings_mut().renderer_selection = r;
                        close(this, cx);
                    }))
                    .checked(s.renderer_selection == r),
                );
            }
        }
    }
    entries
}

struct Row {
    label: &'static str,
    help: String,
    modified: bool,
    disabled_reason: Option<&'static str>,
    badge: Option<(&'static str, bool)>,
    control: AnyElement,
    extra: Option<AnyElement>,
    reset: Option<Box<dyn Fn(&mut Settings)>>,
}

fn toggle_row(root: &mut Root, cx: &mut Context<Root>, theme: &Theme, id: &'static str, label: &'static str, help: &str, get: fn(&Settings) -> bool, set: fn(&mut Settings, bool), disabled: Option<&'static str>) -> Row {
    let on = get(root.edited_settings());
    let default = get(&reset_target(root));
    let control = toggle(theme, id, on, disabled.is_some(), cx.listener(move |this: &mut Root, v: &bool, _, cx| {
        set(this.edited_settings_mut(), *v);
        this.after_settings_change(cx);
    }))
    .into_any_element();
    Row {
        label,
        help: help.to_string(),
        modified: on != default,
        disabled_reason: disabled,
        badge: None,
        control,
        extra: None,
        reset: Some(Box::new(move |s| set(s, default))),
    }
}

fn segmented_row<T: Copy + PartialEq + 'static>(
    root: &mut Root,
    cx: &mut Context<Root>,
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    help: &str,
    options: &'static [T],
    labels: &[&str],
    get: fn(&Settings) -> T,
    set: fn(&mut Settings, T),
    disabled: Option<&'static str>,
) -> Row {
    let cur = get(root.edited_settings());
    let default = get(&reset_target(root));
    let selected = options.iter().position(|o| *o == cur).unwrap_or(0);
    let control = segmented(theme, id, labels, selected, disabled.is_some(), cx.listener(move |this: &mut Root, i: &usize, _, cx| {
        set(this.edited_settings_mut(), options[*i]);
        this.after_settings_change(cx);
    }))
    .into_any_element();
    Row {
        label,
        help: help.to_string(),
        modified: cur != default,
        disabled_reason: disabled,
        badge: None,
        control,
        extra: None,
        reset: Some(Box::new(move |s| set(s, default))),
    }
}

fn dropdown_control(root: &mut Root, theme: &Theme, id: &'static str, label: String, kind: Dropdown, cx: &mut Context<Root>) -> AnyElement {
    let open = matches!(&root.popup, Some(Popup { kind: PopupKind::Dropdown(k), .. }) if *k == kind);
    let highlighted = if open { root.popup.as_ref().and_then(|p| p.highlighted) } else { None };
    // The open menu hangs from the control's bottom-left corner (anchored uses its
    // own layout origin), not from the pointer. The overlay layer only draws the scrim.
    let menu_el: Option<AnyElement> = if open {
        let entries = dropdown_entries(root, kind, cx);
        Some(
            div()
                .absolute()
                .left_0()
                .top(px(28.))
                .child(
                    deferred(
                        anchored()
                            .snap_to_window_with_margin(px(8.))
                            .child(div().occlude().on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(menu(theme, "dd-menu", entries, highlighted, 160.))),
                    )
                    .with_priority(3),
                )
                .into_any_element(),
        )
    } else {
        None
    };
    let hover_border = theme.text_muted.alpha(0.5);
    div()
        .relative()
        .child(
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .h(px(24.))
                .min_w(px(160.))
                .max_w(px(260.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(theme.bg)
                .border_1()
                .border_color(if open { theme.border_focused } else { theme.border })
                .cursor_pointer()
                .hover(move |s| s.border_color(hover_border))
                .child(div().whitespace_nowrap().overflow_hidden().text_ellipsis().child(label))
                .child(icon_el(icon::CHEVRONS_UP_DOWN, 12., theme.text_muted))
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    if matches!(&this.popup, Some(Popup { kind: PopupKind::Dropdown(k), .. }) if *k == kind) {
                        this.popup = None;
                    } else {
                        this.popup = Some(Popup { kind: PopupKind::Dropdown(kind), position: gpui::point(px(0.), px(0.)), highlighted: None });
                    }
                    cx.notify();
                })),
        )
        .children(menu_el)
        .into_any_element()
}

fn numeric_control(theme: &Theme, input: Entity<TextInput>, width: f32, unit: &str) -> AnyElement {
    div().flex().items_center().gap(px(6.)).child(div().w(px(width)).child(input)).child(text_sm(theme, unit.to_string())).into_any_element()
}

impl Root {
    /// "Save as new preset…": the settings as they are, under this name
    pub fn save_preset_as(&mut self, name: &str, cx: &mut Context<Self>) {
        if name.trim().is_empty() {
            return;
        }
        self.settings.save_custom_preset(name);
        self.settings_view.naming_preset = false;
        self.focus_main(cx);
        self.after_settings_change(cx);
    }

    pub fn after_settings_change(&mut self, cx: &mut Context<Self>) {
        let s = self.edited_settings_mut();
        if !s.enable_vsync {
            s.frame_pacing = false;
        }
        if !s.unlock_bitrate && s.bitrate_kbps > 150_000 {
            s.bitrate_kbps = 150_000;
        }
        self.manager.set_mdns_enabled(self.settings.enable_mdns);
        self.sync_settings_view(cx);
        self.save_edited_settings();
        cx.notify();
    }

    pub fn sync_settings_view(&mut self, cx: &mut Context<Self>) {
        let s = self.edited_settings().clone();
        self.settings_view.sync_from(&s, cx);
    }

    /// Both directions while they're locked together
    fn set_mouse_sensitivity(&mut self, vertical: bool, value: f64) {
        let value = (value.clamp(0.01, 20.) * 100.).round() / 100.;
        let linked = self.settings_view.mouse_linked;
        let s = self.edited_settings_mut();
        if linked || !vertical {
            s.mouse_sensitivity_x = value;
        }
        if linked || vertical {
            s.mouse_sensitivity_y = value;
        }
    }
}

fn build_rows(root: &mut Root, theme: &Theme, section: &str, cx: &mut Context<Root>) -> Vec<Row> {
    let s = root.edited_settings().clone();
    let d = reset_target(root);
    let scoped = root.app_settings.is_some();
    let is_macos = cfg!(target_os = "macos");
    let mut rows = Vec::new();
    match section {
        "stream" => {
            // Preset
            let preset_label = if s.active_preset.is_empty() || s.preset_by_id(&s.active_preset).is_none() {
                "Custom".to_string()
            } else if s.preset_modified() {
                format!("{} (modified)", Settings::preset_name(&s.active_preset))
            } else {
                Settings::preset_name(&s.active_preset)
            };
            let extra = root.settings_view.naming_preset.then(|| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().w(px(180.)).child(root.settings_view.preset_name.clone()))
                    .child(button("preset-save", "Save").primary().compact().on_click(cx.listener(|this: &mut Root, _, _, cx| {
                        let name = this.settings_view.preset_name.read(cx).text().to_string();
                        this.save_preset_as(&name, cx);
                    })))
                    .child(button("preset-cancel", "Cancel").ghost().compact().on_click(cx.listener(|this: &mut Root, _, _, cx| {
                        this.settings_view.naming_preset = false;
                        cx.notify();
                    })))
                    .into_any_element()
            });
            rows.push(Row {
                label: "Preset",
                help: "Full quality for home networks, Efficient for hotels, cafés and hotspots.".into(),
                modified: s.preset_modified(),
                disabled_reason: None,
                badge: None,
                control: dropdown_control(root, theme, "dd-preset", preset_label, Dropdown::Preset, cx),
                extra,
                reset: Some(Box::new(|s| {
                    let id = s.active_preset.clone();
                    s.apply_preset(&id);
                })),
            });
            // Resolution
            let extra = root.settings_view.custom_res.then(|| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().w(px(64.)).child(root.settings_view.width.clone()))
                    .child(text_sm(theme, "×"))
                    .child(div().w(px(64.)).child(root.settings_view.height.clone()))
                    .child(text_sm(theme, "px"))
                    .into_any_element()
            });
            rows.push(Row {
                label: "Resolution",
                help: if root.settings_view.custom_res { "Unsupported resolutions may fail.".into() } else { String::new() },
                modified: s.width != d.width || s.height != d.height || s.primary_display_resolution != d.primary_display_resolution,
                disabled_reason: None,
                badge: None,
                control: dropdown_control(root, theme, "dd-res", res_label(&s), Dropdown::Resolution, cx),
                extra,
                reset: Some(Box::new({
                    let d = d.clone();
                    move |s| {
                        s.width = d.width;
                        s.height = d.height;
                        s.primary_display_resolution = d.primary_display_resolution;
                        s.apply_auto_bitrate();
                    }
                })),
            });
            let extra = root.settings_view.custom_fps_mode.then(|| numeric_control(theme, root.settings_view.custom_fps.clone(), 72., "fps"));
            rows.push(Row {
                label: "Frame rate",
                help: if root.settings_view.custom_fps_mode { "Fractional rates need an Apollo-based host.".into() } else { String::new() },
                modified: s.fps != d.fps || s.fractional_fps != d.fractional_fps,
                disabled_reason: None,
                badge: None,
                control: dropdown_control(root, theme, "dd-fps", fps_label(&s), Dropdown::Fps, cx),
                extra,
                reset: Some(Box::new({
                    let d = d.clone();
                    move |s| {
                        s.fps = d.fps;
                        s.fractional_fps = d.fractional_fps;
                        s.apply_auto_bitrate();
                    }
                })),
            });
            let default_kbps = s.current_default_bitrate();
            rows.push(Row {
                label: "Bitrate",
                help: String::new(),
                modified: if scoped { s.auto_adjust_bitrate != d.auto_adjust_bitrate || (!s.auto_adjust_bitrate && s.bitrate_kbps != d.bitrate_kbps) } else { s.bitrate_kbps != default_kbps },
                disabled_reason: None,
                badge: None,
                control: numeric_control(theme, root.settings_view.bitrate.clone(), 72., "Mbps"),
                extra: None,
                reset: Some(Box::new({
                    let d = d.clone();
                    move |s| {
                        s.auto_adjust_bitrate = d.auto_adjust_bitrate;
                        s.bitrate_kbps = d.bitrate_kbps;
                        s.apply_auto_bitrate();
                    }
                })),
            });
            let mut r = toggle_row(root, cx, theme, "tg-unlock", "Unlock bitrate", "Up to 500 Mbps. Wired LAN only.", |s| s.unlock_bitrate, |s, v| s.unlock_bitrate = v, None);
            r.badge = Some(("Experimental", true));
            rows.push(r);
            let codecs = if is_macos { VideoCodec::ALL } else { &[VideoCodec::Auto, VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] };
            rows.push(segmented_row(root, cx, theme, "seg-codec", "Codec", "", codecs, &["Auto", "H.264", "HEVC", "AV1", "PyroWave"][..codecs.len()], |s| s.video_codec_config, |s, v| s.video_codec_config = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-hdr", "HDR", "", |s| s.enable_hdr, |s, v| s.enable_hdr = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-yuv444", "YUV 4:4:4", "Sharper text, more bitrate.", |s| s.enable_yuv444, |s, v| {
                s.enable_yuv444 = v;
                s.apply_auto_bitrate();
            }, None));
            rows.push(Row {
                label: "Render scale",
                help: "50–200%. Above 100 supersamples.".into(),
                modified: s.resolution_scale_factor != d.resolution_scale_factor,
                disabled_reason: None,
                badge: None,
                control: numeric_control(theme, root.settings_view.scale.clone(), 72., "%"),
                extra: None,
                reset: Some(Box::new({
                    let v = d.resolution_scale_factor;
                    move |s| s.resolution_scale_factor = v
                })),
            });
            rows.push(toggle_row(root, cx, theme, "tg-vd", "Virtual display", "Host creates a display matching the stream.", |s| s.use_virtual_display, |s, v| s.use_virtual_display = v, None));
        }
        "display" => {
            let window_help = if is_macos {
                if s.exclusive_fullscreen {
                    "Borderless covers the notch."
                } else {
                    "Fullscreen sits below the notch, Borderless covers it."
                }
            } else {
                ""
            };
            rows.push(segmented_row(root, cx, theme, "seg-window", "Display mode", window_help, WindowMode::ALL, &["Fullscreen", "Borderless", "Windowed"], |s| s.window_mode, |s, v| s.window_mode = v, None));
            if is_macos {
                rows.push(toggle_row(root, cx, theme, "tg-exclusive-fs", "Exclusive fullscreen", "Switches the display mode. Can hang.", |s| s.exclusive_fullscreen, |s, v| s.exclusive_fullscreen = v, if s.window_mode == WindowMode::Fullscreen { None } else { Some("Needs the Fullscreen display mode.") }));
            }
            rows.push(toggle_row(root, cx, theme, "tg-vsync", "V-Sync", "Off: lower latency, may tear.", |s| s.enable_vsync, |s, v| s.enable_vsync = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-pacing", "Frame pacing", "Reduces micro-stutter.", |s| s.frame_pacing, |s, v| s.frame_pacing = v, if s.enable_vsync { None } else { Some("Needs V-Sync.") }));
            rows.push(toggle_row(root, cx, theme, "tg-perf", "Stats overlay", "Ctrl+Alt+Shift+S or Select+L1+R1+X.", |s| s.show_performance_overlay, |s, v| s.show_performance_overlay = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-awake", "Keep awake", "", |s| s.keep_awake, |s, v| s.keep_awake = v, None));
        }
        "bandwidth" => {
            if is_macos {
                rows.push(toggle_row(root, cx, theme, "tg-aw-efficient", "Efficient encoding", "Stops refining still areas. Much less data, slightly softer detail.", |s| s.app_window_efficient_encoding, |s, v| s.app_window_efficient_encoding = v, None));
                rows.push(toggle_row(root, cx, theme, "tg-aw-quiet", "Quiet when idle", "One frame a second while nothing changes.", |s| s.app_window_quiet_idle, |s, v| s.app_window_quiet_idle = v, None));
            }
            rows.push(toggle_row(root, cx, theme, "tg-vrr", "Capture on present", "Grabs each frame as the game presents it.", |s| s.vrr_capture, |s, v| s.vrr_capture = v, None));
        }
        "appwindows" => {
            for (kind, label, help) in [
                (PanelKind::Launcher, "Launcher shortcut", "Opens the launcher anywhere."),
                (PanelKind::Windows, "Window picker shortcut", "Opens the window picker anywhere."),
            ] {
                let binding = kind.binding(&s).clone();
                let recording = root.recording_hotkey == Some(kind);
                let shortcut = if recording {
                    "Press a shortcut…".to_string()
                } else if binding.is_empty() {
                    "Off".to_string()
                } else {
                    crate::hotkey::display(&binding)
                };
                rows.push(Row {
                    label,
                    help: format!("{help} Click to record, Delete clears."),
                    modified: !binding.is_empty(),
                    disabled_reason: None,
                    badge: None,
                    control: button(gpui::ElementId::NamedInteger("hotkey-record".into(), kind.index() as u64), shortcut)
                        .when(recording, |b| b.primary())
                        .on_click(cx.listener(move |this: &mut Root, _, window, cx| {
                            this.recording_hotkey = if this.recording_hotkey == Some(kind) { None } else { Some(kind) };
                            window.focus(&this.focus_handle, cx);
                            this.sync_hotkey(cx);
                            cx.notify();
                        }))
                        .into_any_element(),
                    extra: None,
                    reset: Some(Box::new(move |s| kind.binding_mut(s).clear())),
                });
            }
            rows.push(segmented_row(root, cx, theme, "seg-aw-scale", "Size", "Relative to the Mac's interface.", &[50, 75, 100, 125], &["50%", "75%", "100%", "125%"], |s| s.app_window_scale, |s, v| s.app_window_scale = v, None));
            rows.push(segmented_row(root, cx, theme, "seg-aw-density", "Density", "Standard sends a quarter of the pixels.", WindowDensity::ALL, &["Retina", "Standard"], |s| s.app_window_density, |s, v| s.app_window_density = v, None));
            rows.push(segmented_row(root, cx, theme, "seg-aw-bitrate", "Window bitrate", "Lower avoids freezes from packet loss.", &[8000, 12000, 20000, 40000, 80000], &["8 Mbps", "12 Mbps", "20 Mbps", "40 Mbps", "80 Mbps"], |s| s.app_window_bitrate_kbps, |s, v| s.app_window_bitrate_kbps = v, None));
            rows.push(segmented_row(root, cx, theme, "seg-aw-background", "Background fps", "", &[1, 2, 4, 8, 16], &["Full", "1/2", "1/4", "1/8", "1/16"], |s| s.app_window_background_divisor, |s, v| s.app_window_background_divisor = v, None));
            rows.push(segmented_row(root, cx, theme, "seg-aw-bgquality", "Background quality", "", BackgroundQuality::ALL, &["Full", "Lower", "Low"], |s| s.app_window_background_quality, |s, v| s.app_window_background_quality = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-aw-covered", "Skip covered", "Fully hidden windows aren't sent.", |s| s.app_window_skip_covered, |s, v| s.app_window_skip_covered = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-aw-follow", "Follow new windows", "New host windows, like dialogs, open too.", |s| s.app_window_follow_new, |s, v| s.app_window_follow_new = v, None));
        }
        "audio" => {
            rows.push(segmented_row(root, cx, theme, "seg-audio", "Channels", "", AudioConfig::ALL, &["Stereo", "5.1", "7.1"], |s| s.audio_config, |s, v| s.audio_config = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-hostaudio", "Mute host", "Restart the game to apply.", |s| !s.play_audio_on_host, |s, v| s.play_audio_on_host = !v, None));
            rows.push(toggle_row(root, cx, theme, "tg-mutefocus", "Mute when unfocused", "", |s| s.mute_on_focus_loss, |s, v| s.mute_on_focus_loss = v, None));
        }
        "input" => {
            rows.push(toggle_row(root, cx, theme, "tg-absmouse", "Desktop mouse", "Mouse isn't captured. Breaks most games. Ctrl+Alt+Shift+M.", |s| s.absolute_mouse_mode, |s, v| s.absolute_mouse_mode = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-hide-cursor", "Local cursor", "No cursor lag. Always on for app windows.", |s| s.hide_host_cursor, |s, v| s.hide_host_cursor = v, None));
            rows.push(Row {
                label: "Mouse sensitivity",
                help: "While the cursor is hidden.".into(),
                modified: s.mouse_sensitivity_x != d.mouse_sensitivity_x || s.mouse_sensitivity_y != d.mouse_sensitivity_y,
                disabled_reason: None,
                badge: None,
                control: mouse_sensitivity_control(root, theme, &s, cx),
                extra: None,
                reset: Some(Box::new({
                    let (x, y) = (d.mouse_sensitivity_x, d.mouse_sensitivity_y);
                    move |s| {
                        s.mouse_sensitivity_x = x;
                        s.mouse_sensitivity_y = y;
                    }
                })),
            });
            rows.push(toggle_row(root, cx, theme, "tg-trackpad", "Trackpad gestures", "Smooth scroll and pinch zoom. Always on for app windows.", |s| s.trackpad_gestures, |s, v| s.trackpad_gestures = v, None));
            rows.push(segmented_row(root, cx, theme, "seg-syskeys", "System shortcuts", "Sends Alt+Tab and the like to the host.", CaptureSysKeys::ALL, &["Off", "In fullscreen", "Always"], |s| s.capture_sys_keys_mode, |s, v| s.capture_sys_keys_mode = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-touch", "Touchscreen as trackpad", "Off: touch moves the pointer directly.", |s| !s.absolute_touch_mode, |s, v| s.absolute_touch_mode = !v, None));
            rows.push(toggle_row(root, cx, theme, "tg-swapmouse", "Swap buttons", "", |s| s.swap_mouse_buttons, |s, v| s.swap_mouse_buttons = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-revscroll", "Reverse scroll", "", |s| s.reverse_scroll_direction, |s, v| s.reverse_scroll_direction = v, None));
        }
        "gamepad" => {
            rows.push(toggle_row(root, cx, theme, "tg-swapface", "Swap A/B and X/Y", "Nintendo layout.", |s| s.swap_face_buttons, |s, v| s.swap_face_buttons = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-single", "Force gamepad 1", "For games that miss late gamepads.", |s| !s.multi_controller, |s, v| s.multi_controller = !v, None));
            rows.push(toggle_row(root, cx, theme, "tg-gpmouse", "Gamepad mouse", "", |s| s.gamepad_mouse, |s, v| s.gamepad_mouse = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-bggp", "Background input", "", |s| s.background_gamepad, |s, v| s.background_gamepad = v, None));
        }
        "session" => {
            rows.push(toggle_row(root, cx, theme, "tg-clip", "Sync clipboard", "", |s| s.clipboard_sync, |s, v| s.clipboard_sync = v, None));
            let mut r = toggle_row(root, cx, theme, "tg-quitafter", "Quit on disconnect", "Unsaved progress is lost.", |s| s.quit_app_after, |s, v| s.quit_app_after = v, None);
            r.badge = Some(("Danger", true));
            rows.push(r);
            rows.push(toggle_row(root, cx, theme, "tg-quitdesktop", "Quit Desktop too", "Apps without a host process, like Desktop.", |s| s.quit_processless_app_after, |s, v| s.quit_processless_app_after = v, None));
        }
        "interface" => {
            let lang = LANGUAGES.get(s.language.max(0) as usize).map(|l| l.1).unwrap_or("Automatic").to_string();
            rows.push(Row {
                label: "Language",
                help: String::new(),
                modified: s.language != 0,
                disabled_reason: None,
                badge: if s.language != 0 { Some(("Restart required", false)) } else { None },
                control: dropdown_control(root, theme, "dd-lang", lang, Dropdown::Language, cx),
                extra: None,
                reset: Some(Box::new(|s| s.language = 0)),
            });
            rows.push(segmented_row(root, cx, theme, "seg-uimode", "Window at launch", "", UiDisplayMode::ALL, &["Windowed", "Maximized", "Fullscreen"], |s| s.ui_display_mode, |s, v| s.ui_display_mode = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-connwarn", "Connection warnings", "", |s| s.connection_warnings, |s, v| s.connection_warnings = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-confwarn", "Config warnings", "", |s| s.configuration_warnings, |s, v| s.configuration_warnings = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-discord", "Discord status", "", |s| s.rich_presence, |s, v| s.rich_presence = v, None));
        }
        "advanced" => {
            rows.push(segmented_row(root, cx, theme, "seg-decoder", "Decoder", "", VideoDecoder::ALL, &["Auto", "Hardware", "Software"], |s| s.video_decoder_selection, |s, v| s.video_decoder_selection = v, None));
            if is_macos {
                rows.push(Row {
                    label: "Renderer",
                    help: String::new(),
                    modified: s.renderer_selection != d.renderer_selection,
                    disabled_reason: None,
                    badge: None,
                    control: dropdown_control(root, theme, "dd-renderer", s.renderer_selection.label().to_string(), Dropdown::Renderer, cx),
                    extra: None,
                    reset: Some(Box::new({
                        let v = d.renderer_selection;
                        move |s| s.renderer_selection = v
                    })),
                });
            }
            rows.push(toggle_row(root, cx, theme, "tg-mdns", "LAN discovery", "", |s| s.enable_mdns, |s, v| s.enable_mdns = v, None));
            rows.push(toggle_row(root, cx, theme, "tg-netblock", "Detect blocking", "Explains firewall failures.", |s| s.detect_network_blocking, |s, v| s.detect_network_blocking = v, None));
            let detected = root.helper_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into());
            rows.push(Row {
                label: "Streaming helper",
                help: format!("Detected: {detected}"),
                modified: !s.helper_path.is_empty(),
                disabled_reason: None,
                badge: None,
                control: div().w(px(260.)).child(root.settings_view.helper.clone()).into_any_element(),
                extra: None,
                reset: Some(Box::new(|s| s.helper_path.clear())),
            });
        }
        "about" => {
            let link_row = |label: &'static str, url: &str| Row {
                label,
                help: String::new(),
                modified: false,
                disabled_reason: None,
                badge: None,
                control: {
                    let url = url.to_string();
                    button(label, "Open").ghost().icon(icon::EXTERNAL_LINK).on_click(move |_, _, cx| cx.open_url(&url)).into_any_element()
                },
                extra: None,
                reset: None,
            };
            rows.push(Row {
                label: "Version",
                help: String::new(),
                modified: false,
                disabled_reason: None,
                badge: None,
                control: mono_sm(theme, format!("sloplight {}", env!("CARGO_PKG_VERSION"))).into_any_element(),
                extra: None,
                reset: None,
            });
            rows.push(link_row("Setup guide", "https://github.com/moonlight-stream/moonlight-docs/wiki/Setup-Guide"));
            rows.push(link_row("Troubleshooting", "https://github.com/moonlight-stream/moonlight-docs/wiki/Troubleshooting"));
            rows.push(link_row("Log file", &format!("file://{}", crate::log_path().display())));
            rows.push(link_row("Gamepad mapping", "https://github.com/moonlight-stream/moonlight-docs/wiki/Gamepad-Mapping"));
            rows.push(link_row("Moonlight Discord", "https://moonlight-stream.org/discord"));
        }
        _ => {}
    }
    rows
}

/// What a setting resets to: the defaults, or what the app's settings follow
fn reset_target(root: &Root) -> Settings {
    root.app_settings.as_ref().map_or_else(Settings::default, |a| a.base.clone())
}

/// Sections and rows that are the same for every app
const SHARED_ONLY_SECTIONS: &[&str] = &["interface", "about"];
const SHARED_ONLY_ROWS: &[&str] = &["Preset", "Launcher shortcut", "Window picker shortcut", "LAN discovery", "Detect blocking", "Streaming helper"];

/// Rows only our server implements
const SLOPLIGHT_ROWS: &[&str] = &["Efficient encoding", "Quiet when idle", "Local cursor", "Mouse sensitivity", "Trackpad gestures", "Sync clipboard", "Quit Desktop too"];

pub fn section_shown(root: &Root, id: &str) -> bool {
    (cfg!(target_os = "macos") || id != "appwindows") && (root.app_settings.is_none() || !SHARED_ONLY_SECTIONS.contains(&id))
}

/// Sensitivity is on a log scale from 0.25x to 4x, 1x in the middle
fn sensitivity_at(t: f32) -> f64 {
    2f64.powf(t as f64 * 4. - 2.)
}

fn sensitivity_fraction(v: f64) -> f32 {
    ((v.log2() + 2.) / 4.) as f32
}

fn mouse_sensitivity_control(root: &Root, theme: &Theme, s: &Settings, cx: &mut Context<Root>) -> AnyElement {
    let linked = root.settings_view.mouse_linked;
    let axis = |vertical: bool, value: f64, input: Entity<TextInput>, cx: &mut Context<Root>| {
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().w(px(64.)).child(text_sm(theme, if vertical { "Vertical" } else { "Horizontal" })))
            .child(div().w(px(140.)).child(slider(theme, if vertical { "mouse-y" } else { "mouse-x" }, sensitivity_fraction(value), cx.listener(move |this, t: &f32, _, cx| {
                this.set_mouse_sensitivity(vertical, sensitivity_at(*t));
                this.after_settings_change(cx);
            }))))
            .child(numeric_control(theme, input, 52., "×"))
    };
    let lock = icon_button("mouse-linked", if linked { icon::LOCK } else { icon::LOCK_OPEN })
        .size(14., 8.)
        .toggled(linked)
        .tooltip(if linked { "Set directions separately" } else { "Same for both directions" }, None)
        .on_click(cx.listener(|this, _, _, cx| {
            this.settings_view.mouse_linked = !this.settings_view.mouse_linked;
            if this.settings_view.mouse_linked {
                let x = this.edited_settings().mouse_sensitivity_x;
                this.set_mouse_sensitivity(false, x);
            }
            this.after_settings_change(cx);
        }));
    div()
        .flex()
        .flex_col()
        .child(axis(false, s.mouse_sensitivity_x, root.settings_view.mouse_x.clone(), cx))
        .child(div().flex().items_center().gap(px(6.)).child(div().w(px(64. + 8. + 140. + 8.))).child(div().w(px(52.)).flex().justify_center().child(lock)).child(text_sm(theme, "×").invisible()))
        .child(axis(true, s.mouse_sensitivity_y, root.settings_view.mouse_y.clone(), cx))
        .into_any_element()
}

fn render_row(theme: &Theme, row: Row, index: usize, last: bool, scoped: bool, cx: &mut Context<Root>) -> AnyElement {
    let disabled = row.disabled_reason.is_some();
    let label_color = if disabled { theme.text_disabled } else { theme.text };
    let help = row.disabled_reason.map(|r| r.to_string()).unwrap_or(row.help);
    let reset = row.reset;
    let modified = row.modified;
    div()
        .id(gpui::ElementId::NamedInteger("setting-row".into(), index as u64))
        .group("row")
        .flex()
        .flex_col()
        .w_full()
        .when(!last, |d| d.border_b_1().border_color(theme.border))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(16.))
                .w_full()
                .min_w(px(0.))
                .pt(px(8.))
                .pb(px(8.))
                .px(px(8.))
                .mx(px(-8.))
                .rounded(px(4.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .flex_1()
                        .min_w(px(0.))
                        .max_w(gpui::relative(0.66))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(div().text_color(label_color).child(row.label))
                                .when_some(row.badge, |d, (text, _)| d.child(badge(theme, text, theme.warning, theme.warning_subtle)))
                                // The reset button's slot is always reserved so the
                                // label line doesn't shift when a setting becomes
                                // modified (or is reset back to its default).
                                .when(reset.is_some(), |d| {
                                    if modified {
                                        d.child(
                                            icon_button(gpui::ElementId::NamedInteger("reset".into(), index as u64), icon::ROTATE_CCW)
                                                .size(20., 12.)
                                                .tooltip(if scoped { "Inherit" } else { "Reset to default" }, None)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(r) = &reset {
                                                        r(this.edited_settings_mut());
                                                    }
                                                    this.after_settings_change(cx);
                                                })),
                                        )
                                    } else {
                                        d.child(div().flex_none().w(px(20.)).h(px(20.)))
                                    }
                                }),
                        )
                        .when(!help.is_empty(), |d| d.child(text_sm(theme, help).w_full().when(disabled, |t| t.text_color(theme.text_disabled)))),
                )
                .child(div().flex().items_center().gap(px(8.)).flex_none().children(row.extra).child(row.control)),
        )
        .into_any_element()
}

pub fn handle_key(root: &mut Root, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Root>) {
    let key = event.keystroke.key.as_str();
    let cmd = event.keystroke.modifiers.secondary(cx);
    match (key, cmd) {
        ("escape", _) => root.action_back(&crate::app::Back, _window, cx),
        ("up", true) => {
            if let Some(i) = (0..root.settings_view.section).rev().find(|i| section_shown(root, SECTIONS[*i].id)) {
                root.settings_view.section = i;
            }
            cx.notify();
        }
        ("down", true) => {
            if let Some(i) = (root.settings_view.section + 1..SECTIONS.len()).find(|i| section_shown(root, SECTIONS[*i].id)) {
                root.settings_view.section = i;
            }
            cx.notify();
        }
        ("z", true) => {
            if let Some(prev) = root.settings_view.last_change.take() {
                *root.edited_settings_mut() = prev;
                root.after_settings_change(cx);
            }
        }
        _ => {}
    }
}

/// Section list, shown in the sidebar slot while settings are open.
pub fn render_sections(root: &mut Root, theme: &Theme, cx: &mut Context<Root>) -> impl IntoElement {
    let filter = root.settings_view.filter_text.trim().to_lowercase();
    let filtering = !filter.is_empty();
    let current = root.settings_view.section;
    let mut nav = div().flex().flex_col().px(px(6.)).gap(px(1.));
    for (i, section) in SECTIONS.iter().enumerate() {
        if !section_shown(root, section.id) {
            continue;
        }
        let selected = i == current && !filtering;
        let matches = !filtering || section_rows(section.id).iter().any(|r| r.to_lowercase().contains(&filter)) || section.title.to_lowercase().contains(&filter);
        let hover_bg = theme.element_hover;
        nav = nav.child(
            div()
                .id(gpui::ElementId::NamedInteger("section".into(), i as u64))
                .flex()
                .items_center()
                .h(px(28.))
                .px(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(selected, |d| d.bg(theme.selection))
                .when(!selected, |d| d.hover(move |s| s.bg(hover_bg)))
                .when(filtering && !matches, |d| d.opacity(0.4))
                .child(div().flex_1().text_color(if selected { theme.text } else { theme.text_muted }).child(section.title))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_view.section = i;
                    if !this.settings_view.filter_text.is_empty() {
                        this.settings_view.filter_text.clear();
                        this.settings_view.filter.update(cx, |f, cx| f.clear(cx));
                    }
                    this.focus_main(cx);
                    cx.notify();
                })),
        );
    }
    nav
}

/// Settings rows for the current section (or all matching sections while filtering).
pub fn render_content(root: &mut Root, theme: &Theme, content_w: f32, window: &mut Window, cx: &mut Context<Root>) -> impl IntoElement {
    let col_offset = crate::theme::layout(content_w, Root::body_height(window)).settings_offset;
    let filter = root.settings_view.filter_text.trim().to_lowercase();
    let filtering = !filter.is_empty();
    let current = root.settings_view.section;

    let mut content = div().flex().flex_col().w_full().max_w(px(640. + 24. + 16.)).min_w(px(0.)).pl(px(24.)).pr(px(16.)).pb(px(32.));
    let mut row_index = 0usize;
    let scoped = root.app_settings.is_some();
    if let Some(app) = &root.app_settings {
        content = content.child(div().pt(px(4.)).pb(px(12.)).child(callout(theme, CalloutKind::Info, format!("Changes apply to {} only. Unchanged settings follow {}.", app.app_name, app.base_name.as_deref().unwrap_or("the ones for all apps")))));
    }
    let foreign_host = match &root.app_settings {
        Some(app) => root.host_by_uuid(&app.uuid).is_some_and(|h| h.is_online() && !h.is_sloplight),
        None => root.hosts.iter().any(|h| h.is_online() && h.is_paired() && !h.is_sloplight),
    };
    let sections_to_show: Vec<usize> = if filtering { (0..SECTIONS.len()).filter(|i| section_shown(root, SECTIONS[*i].id)).collect() } else { vec![current] };
    for si in sections_to_show {
        let section = &SECTIONS[si];
        let rows: Vec<Row> = build_rows(root, theme, section.id, cx)
            .into_iter()
            .filter(|r| !scoped || !SHARED_ONLY_ROWS.contains(&r.label))
            .filter(|r| !filtering || r.label.to_lowercase().contains(&filter) || r.help.to_lowercase().contains(&filter))
            .map(|mut r| {
                if foreign_host && (section.id == "appwindows" || SLOPLIGHT_ROWS.contains(&r.label)) {
                    r.badge = Some(("Needs Sloplight host", true));
                }
                r
            })
            .collect();
        if rows.is_empty() {
            continue;
        }
        let description = section.description;
        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .pt(px(if filtering { 20. } else { 4. }))
                .pb(px(6.))
                .border_b_1()
                .border_color(theme.border)
                .child(text_lg(theme, section.title))
                .when(!description.is_empty(), |d| d.child(text_sm(theme, description).w_full())),
        );
        let n = rows.len();
        let mut items = div().flex().flex_col();
        for (k, row) in rows.into_iter().enumerate() {
            items = items.child(render_row(theme, row, row_index, k + 1 == n, scoped, cx));
            row_index += 1;
        }
        content = content.child(items);
    }
    if row_index == 0 {
        content = content.child(div().pt(px(24.)).child(text_sm(theme, format!("No settings match \"{}\"", root.settings_view.filter_text))));
    }
    div().id("settings-content").flex_1().min_h(px(0.)).overflow_y_scroll().child(div().pl(px(col_offset)).child(content))
}

#[allow(dead_code)]
pub fn type_sm() -> gpui::Pixels {
    type_scale::SM
}
