//! The display mode a launch session asks for, and on Windows the display helper APPLY request
//! built from it

use serde::Deserialize;
use serde_json::Value;

use crate::config;

const VERIFY_ONLY: u8 = 1;
const ENSURE_ONLY_DISPLAY: u8 = 4;

/// The launch session fields that pick the display mode
#[derive(Deserialize, Default)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    pub resolution_override: Option<(i32, i32)>,
    /// rtsp_stream::effective_hdr_requested
    pub hdr_requested: bool,
    pub client_display_mode_override: bool,
    pub client_display_refresh_millihz: u32,
    pub framegen_refresh_rate: Option<i32>,
    pub framegen_refresh_millihz: Option<u32>,
}

/// libdisplaydevice's SingleDisplayConfiguration; `prep` is its DevicePreparation
#[derive(Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Configuration {
    pub device_id: String,
    pub prep: u8,
    pub resolution: Option<(u32, u32)>,
    pub refresh: Option<(u32, u32)>,
    pub hdr: Option<bool>,
}

pub enum Parsed {
    Failed,
    Disabled,
    Configured(Configuration),
}

fn trim(value: &str) -> &str {
    value.trim_matches([' ', '\t', '\r', '\n'])
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit())
}

/// `Err` when invalid, none when empty
fn parse_resolution(input: &str) -> Result<Option<(u32, u32)>, ()> {
    let value = trim(input).replace('×', "x");
    if value.is_empty() {
        return Ok(None);
    }
    let (width, height) = value.split_once('x').ok_or(())?;
    if !is_digits(width) || !is_digits(height) {
        return Err(());
    }
    Ok(Some((
        width.parse().map_err(|_| ())?,
        height.parse().map_err(|_| ())?,
    )))
}

/// `Err` when invalid, none when empty
fn parse_refresh_rate(input: &str, decimal: bool) -> Result<Option<(u32, u32)>, ()> {
    let value = trim(input);
    if value.is_empty() {
        return Ok(None);
    }
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) if decimal && is_digits(fraction) => (whole, fraction),
        Some(_) => return Err(()),
        None => (value, ""),
    };
    if !is_digits(whole) {
        return Err(());
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    let numerator = format!("{whole}{fraction}").parse().map_err(|_| ())?;
    let denominator = 10u64
        .checked_pow(fraction.len() as u32)
        .map_or(0, |value| value as u32);
    Ok(Some((numerator, denominator)))
}

/// 60/1 and 60000/1000 are the same rate
fn same_rate(a: (u32, u32), b: (u32, u32)) -> bool {
    if a.1 == 0 || b.1 == 0 {
        return a == b;
    }
    u64::from(a.0) * u64::from(b.1) == u64::from(b.0) * u64::from(a.1)
}

fn get_str<'a>(dd: &'a Value, name: &str) -> &'a str {
    dd[name].as_str().unwrap_or_default()
}

fn get_option(dd: &Value, name: &str) -> u64 {
    dd[name].as_u64().unwrap_or(0)
}

fn parse_resolution_option(dd: &Value, mode: &Mode, out: &mut Configuration) -> bool {
    if let Some((width, height)) = mode.resolution_override {
        if width <= 0 || height <= 0 {
            return false;
        }
        out.resolution = Some((width as u32, height as u32));
        return true;
    }
    let from_session = |out: &mut Configuration| {
        if mode.width < 0 || mode.height < 0 {
            return false;
        }
        out.resolution = Some((mode.width as u32, mode.height as u32));
        true
    };
    if mode.client_display_mode_override {
        return from_session(out);
    }
    match get_option(dd, "resolution_option") {
        1 => from_session(out),
        2 => {
            out.resolution = parse_resolution(get_str(dd, "manual_resolution")).unwrap_or(None);
            out.resolution.is_some()
        }
        _ => true,
    }
}

fn get_effective_refresh_millihz(mode: &Mode) -> u32 {
    match (mode.framegen_refresh_millihz, mode.framegen_refresh_rate) {
        (Some(millihz), _) if millihz > 0 => millihz,
        _ if mode.client_display_refresh_millihz > 0 => mode.client_display_refresh_millihz,
        (_, Some(rate)) if rate > 0 => (rate as u32).wrapping_mul(1000),
        _ if mode.fps > 0 => (mode.fps as u32).wrapping_mul(1000),
        _ => 0,
    }
}

fn parse_refresh_option(dd: &Value, mode: &Mode, out: &mut Configuration) -> bool {
    if mode.client_display_mode_override {
        let millihz = if mode.client_display_refresh_millihz > 0 {
            mode.client_display_refresh_millihz
        } else if mode.fps > 0 {
            (mode.fps as u32).wrapping_mul(1000)
        } else {
            return false;
        };
        out.refresh = Some((millihz, 1000));
        return true;
    }
    match get_option(dd, "refresh_rate_option") {
        1 => {
            let millihz = get_effective_refresh_millihz(mode);
            // A zero FPS is a valid explicit value
            if millihz == 0 && mode.fps < 0 {
                return false;
            }
            out.refresh = Some((millihz, 1000));
        }
        2 => {
            out.refresh =
                parse_refresh_rate(get_str(dd, "manual_refresh_rate"), true).unwrap_or(None);
            return out.refresh.is_some();
        }
        3 => out.refresh = Some((10000, 1)),
        _ => {}
    }
    true
}

/// False for an invalid remapping; `refresh_remapped` tells whether a rule set the refresh rate
fn remap(dd: &Value, mode: &Mode, out: &mut Configuration, refresh_remapped: &mut bool) -> bool {
    if mode.client_display_mode_override {
        return true;
    }
    let (map_resolution, map_fps) = (
        get_option(dd, "resolution_option") == 1,
        get_option(dd, "refresh_rate_option") == 1,
    );
    let entries = match (map_resolution, map_fps) {
        (true, true) => "mixed",
        (true, false) => "resolution_only",
        (false, true) => "refresh_rate_only",
        (false, false) => return true,
    };
    let empty = Vec::new();
    for entry in dd["mode_remapping"][entries].as_array().unwrap_or(&empty) {
        let field = |name| get_str(entry, name);
        let (mut requested_resolution, mut final_resolution) = (None, None);
        let (mut requested_fps, mut final_fps) = (None, None);
        if map_resolution {
            let (Ok(requested), Ok(target)) = (
                parse_resolution(field("requested_resolution")),
                parse_resolution(field("final_resolution")),
            ) else {
                return false;
            };
            (requested_resolution, final_resolution) = (requested, target);
        }
        if map_fps {
            // The requested FPS selects an integer client rate, a remapped mode may be fractional
            let (Ok(requested), Ok(target)) = (
                parse_refresh_rate(field("requested_fps"), false),
                parse_refresh_rate(field("final_refresh_rate"), true),
            ) else {
                return false;
            };
            (requested_fps, final_fps) = (requested, target);
        }
        if final_resolution.is_none() && final_fps.is_none() {
            return false;
        }
        // Rules match the streamed FPS, before the display refresh is promoted
        if requested_resolution.is_some_and(|requested| Some(requested) != out.resolution)
            || requested_fps.is_some_and(|requested| {
                mode.fps < 0 || !same_rate(requested, (mode.fps as u32, 1))
            })
        {
            continue;
        }
        if final_resolution.is_some() {
            out.resolution = final_resolution;
        }
        if final_fps.is_some() {
            out.refresh = final_fps;
        }
        *refresh_remapped = final_fps.is_some();
        break;
    }
    true
}

/// display_device::parse_configuration: `preparation` is config::video_t::dd_t::config_option_e,
/// `output_name` the active output
pub fn parse_configuration(
    preparation: u8,
    output_name: &str,
    rtx_hdr: bool,
    mode: &Mode,
) -> Parsed {
    if !(VERIFY_ONLY..=ENSURE_ONLY_DISPLAY).contains(&preparation) {
        return Parsed::Disabled;
    }
    let dd = config::get_setting("video", "dd");
    let mut out = Configuration {
        device_id: output_name.into(),
        prep: preparation - 1,
        ..Default::default()
    };
    out.hdr = if rtx_hdr {
        Some(false)
    } else if dd["wa"]["dummy_plug_hdr10"].as_bool().unwrap_or(false) {
        Some(true)
    } else {
        (get_option(&dd, "hdr_option") == 1).then_some(mode.hdr_requested)
    };
    if !parse_resolution_option(&dd, mode, &mut out)
        || !parse_refresh_option(&dd, mode, &mut out)
        || !remap(&dd, mode, &mut out, &mut false)
    {
        return Parsed::Failed;
    }
    Parsed::Configured(out)
}

#[cfg(windows)]
pub use request::*;

#[cfg(windows)]
mod request {
    use std::collections::BTreeMap;
    use std::ffi::{CString, c_char, c_void};

    use display::types::{
        DevicePreparation, FloatingPoint, HdrState, Point, Rational, Resolution,
        SingleDisplayConfiguration,
    };
    use log::{debug, info, warn};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::{
        Configuration, ENSURE_ONLY_DISPLAY, Mode, Parsed, VERIFY_ONLY, get_option,
        parse_configuration, parse_resolution_option, remap,
    };
    use crate::vdbackend::{self, Driver};
    use crate::{WriteBytes, config, dhhost, displays};

    const ENSURE_ACTIVE: u8 = 2;
    const EXCLUSIVE: u8 = 0;
    const EXTENDED_PRIMARY_ISOLATED: u8 = 4;
    const SHARED: u8 = 2;
    const ISOLATED_OFFSET: i32 = 64000;

    /// The C++ the request builder needs
    #[repr(C)]
    pub struct Host {
        /// VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId without the generic fallback
        resolve_stable_device_id: unsafe extern "C" fn(
            stable_id: *const c_char,
            preferred_output: *const c_char,
            client_name: *const c_char,
            context: *mut c_void,
            write: WriteBytes,
        ) -> bool,
        /// remote_display_topology::coordinator_t::managed_client_identity_ids, one write each
        get_managed_clients: unsafe extern "C" fn(context: *mut c_void, write: WriteBytes),
        /// V-Sync is disabled without NVIDIA Control Panel frame limiting
        is_best_effort_refresh: extern "C" fn() -> bool,
        /// coordinator_t::saved_stream_placement of a node and the live nodes, as JSON; writes
        /// `{"position": {"x", "y"} or null, "primary": bool}`
        get_saved_placement: unsafe extern "C" fn(
            target: *const c_char,
            nodes: *const c_char,
            context: *mut c_void,
            write: WriteBytes,
        ),
    }

    /// Whether a manual refresh rate or a remapping rule sets the display's refresh rate
    fn is_refresh_overridden(mode: &Mode) -> bool {
        if mode.client_display_mode_override {
            return false;
        }
        let dd = config::get_setting("video", "dd");
        if get_option(&dd, "refresh_rate_option") == 2 {
            return true;
        }
        let mut out = Configuration::default();
        let mut remapped = false;
        parse_resolution_option(&dd, mode, &mut out)
            && remap(&dd, mode, &mut out, &mut remapped)
            && remapped
    }

    static HOST: std::sync::OnceLock<Host> = std::sync::OnceLock::new();

    pub fn init(host: Host) {
        let _ = HOST.set(host);
    }

    fn host() -> &'static Host {
        HOST.get().expect("display_request::init wasn't called")
    }

    unsafe extern "C" fn push_string(context: *mut c_void, data: *const u8, length: usize) {
        let strings = unsafe { &mut *context.cast::<Vec<String>>() };
        let bytes = unsafe { std::slice::from_raw_parts(data, length) };
        strings.push(String::from_utf8_lossy(bytes).into_owned());
    }

    fn to_cstring(value: &str) -> CString {
        CString::new(value.replace('\0', "")).unwrap_or_default()
    }

    /// A launch session as nvhttp marshals it, with the host state the request reads
    #[derive(Deserialize)]
    pub struct Session {
        #[serde(flatten)]
        pub mode: Mode,
        id: u32,
        unique_id: String,
        client_uuid: String,
        client_name: String,
        framegen_refresh_multiplier: i32,
        framegen_fixed_refresh: bool,
        framegen_fix: bool,
        app_virtual_screen: bool,
        virtual_display: bool,
        virtual_display_failed: bool,
        virtual_display_device_id: String,
        virtual_display_ready: bool,
        virtual_display_hdr_enabled: Option<bool>,
        /// config::video_t::virtual_display_mode_e, the session's override applied
        virtual_display_mode: u8,
        virtual_display_layout: u8,
        /// The session's config_option_e override, else the configured one
        preparation: u8,
        virtual_preparation_override: bool,
        output_name_override: Option<String>,
        topology_snapshot: Option<Vec<Vec<String>>>,
        pre_virtual_display_refresh_rates: Option<BTreeMap<String, (u32, u32)>>,
        /// config::get_active_output_name
        output_name: String,
        rtx_hdr: bool,
        /// The app has no command
        desktop_session: bool,
        windows_build: Option<u32>,
        log_details: bool,
    }

    impl Session {
        fn get_width(&self) -> i32 {
            self.mode
                .resolution_override
                .map_or(self.mode.width, |(width, _)| width)
        }

        fn get_height(&self) -> i32 {
            self.mode
                .resolution_override
                .map_or(self.mode.height, |(_, height)| height)
        }

        /// proc::display_policy::effective_preparation
        fn get_session_preparation(&self, virtual_intended: bool) -> u8 {
            if (self.virtual_display || virtual_intended)
                && self.virtual_preparation_override
                && self.preparation == VERIFY_ONLY
            {
                ENSURE_ACTIVE
            } else {
                self.preparation
            }
        }

        /// An exclusive virtual display takes the display alone even with display changes disabled
        fn get_preparation(&self, virtual_intended: bool) -> u8 {
            match self.get_session_preparation(virtual_intended) {
                0 if (self.virtual_display || virtual_intended)
                    && self.virtual_display_layout == EXCLUSIVE =>
                {
                    ENSURE_ONLY_DISPLAY
                }
                preparation => preparation,
            }
        }

        fn parse(&self, virtual_intended: bool) -> Parsed {
            parse_configuration(
                self.get_preparation(virtual_intended),
                &self.output_name,
                self.rtx_hdr,
                &self.mode,
            )
        }

        fn resolve_stable_device_id(
            &self,
            stable_id: &str,
            preferred: &str,
            client_name: &str,
        ) -> Option<String> {
            let mut ids = Vec::<String>::new();
            let (stable_id, preferred, client_name) = (
                to_cstring(stable_id),
                to_cstring(preferred),
                to_cstring(client_name),
            );
            unsafe {
                (host().resolve_stable_device_id)(
                    stable_id.as_ptr(),
                    preferred.as_ptr(),
                    client_name.as_ptr(),
                    (&raw mut ids).cast(),
                    push_string,
                )
            }
            .then(|| ids.concat())
        }

        fn resolve_virtual_device_id(&self) -> Option<String> {
            let stable_id = if self.virtual_display_mode != SHARED && !self.client_uuid.is_empty() {
                &self.client_uuid
            } else {
                &self.unique_id
            };
            let name = &self.client_name;
            (!self.virtual_display_device_id.is_empty())
                .then(|| {
                    self.resolve_stable_device_id(stable_id, &self.virtual_display_device_id, name)
                })
                .flatten()
                .or_else(|| {
                    (!name.is_empty())
                        .then(|| self.resolve_stable_device_id(stable_id, "", name))
                        .flatten()
                })
                .or_else(|| self.resolve_stable_device_id(stable_id, &self.output_name, name))
                .or_else(|| {
                    name.is_empty()
                        .then(|| {
                            vdbackend::resolve_any_device_id(Driver::of(
                                dhhost::uses_sunshine_driver(),
                            ))
                        })
                        .flatten()
                })
        }

        /// The OS rejects virtual display timings over its limit
        fn limit_refresh(&self, config: &mut Configuration) {
            let Some(refresh) = config.refresh else {
                return;
            };
            let height = match config.resolution {
                Some((_, height)) if height > 0 => height,
                _ => [
                    self.mode
                        .resolution_override
                        .map_or(0, |(_, height)| height),
                    self.mode.height,
                ]
                .into_iter()
                .find(|&height| height > 0)
                .map_or(1080, |height| height as u32),
            };
            let maximum = match self.windows_build {
                Some(build) if build >= 26100 => u32::MAX,
                // Pre-24H2 IddCx rejects horizontal scan frequencies above 1 MHz
                _ => 1_000_000_000 / height.max(1),
            };
            if get_rate(refresh) * 1000.0 > f64::from(maximum) {
                if self.log_details {
                    info!(
                        "Virtual display refresh limited to {maximum} mHz at height {height} for Windows build {}.",
                        self.windows_build.unwrap_or(0)
                    );
                } else {
                    info!("Virtual display refresh limited by platform policy.");
                }
                config.refresh = Some((maximum, 1000));
            }
        }

        /// The display configuration a new virtual display starts from
        pub fn get_initial_configuration(&self) -> Option<Configuration> {
            let Parsed::Configured(mut config) = self.parse(true) else {
                return None;
            };
            if self.rtx_hdr && self.mode.hdr_requested {
                config.hdr = Some(false);
            }
            self.limit_refresh(&mut config);
            Some(config)
        }

        /// rtsp_stream::effective_display_refresh_millihz
        fn get_display_refresh_millihz(&self) -> u32 {
            let mode = &self.mode;
            match (mode.framegen_refresh_millihz, mode.framegen_refresh_rate) {
                (Some(millihz), _) if millihz > 0 => millihz,
                _ if mode.client_display_refresh_millihz > 0 => mode.client_display_refresh_millihz,
                (_, Some(rate)) if rate > 0 => (rate as u32).saturating_mul(1000),
                _ if mode.fps > 0 => (mode.fps as u32).saturating_mul(1000),
                _ => 0,
            }
        }

        /// The virtual display's own refresh rate when an override or the OS limit changes it; the
        /// stream's FPS and game limiter stay
        pub fn get_virtual_display_refresh(&self) -> Option<u32> {
            let refresh = get_rate(self.get_initial_configuration()?.refresh?) * 1000.0;
            // Prefer-highest is a selection sentinel, not a rate to advertise
            if refresh <= 0.0 || refresh >= 10_000_000.0 {
                return None;
            }
            let millihz = (refresh + 0.000001) as u32;
            (millihz != self.get_display_refresh_millihz() || is_refresh_overridden(&self.mode))
                .then_some(millihz)
        }
    }

    fn get_rate((numerator, denominator): (u32, u32)) -> f64 {
        if denominator > 0 {
            f64::from(numerator) / f64::from(denominator)
        } else {
            f64::from(numerator)
        }
    }

    /// EnsureActive, EnsurePrimary or EnsureOnlyDisplay
    fn get_layout_prep(layout: u8) -> u8 {
        match layout {
            1 | 3 => 1,
            2 | 4 => 2,
            _ => 3,
        }
    }

    fn same_device(a: &str, b: &str) -> bool {
        a.eq_ignore_ascii_case(b)
    }

    fn contains_device(topology: &[Vec<String>], id: &str) -> bool {
        topology
            .iter()
            .flatten()
            .any(|candidate| same_device(candidate, id))
    }

    /// Keeps the live peer outputs while restoring missing members of the physical baseline
    fn merge_extended_topology(
        mut current: Vec<Vec<String>>,
        baseline: &[Vec<String>],
        target: &str,
    ) -> Vec<Vec<String>> {
        for group in baseline {
            let missing: Vec<String> = group
                .iter()
                .filter(|id| !contains_device(&current, id))
                .cloned()
                .collect();
            if missing.is_empty() {
                continue;
            }
            match current.iter_mut().find(|candidate| {
                group
                    .iter()
                    .any(|id| candidate.iter().any(|live| same_device(id, live)))
            }) {
                Some(existing) => existing.extend(missing),
                None => current.push(missing),
            }
        }
        if !target.is_empty() && !contains_device(&current, target) {
            current.push(vec![target.into()]);
        }
        current
    }

    fn get_minimum_refresh_fps(session: &Session) -> i32 {
        let multiplier = session.framegen_refresh_multiplier;
        let fps = session.mode.fps;
        if session
            .mode
            .framegen_refresh_rate
            .is_some_and(|rate| rate > 0)
            && multiplier > 1
            && fps > 0
        {
            fps.checked_mul(multiplier).unwrap_or(i32::MAX)
        } else {
            fps
        }
    }

    fn set_resolution_and_refresh(
        config: &mut Configuration,
        width: i32,
        height: i32,
        fps: i32,
        resolution_disabled: bool,
        refresh_disabled: bool,
    ) {
        if !resolution_disabled && config.resolution.is_none() && width > 0 && height > 0 {
            config.resolution = Some((width as u32, height as u32));
        }
        if !refresh_disabled && config.refresh.is_none() && fps > 0 {
            config.refresh = Some((fps as u32, 1));
        }
    }

    struct Request {
        /// 1 apply, 2 revert
        action: u8,
        config: Option<Configuration>,
        watchdog: bool,
        active_virtual_display: bool,
        active_device_id: Option<String>,
        topology: Vec<Vec<String>>,
        refresh_baseline: bool,
        positions: BTreeMap<String, Point>,
        refresh_overrides: BTreeMap<String, (u32, u32)>,
    }

    fn configure_virtual_display(
        session: &Session,
        request: &mut Request,
        fps: i32,
        minimum_fps: i32,
    ) -> bool {
        let Parsed::Configured(mut config) = session.parse(false) else {
            return false;
        };
        let target = session.resolve_virtual_device_id().unwrap_or_default();
        if target.is_empty() {
            warn!(
                "Display helper: virtual display target identity is not ready; skipping display configuration changes to avoid targeting a physical display."
            );
            return false;
        }
        let preparation = session.get_preparation(false);
        let layout = session.virtual_display_layout;
        config.device_id = target.clone();
        // VerifyOnly checks an already active extended target without preparing it
        if layout == EXCLUSIVE || preparation != VERIFY_ONLY {
            config.prep = get_layout_prep(layout);
        }
        if minimum_fps > 0
            && !session.framegen_fixed_refresh
            && !session.mode.client_display_mode_override
            && !is_refresh_overridden(&session.mode)
            && config
                .refresh
                .is_some_and(|refresh| get_rate(refresh) < f64::from(minimum_fps))
        {
            config.refresh = Some((minimum_fps as u32, 1));
        }
        let dd = config::get_setting("video", "dd");
        set_resolution_and_refresh(
            &mut config,
            session.get_width(),
            session.get_height(),
            fps,
            dd["resolution_option"].as_u64() == Some(0),
            dd["refresh_rate_option"].as_u64() == Some(0),
        );
        session.limit_refresh(&mut config);
        request.active_device_id = Some(target);
        request.active_virtual_display = true;
        request.config = Some(config);
        request.watchdog = true;
        true
    }

    fn configure_standard(session: &Session, request: &mut Request, fps: i32) -> bool {
        let dd = config::get_setting("video", "dd");
        let dummy_plug = dd["wa"]["dummy_plug_hdr10"].as_bool().unwrap_or(false);
        let effective_sdr =
            session.virtual_display && session.virtual_display_hdr_enabled == Some(false);
        let framegen_fix = session.framegen_fix;
        let dummy_mode = dummy_plug && !framegen_fix && !session.desktop_session;
        let best_effort_refresh = (host().is_best_effort_refresh)();
        let force_refresh = framegen_fix || (best_effort_refresh && !dummy_plug);
        let (width, height) = (session.get_width(), session.get_height());
        let resolution_disabled = dd["resolution_option"].as_u64() == Some(0);
        match session.parse(false) {
            Parsed::Configured(mut config) => {
                if session.virtual_display && !session.virtual_display_device_id.is_empty() {
                    config.device_id = session.virtual_display_device_id.clone();
                }
                if session.log_details {
                    info!(
                        "Display helper apply (standard): target device_id={} prep={}",
                        config.device_id, config.prep
                    );
                } else {
                    info!("Display helper applying standard display configuration.");
                }
                let layout = session.virtual_display_layout;
                if session.virtual_display
                    && (layout == EXCLUSIVE || session.get_preparation(false) != VERIFY_ONLY)
                {
                    config.prep = get_layout_prep(layout);
                }
                if dummy_mode {
                    config.refresh = Some((30, 1));
                }
                if dummy_plug && !session.desktop_session {
                    config.hdr = Some(true);
                }
                if session.rtx_hdr {
                    config.hdr = Some(false);
                }
                if effective_sdr && config.hdr == Some(true) {
                    warn!(
                        "Display helper apply: virtual target did not confirm HDR activation; requesting effective SDR while preserving topology and mode changes."
                    );
                    config.hdr = Some(false);
                }
                if force_refresh {
                    config.refresh = Some((10000, 1));
                    if !resolution_disabled
                        && config.resolution.is_none()
                        && width >= 0
                        && height >= 0
                    {
                        config.resolution = Some((width as u32, height as u32));
                    }
                }
                set_resolution_and_refresh(
                    &mut config,
                    width,
                    height,
                    fps,
                    resolution_disabled,
                    dd["refresh_rate_option"].as_u64() == Some(0),
                );
                request.config = Some(config);
            }
            Parsed::Disabled if dummy_mode => {
                request.config = Some(Configuration {
                    device_id: if session.virtual_display_device_id.is_empty() {
                        session.output_name.clone()
                    } else {
                        session.virtual_display_device_id.clone()
                    },
                    prep: 0,
                    resolution: (width >= 0 && height >= 0)
                        .then_some((width as u32, height as u32)),
                    refresh: Some((30, 1)),
                    hdr: Some(!session.rtx_hdr && !effective_sdr),
                });
            }
            Parsed::Disabled => request.action = 2,
            Parsed::Failed => return false,
        }
        true
    }

    fn get_saved_placement(target: &Value, nodes: &[Value]) -> Value {
        let mut placement = Vec::<String>::new();
        let (target, nodes) = (
            to_cstring(&target.to_string()),
            to_cstring(&Value::from(nodes.to_vec()).to_string()),
        );
        unsafe {
            (host().get_saved_placement)(
                target.as_ptr(),
                nodes.as_ptr(),
                (&raw mut placement).cast(),
                push_string,
            )
        };
        serde_json::from_str(&placement.concat()).unwrap_or(Value::Null)
    }

    fn add_monitor_positions(session: &Session, request: &mut Request) {
        let default_id = if session.virtual_display_device_id.is_empty() {
            session.output_name.clone()
        } else {
            session.virtual_display_device_id.clone()
        };
        if session.log_details {
            info!("Display helper topology: default device_id={default_id}");
        } else {
            info!("Display helper topology target selected.");
        }
        let preparation = session.get_preparation(false);
        let layout = session.virtual_display_layout;
        if !session.virtual_display {
            // A physical target's topology follows its device preparation
            if preparation == ENSURE_ONLY_DISPLAY && !default_id.is_empty() {
                request.topology = vec![vec![default_id]];
            }
            return;
        }
        if layout != EXCLUSIVE && preparation == VERIFY_ONLY {
            return;
        }
        let resolved = session
            .resolve_virtual_device_id()
            .filter(|id| !id.is_empty());
        let target_id = resolved.clone().unwrap_or_else(|| default_id.clone());
        if let Some(snapshot) = &session.topology_snapshot
            && layout != EXCLUSIVE
        {
            let merged_id = if session.virtual_display_device_id.is_empty() {
                &target_id
            } else {
                &session.virtual_display_device_id
            };
            if !merged_id.is_empty() {
                // The live merge keeps woken monitors, but the helper must forget its older
                // transaction too or it can drop a returned physical output again
                request.refresh_baseline = dhhost::get_physical_topology()
                    .iter()
                    .flatten()
                    .any(|id| !id.is_empty() && !contains_device(snapshot, id));
                let merged = merge_extended_topology(displays::get_topology(), snapshot, merged_id);
                if !merged.is_empty() {
                    request.topology = merged;
                }
            }
        }
        if layout == EXCLUSIVE {
            if !default_id.is_empty() {
                request.topology = vec![vec![default_id]];
            }
            return;
        }

        // Keep the live positions and move only this target, to its saved per-client placement
        let devices: Vec<_> = displays::enumerate_devices(false)
            .into_iter()
            .filter(|device| !device.device_id.is_empty())
            .filter_map(|device| Some((device.device_id, device.info?)))
            .collect();
        let mut managed = Vec::<String>::new();
        unsafe { (host().get_managed_clients)((&raw mut managed).cast(), push_string) };
        let mut nodes = Vec::new();
        let mut target = None;
        for (id, info) in &devices {
            request.positions.insert(id.clone(), info.origin_point);
            let physical = !dhhost::is_virtual_display_output(id);
            let mut node_id = id.clone();
            let (mut width, mut height) = (info.resolution.width, info.resolution.height);
            if same_device(id, &target_id) {
                node_id = session.client_uuid.clone();
                if let Some((w, h)) = request.config.as_ref().and_then(|config| config.resolution) {
                    (width, height) = (w, h);
                }
            } else if !physical
                && let Some(uuid) = managed.iter().find(|uuid| {
                    session
                        .resolve_stable_device_id(uuid, "", "")
                        .is_some_and(|peer| same_device(&peer, id))
                })
            {
                node_id = uuid.clone();
            }
            let node = json!({
                "id": node_id, "device_id": id, "physical": physical, "active": true,
                "primary": info.primary, "x": info.origin_point.x, "y": info.origin_point.y,
                "configured_mode": {"width": width as i32, "height": height as i32},
            });
            if same_device(id, &target_id) {
                target = Some(node.clone());
            }
            nodes.push(node);
        }
        let isolated = matches!(layout, 3 | 4);
        let mut placed = false;
        if let Some(target) = &target {
            let device_id = target["device_id"].as_str().unwrap_or_default().to_owned();
            let saved = if session.virtual_display_mode == SHARED {
                Value::Null
            } else {
                get_saved_placement(target, &nodes)
            };
            let position = &saved["position"];
            placed = position.is_object();
            if placed {
                let coordinate = |name: &str| position[name].as_i64().unwrap_or(0) as i32;
                request.positions.insert(
                    device_id.clone(),
                    Point {
                        x: coordinate("x"),
                        y: coordinate("y"),
                    },
                );
            }
            // A detached rule asks for primary without overriding an isolated layout
            if saved["primary"].as_bool() == Some(true)
                && (placed || !isolated)
                && let Some(config) = &mut request.config
            {
                config.prep = 2;
            }
            if request
                .config
                .as_ref()
                .is_some_and(|config| config.prep == 2)
                && (!isolated || placed)
            {
                let origin = request.positions[&device_id];
                for point in request.positions.values_mut() {
                    *point = Point {
                        x: point.x.saturating_sub(origin.x),
                        y: point.y.saturating_sub(origin.y),
                    };
                }
            }
        }

        let virtual_id = resolved.unwrap_or(default_id);
        if !isolated || placed {
            for (id, rate) in session.pre_virtual_display_refresh_rates.iter().flatten() {
                if virtual_id.is_empty() || !same_device(id, &virtual_id) {
                    request.refresh_overrides.insert(id.clone(), *rate);
                }
            }
            return;
        }
        if virtual_id.is_empty() {
            return;
        }
        if layout == EXTENDED_PRIMARY_ISOLATED {
            // The virtual display stays at the origin and every other display moves far away so
            // the mouse can't escape
            request
                .positions
                .insert(virtual_id.clone(), Point { x: 0, y: 0 });
            let others: Vec<_> = displays::enumerate_devices(false)
                .into_iter()
                .filter(|device| {
                    !device.device_id.is_empty() && !same_device(&device.device_id, &virtual_id)
                })
                .filter_map(|device| Some((device.device_id, device.info?.origin_point)))
                .collect();
            let (Some(min_x), Some(min_y)) = (
                others.iter().map(|(_, point)| point.x).min(),
                others.iter().map(|(_, point)| point.y).min(),
            ) else {
                return;
            };
            for (id, point) in others {
                request.positions.insert(
                    id,
                    Point {
                        x: point.x.saturating_add(ISOLATED_OFFSET.wrapping_sub(min_x)),
                        y: point.y.saturating_add(ISOLATED_OFFSET.wrapping_sub(min_y)),
                    },
                );
            }
            return;
        }
        for (id, info) in &devices {
            if !same_device(id, &virtual_id) {
                request.positions.insert(id.clone(), info.origin_point);
            }
        }
        request.positions.insert(
            virtual_id,
            Point {
                x: ISOLATED_OFFSET,
                y: ISOLATED_OFFSET,
            },
        );
    }

    fn to_display_configuration(config: Configuration) -> SingleDisplayConfiguration {
        SingleDisplayConfiguration {
            device_id: config.device_id,
            device_prep: match config.prep {
                1 => DevicePreparation::EnsureActive,
                2 => DevicePreparation::EnsurePrimary,
                3 => DevicePreparation::EnsureOnlyDisplay,
                _ => DevicePreparation::VerifyOnly,
            },
            resolution: config
                .resolution
                .map(|(width, height)| Resolution { width, height }),
            refresh_rate: config.refresh.map(|(numerator, denominator)| {
                FloatingPoint::Rational(Rational::new(numerator, denominator))
            }),
            hdr_state: config.hdr.map(|enabled| {
                if enabled {
                    HdrState::Enabled
                } else {
                    HdrState::Disabled
                }
            }),
        }
    }

    /// The APPLY (or REVERT) request for the session, none when nothing should change
    pub fn build_request(session: &Session) -> Option<dhhost::Request> {
        let preparation = session.get_session_preparation(false);
        let layout = session.virtual_display_layout;
        let physical_override = session
            .output_name_override
            .as_ref()
            .is_some_and(|name| name.is_empty() || !dhhost::is_virtual_display_output(name));
        if session.virtual_display && session.virtual_display_device_id.is_empty() {
            warn!(
                "Display helper: virtual display target identity is not ready; deferring display configuration changes."
            );
            return None;
        }
        if preparation == 0
            && (session.virtual_display && layout != EXCLUSIVE
                || !session.virtual_display && physical_override)
        {
            info!(
                "Display helper: physical output override with display configuration disabled; using capture target only."
            );
            return None;
        }
        if session.virtual_display_failed {
            info!(
                "Display helper: virtual display initialization failed; applying the normal physical-display fallback configuration."
            );
        }

        let framegen_rate = session.mode.framegen_refresh_rate.filter(|&rate| rate > 0);
        let display_fps = framegen_rate.unwrap_or(session.mode.fps);
        let minimum_fps = get_minimum_refresh_fps(session);
        let virtual_fps = display_fps.max(minimum_fps);
        let requests_virtual = session.virtual_display
            || matches!(session.virtual_display_mode, 1 | 2)
            || session.app_virtual_screen;
        if session.log_details {
            debug!(
                "Display helper request: layout={layout} width={} height={} fps={} framegen_refresh={framegen_rate:?} display_fps={display_fps} virtual_display_mode={} session_requests_virtual={requests_virtual} minimum_fps={minimum_fps} effective_display_fps={}",
                session.get_width(),
                session.get_height(),
                session.mode.fps,
                session.virtual_display_mode,
                if requests_virtual {
                    virtual_fps
                } else {
                    display_fps
                },
            );
        }
        let mut request = Request {
            action: 1,
            config: None,
            watchdog: false,
            active_virtual_display: session.virtual_display,
            active_device_id: None,
            topology: Vec::new(),
            refresh_baseline: false,
            positions: BTreeMap::new(),
            refresh_overrides: BTreeMap::new(),
        };
        let configured = if requests_virtual {
            configure_virtual_display(session, &mut request, virtual_fps, minimum_fps)
        } else {
            configure_standard(session, &mut request, display_fps)
        };
        if !configured {
            return None;
        }
        add_monitor_positions(session, &mut request);

        let refresh_rates: serde_json::Map<String, Value> = request
            .refresh_overrides
            .into_iter()
            .map(|(id, (num, den))| (id, json!({"num": num, "den": den})))
            .collect();
        let layouts = [
            "exclusive",
            "extended",
            "extended_primary",
            "extended_isolated",
            "extended_primary_isolated",
        ];
        serde_json::from_value(json!({
            "action": request.action,
            "configuration": request.config.map(to_display_configuration),
            "topology": {
                "topology": request.topology,
                "monitor_positions": request.positions,
                "primary_device": "",
                "refresh_settings_baseline": request.refresh_baseline,
                "device_refresh_rate_overrides": refresh_rates,
            },
            "hdr_toggle": false,
            "layout": layouts.get(usize::from(layout)).unwrap_or(&layouts[0]),
            "watchdog": request.watchdog,
            "session": {
                "id": session.id,
                "unique_id": session.unique_id,
                "client_uuid": session.client_uuid,
                "virtual_display": session.virtual_display,
                "virtual_display_device_id": session.virtual_display_device_id,
                "ready": session.virtual_display_ready,
                "active_virtual_display": request.active_virtual_display,
                "active_device_id": request.active_device_id.unwrap_or_else(|| session.virtual_display_device_id.clone()),
            },
        }))
        .ok()
    }
}
