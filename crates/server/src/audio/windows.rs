use std::array;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::mem;
use std::os::windows::io::OwnedHandle;
use std::path::PathBuf;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use log::{debug, error, info, warn};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName,
};
use windows::Win32::Foundation::{
    E_INVALIDARG, HANDLE, PROPERTYKEY, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, DEVICE_STATEMASK_ALL, EDataFlow, ERole, IAudioCaptureClient, IAudioClient,
    IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, PKEY_AudioEngine_DeviceFormat, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0, eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_BACK_LEFT, SPEAKER_BACK_RIGHT, SPEAKER_FRONT_CENTER,
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, SPEAKER_LOW_FREQUENCY, SPEAKER_SIDE_LEFT,
    SPEAKER_SIDE_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, CoCreateInstance, CoIncrementMTAUsage, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{
    GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, PCWSTR, implement, interface, w,
};

use super::timeline::Timeline;
use super::{Request, SAMPLE_RATE, Sample};
use crate::{config, dhclient, win};

const STEREO: u32 = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
const SURROUND_51: u32 =
    STEREO | SPEAKER_FRONT_CENTER | SPEAKER_LOW_FREQUENCY | SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT;
const SURROUND_51_SIDE: u32 =
    STEREO | SPEAKER_FRONT_CENTER | SPEAKER_LOW_FREQUENCY | SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;
const SURROUND_71: u32 = SURROUND_51 | SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;

/// Whether samples are floats, their container bits and valid bits
type Depth = (bool, u16, u16);

const FLOAT_32: Depth = (true, 32, 32);

struct Format {
    name: &'static str,
    channels: u16,
    /// The capture's mask first
    masks: &'static [u32],
    /// What a virtual sink is set to, by preference
    depths: [Depth; 5],
}

static FORMATS: [Format; 3] = [
    Format {
        name: "Stereo",
        channels: 2,
        masks: &[STEREO],
        // The 32-bit formats are a lower priority for stereo because using one will disable
        // Dolby/DTS spatial audio mode if the user enabled it on the Steam speaker
        depths: [
            (false, 32, 24),
            (false, 24, 24),
            (false, 16, 16),
            FLOAT_32,
            (false, 32, 32),
        ],
    },
    Format {
        name: "Surround 5.1",
        channels: 6,
        masks: &[SURROUND_51, SURROUND_51_SIDE],
        depths: [
            FLOAT_32,
            (false, 32, 32),
            (false, 32, 24),
            (false, 24, 24),
            (false, 16, 16),
        ],
    },
    Format {
        name: "Surround 7.1",
        channels: 8,
        masks: &[SURROUND_71],
        depths: [
            FLOAT_32,
            (false, 32, 32),
            (false, 32, 24),
            (false, 24, 24),
            (false, 16, 16),
        ],
    },
];

fn create_wave_format(
    (float, bits, valid_bits): Depth,
    channels: u16,
    mask: u32,
) -> WAVEFORMATEXTENSIBLE {
    let block_align = channels * bits / 8;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: SAMPLE_RATE as u32,
            nAvgBytesPerSec: SAMPLE_RATE as u32 * u32::from(block_align),
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: mask,
        SubFormat: if float {
            KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            KSDATAFORMAT_SUBTYPE_PCM
        },
    }
}

fn describe_format((float, _, valid_bits): Depth, channels: u16, mask: u32) -> String {
    let kind = if float { "F" } else { "S" };
    let layout = match mask {
        STEREO => "2.0",
        SURROUND_51 => "5.1",
        SURROUND_51_SIDE => "5.1 (sidespeakers)",
        SURROUND_71 => "7.1",
        _ => &format!("{channels} channels (unrecognized)"),
    };
    format!("[{kind}{valid_bits} {SAMPLE_RATE} {layout}]")
}

// Undocumented; only the methods with parameters may be called
#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn get_mix_format(&self) -> HRESULT;
    fn get_device_format(&self) -> HRESULT;
    fn reset_device_format(&self) -> HRESULT;
    fn set_device_format(
        &self,
        id: PCWSTR,
        endpoint: *mut WAVEFORMATEXTENSIBLE,
        mix: *mut WAVEFORMATEXTENSIBLE,
    ) -> HRESULT;
    fn get_processing_period(&self) -> HRESULT;
    fn set_processing_period(&self) -> HRESULT;
    fn get_share_mode(&self) -> HRESULT;
    fn set_share_mode(&self) -> HRESULT;
    fn get_property_value(&self) -> HRESULT;
    fn set_property_value(&self) -> HRESULT;
    fn set_default_endpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
    fn set_endpoint_visibility(&self, id: PCWSTR, visible: i32) -> HRESULT;
}

enum Event<'a> {
    DefaultChanged,
    /// A device was added or became active
    Arrived(&'a str),
}

#[implement(IMMNotificationClient)]
struct Notifications(Box<dyn Fn(Event) + Send + Sync>);

impl Notifications {
    fn report_arrival(&self, id: &PCWSTR) {
        let id = if id.is_null() {
            String::new()
        } else {
            unsafe { id.to_hstring() }.to_string_lossy()
        };
        (self.0)(Event::Arrived(&id));
    }
}

impl IMMNotificationClient_Impl for Notifications_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if state == DEVICE_STATE_ACTIVE {
            self.report_arrival(id);
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.report_arrival(id);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender {
            (self.0)(Event::DefaultChanged);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _id: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

struct Listener {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl Listener {
    fn register(
        enumerator: &IMMDeviceEnumerator,
        report: impl Fn(Event) + Send + Sync + 'static,
    ) -> windows::core::Result<Self> {
        let client: IMMNotificationClient = Notifications(Box::new(report)).into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }?;
        Ok(Listener {
            enumerator: enumerator.clone(),
            client,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

const ROLES: [ERole; 3] = [eConsole, eMultimedia, eCommunications];

/// What identifies an endpoint: its ID, friendly name, description and its adapter's friendly
/// name, in the order they are matched
type Names = [Option<String>; 4];

fn name_steam_speakers() -> Names {
    [None, None, None, Some("Steam Streaming Speakers".into())]
}

/// A role to give back to its original endpoint
#[derive(Clone)]
struct RoleRestore {
    role: ERole,
    /// Empty for whatever Windows prefers to Steam's speakers
    preferred: String,
    /// The endpoint we gave the role; any other one is the user's newer choice
    expected: String,
    /// Steam's speakers are being hidden, which moves the role
    falling_back: bool,
}

/// The state of role assignment in the whole process. Each assignment starts a new epoch, which
/// retires the previous one and its restore worker.
#[derive(Default)]
struct Registry {
    epoch: u64,
    desired: [String; 3],
    pending: Vec<RoleRestore>,
    steam: String,
    /// The console endpoint that waits to be restored
    preferred: String,
    worker: Option<(Sender<()>, JoinHandle<()>)>,
    /// Kept so an endpoint can be found again after it disappeared
    names: HashMap<String, Names>,
}

impl Registry {
    fn publish(&mut self, role: &RoleRestore) {
        if let Some(pending) = self.pending.iter_mut().find(|r| r.role == role.role) {
            pending.clone_from(role);
        }
    }

    fn forget(&mut self, role: &RoleRestore) {
        self.pending.retain(|pending| pending.role != role.role);
        if self.pending.is_empty() {
            self.steam.clear();
        }
        if role.role == eConsole && self.preferred == role.preferred {
            self.preferred.clear();
        }
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

/// What an assignment takes over from the previous one
struct Handoff {
    epoch: u64,
    steam: String,
    pending: Vec<RoleRestore>,
}

fn begin(desired: [String; 3]) -> Handoff {
    let mut registry = REGISTRY.lock().unwrap();
    registry.epoch += 1;
    registry.desired = desired;
    if let Some((wake, _)) = registry.worker.take() {
        let _ = wake.send(());
    }
    Handoff {
        epoch: registry.epoch,
        steam: mem::take(&mut registry.steam),
        pending: mem::take(&mut registry.pending),
    }
}

/// False once a newer assignment started
fn update(epoch: u64, change: impl FnOnce(&mut Registry)) -> bool {
    let mut registry = REGISTRY.lock().unwrap();
    let current = registry.epoch == epoch;
    if current {
        change(&mut registry);
    }
    current
}

fn is_current(epoch: u64) -> bool {
    update(epoch, |_| ())
}

fn set_desired(epoch: u64, role: ERole, id: &str) -> bool {
    update(epoch, |registry| {
        registry.desired[role.0 as usize] = id.into()
    })
}

/// The pending restores whose roles still have the endpoint we gave them
fn keep_owned(pending: Vec<RoleRestore>, steam: &str, current: &[String; 3]) -> Vec<RoleRestore> {
    pending
        .into_iter()
        .filter_map(|mut role| {
            let id = &current[role.role.0 as usize];
            let moved = role.falling_back && !steam.is_empty() && role.expected == steam;
            if role.preferred.is_empty()
                || id.is_empty()
                || !(moved || *id == role.expected || *id == role.preferred)
            {
                return None;
            }
            role.expected.clone_from(id);
            role.falling_back = false;
            Some(role)
        })
        .collect()
}

/// Restores the roles in the background, once their endpoints are there
fn start_restore(steam: String, roles: Vec<RoleRestore>, epoch: u64, can_fall_back: bool) {
    let mut registry = REGISTRY.lock().unwrap();
    if registry.epoch != epoch {
        return;
    }
    let (wake, wakes) = mpsc::channel();
    let worker = thread::Builder::new().name("audio::restore".into()).spawn({
        let (steam, roles, wake) = (steam.clone(), roles.clone(), wake.clone());
        move || match Devices::open() {
            Some(devices) => {
                devices.restore_roles(&steam, roles, epoch, can_fall_back, wake, &wakes);
            }
            None => {
                update(epoch, |registry| {
                    roles.iter().for_each(|role| registry.forget(role));
                });
            }
        }
    });
    match worker {
        Ok(worker) => {
            registry.worker = Some((wake, worker));
            let console = roles
                .iter()
                .find(|role| role.role == eConsole && !role.preferred.is_empty());
            match console {
                Some(role) if role.preferred == steam => {}
                Some(role) => registry.preferred.clone_from(&role.preferred),
                None => registry.preferred.clear(),
            }
            registry.steam = steam;
            registry.pending = roles;
        }
        Err(e) => error!("Couldn't start restoring audio roles: {e}"),
    }
}

/// Ends the restore worker. It must not exit with the process: that could leave Steam's speakers
/// hidden.
pub fn stop() {
    let worker = {
        let mut registry = REGISTRY.lock().unwrap();
        registry.epoch += 1;
        registry.worker.take()
    };
    if let Some((wake, worker)) = worker {
        let _ = wake.send(());
        let _ = worker.join();
    }
}

/// Moves the default away from Steam's speakers after an interrupted session
pub fn recover() {
    let Some(devices) = Devices::open() else {
        return;
    };
    devices.heal_visibility();
    if let Some((epoch, steam)) = devices.begin_reset() {
        let mut roles = devices.list_steam_roles(&steam, "");
        devices.fall_back(&steam, &mut roles, epoch);
    }
}

/// Endpoint visibility is persisted device state: if the process dies while Steam's speakers are
/// hidden, they stay hidden across reboots and can't be found among active devices. This marker
/// is the only record that we hid them and must show them again.
fn get_marker_path() -> PathBuf {
    PathBuf::from(config::get_appdata()).join("steam_audio_visibility_recovery.txt")
}

enum Retry {
    /// Restored, or the user chose another endpoint
    Released,
    Unavailable,
    Failed,
    Superseded,
}

enum FallBack {
    Done,
    NoDevice,
    Superseded,
    Failed,
}

struct Devices {
    enumerator: IMMDeviceEnumerator,
    policy: IPolicyConfig,
}

// Both belong to the multithreaded apartment, which `open` keeps alive and which every thread
// that doesn't initialize COM is in.
unsafe impl Send for Devices {}
unsafe impl Sync for Devices {}

impl Devices {
    fn open() -> Option<Self> {
        static APARTMENT: LazyLock<bool> =
            LazyLock::new(|| unsafe { CoIncrementMTAUsage() }.is_ok());
        if !*APARTMENT {
            error!("Couldn't initialize COM for audio");
            return None;
        }
        const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
        let policy = unsafe { CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }
            .inspect_err(|e| error!("Couldn't create audio policy config: {e}"))
            .ok()?;
        let enumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .inspect_err(|e| error!("Couldn't create Device Enumerator: {e}"))
            .ok()?;
        Some(Devices { enumerator, policy })
    }

    fn get_default_device(&self, role: ERole) -> Option<IMMDevice> {
        unsafe { self.enumerator.GetDefaultAudioEndpoint(eRender, role) }
            .inspect_err(|e| error!("Couldn't get default audio endpoint: {e}"))
            .ok()
    }

    /// The ID of the role's endpoint, empty if there is none
    fn get_default(&self, role: ERole) -> String {
        self.get_default_device(role)
            .and_then(|device| get_id(&device))
            .unwrap_or_default()
    }

    fn get_defaults(&self) -> [String; 3] {
        ROLES.map(|role| self.get_default(role))
    }

    fn list(&self, states: DEVICE_STATE) -> Vec<(IMMDevice, Names)> {
        let list = || unsafe {
            let collection = self.enumerator.EnumAudioEndpoints(eRender, states)?;
            Ok((0..collection.GetCount()?)
                .filter_map(|index| {
                    let device = collection.Item(index).ok()?;
                    let names = get_names(&device)?.0;
                    Some((device, names))
                })
                .collect())
        };
        list().unwrap_or_else(|e: windows::core::Error| {
            error!("Couldn't enumerate: {e}");
            Vec::new()
        })
    }

    /// The ID of the active endpoint with one of these names
    fn find(&self, wanted: &Names) -> Option<String> {
        let mut devices = self.list(DEVICE_STATE_ACTIVE);
        let index = wanted.iter().enumerate().find_map(|(field, name)| {
            name.as_ref()?;
            devices.iter().position(|(_, names)| names[field] == *name)
        })?;
        devices.swap_remove(index).1[0].take()
    }

    /// The ID or a name of an endpoint, as configured
    fn find_named(&self, name: &str) -> Option<String> {
        self.find(&array::from_fn(|_| Some(name.into())))
    }

    /// Remembers the endpoint's names for when it's gone
    fn remember_names(&self, id: &str) -> Option<Names> {
        if let Some(names) = REGISTRY.lock().unwrap().names.get(id) {
            return Some(names.clone());
        }
        let device = unsafe { self.enumerator.GetDevice(&HSTRING::from(id)) }.ok()?;
        let (names, complete) = get_names(&device)?;
        if complete {
            REGISTRY
                .lock()
                .unwrap()
                .names
                .insert(id.into(), names.clone());
        }
        Some(names)
    }

    fn set_default(&self, role: ERole, id: &str) -> HRESULT {
        unsafe {
            self.policy
                .set_default_endpoint(PCWSTR(HSTRING::from(id).as_ptr()), role)
        }
    }

    fn set_visible(&self, id: &str, visible: bool) -> HRESULT {
        unsafe {
            self.policy
                .set_endpoint_visibility(PCWSTR(HSTRING::from(id).as_ptr()), visible.into())
        }
    }

    /// None once a newer assignment started
    fn assign(&self, epoch: u64, role: ERole, id: &str) -> Option<HRESULT> {
        if !set_desired(epoch, role, id) {
            return None;
        }
        let status = self.set_default(role, id);
        if !is_current(epoch) {
            self.reassert(role);
            return None;
        }
        if status.is_err() {
            warn!(
                "Couldn't assign/restore audio endpoint for role [{}]: {status}",
                role.0
            );
        }
        Some(status)
    }

    /// A policy call may return after a newer assignment has already written. Follows the epoch
    /// until one repair lands for a still-current target.
    fn reassert(&self, role: ERole) {
        for _ in 0..3 {
            let (epoch, desired) = {
                let registry = REGISTRY.lock().unwrap();
                (registry.epoch, registry.desired[role.0 as usize].clone())
            };
            if desired.is_empty() {
                return;
            }
            let status = self.set_default(role, &desired);
            if status.is_err() {
                warn!(
                    "Couldn't reassert the current audio endpoint for role [{}]: {status}",
                    role.0
                );
                continue;
            }
            let registry = REGISTRY.lock().unwrap();
            if registry.epoch == epoch && registry.desired[role.0 as usize] == desired {
                return;
            }
        }
    }

    /// Accepts the endpoint the user chose
    fn adopt(&self, epoch: u64, role: ERole) -> bool {
        set_desired(epoch, role, &self.get_default(role))
    }

    /// None if Steam's speakers aren't the default, which leaves a newer default alone
    fn begin_reset(&self) -> Option<(u64, String)> {
        let epoch = begin(self.get_defaults()).epoch;
        let steam = self.find(&name_steam_speakers())?;
        if self.get_default(eConsole) != steam {
            update(epoch, |registry| registry.preferred.clear());
            return None;
        }
        Some((epoch, steam))
    }

    fn list_steam_roles(&self, steam: &str, preferred: &str) -> Vec<RoleRestore> {
        ROLES
            .into_iter()
            .filter(|role| self.get_default(*role) == steam)
            .map(|role| RoleRestore {
                role,
                preferred: preferred.into(),
                expected: steam.into(),
                falling_back: false,
            })
            .collect()
    }

    fn heal_visibility(&self) {
        let path = get_marker_path();
        if !path.exists() {
            return;
        }
        // The ID is only a hint: a corrupt marker still means a transition was interrupted
        let marker = fs::read(&path).unwrap_or_default();
        let marker = String::from_utf8_lossy(&marker);
        let marked = marker.lines().next().unwrap_or_default().trim();
        let steam = name_steam_speakers();
        let mut found = None;
        for (device, names) in self.list(DEVICE_STATE(DEVICE_STATEMASK_ALL)) {
            if names[0].as_deref() != Some(marked) && names[3] != steam[3] {
                continue;
            }
            let Ok(state) = (unsafe { device.GetState() }) else {
                continue;
            };
            let visible = state == DEVICE_STATE_ACTIVE;
            found = names[0].clone().map(|id| (id, visible));
            // Duplicate registrations can leave an active sibling next to the hidden endpoint
            if !visible {
                break;
            }
        }
        match found {
            None => info!(
                "Steam audio visibility marker present, but no matching endpoint was found; keeping the marker"
            ),
            Some((_, true)) => {
                let _ = fs::remove_file(path);
            }
            Some((id, false)) => {
                let status = self.set_visible(&id, true);
                if status.is_err() {
                    warn!("Couldn't restore Steam audio endpoint visibility: {status}");
                    return;
                }
                let _ = fs::remove_file(path);
                info!("Restored Steam audio endpoint visibility after an interrupted transition");
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn install_steam_speakers(&self) {
        use windows::Win32::Devices::DeviceAndDriverInstallation::{
            DIINSTALLDRIVER_FLAGS, DiInstallDriverW,
        };
        use windows::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
        };

        // The installation may replace only some of the roles' endpoints
        let previous = self.get_defaults();
        let path = win::get_env_path("CommonProgramFiles(x86)")
            .unwrap_or_default()
            .join(r"Steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf");
        let path = HSTRING::from(path.as_os_str());
        if let Err(e) = unsafe { DiInstallDriverW(None, &path, DIINSTALLDRIVER_FLAGS(0), None) } {
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                warn!("Administrator privileges are required to install Steam Streaming Speakers");
            } else if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || e.code() == ERROR_PATH_NOT_FOUND.to_hresult()
            {
                info!(
                    "Steam audio drivers not found. This is expected if you don't have Steam installed."
                );
            } else {
                warn!("Failed to install Steam audio drivers: {e}");
            }
            return;
        }
        info!("Successfully installed Steam Streaming Speakers");
        // The audio subsystem takes a while to reconfigure
        thread::sleep(Duration::from_secs(5));
        let Some(steam) = self.find(&name_steam_speakers()) else {
            return;
        };
        for (role, previous) in ROLES.into_iter().zip(previous) {
            if previous.is_empty() || self.get_default(role) != steam {
                continue;
            }
            let status = self.set_default(role, &previous);
            if status.is_err() {
                warn!(
                    "Couldn't restore pre-install audio endpoint for role [{}]: {status}",
                    role.0
                );
            }
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn install_steam_speakers(&self) {
        warn!("Unable to install Steam Streaming Speakers on unknown architecture");
    }

    /// Finds the sink and, for a virtual one, sets the format in its name. Nothing listens to
    /// virtual sinks, so their formats can change seamlessly.
    fn prepare_sink(&self, sink: &str) -> Option<String> {
        let Some((format, id)) = parse_virtual_sink(sink) else {
            let id = self.find_named(sink);
            if id.is_none() {
                error!("Couldn't find audio sink {sink}");
            }
            return id;
        };
        // Switching from a 16-bit device to a 24-bit one has been known to cause glitches for
        // some users
        let valid_bits = self.get_default_depth();
        for depth in format
            .depths
            .into_iter()
            .filter(|depth| depth.2 == valid_bits)
        {
            for &mask in format.masks {
                let mut wave_format = create_wave_format(depth, format.channels, mask);
                let mut mix = WAVEFORMATEXTENSIBLE::default();
                let id = HSTRING::from(id);
                let status = unsafe {
                    self.policy
                        .set_device_format(PCWSTR(id.as_ptr()), &mut wave_format, &mut mix)
                };
                if status.is_ok() {
                    info!(
                        "Changed virtual audio sink format to {}",
                        describe_format(depth, format.channels, mask)
                    );
                    return Some(id.to_string_lossy());
                }
            }
        }
        error!("Couldn't set virtual audio sink waveformat");
        None
    }

    fn get_default_depth(&self) -> u16 {
        let read = || unsafe {
            let store = self
                .get_default_device(eConsole)?
                .OpenPropertyStore(STGM_READ)
                .ok()?;
            let value = store.GetValue(&PKEY_AudioEngine_DeviceFormat).ok()?;
            let value = &value.Anonymous.Anonymous;
            if value.vt != VT_BLOB
                || (value.Anonymous.blob.cbSize as usize) < size_of::<WAVEFORMATEXTENSIBLE>()
            {
                return None;
            }
            let format = value
                .Anonymous
                .blob
                .pBlobData
                .cast::<WAVEFORMATEXTENSIBLE>();
            Some(format.read_unaligned().Samples.wValidBitsPerSample)
        };
        let Some(bits) = read() else {
            return 32;
        };
        info!("Virtual audio device will use {bits}-bit to match default device");
        bits
    }

    fn retry(&self, role: &RoleRestore, epoch: u64) -> Retry {
        if !is_current(epoch) {
            return Retry::Superseded;
        }
        let release = || {
            if self.adopt(epoch, role.role) {
                Retry::Released
            } else {
                Retry::Superseded
            }
        };
        if self.get_default(role.role) != role.expected {
            return release();
        }
        if role.preferred.is_empty() {
            return Retry::Unavailable;
        }
        let Some(target) = self
            .remember_names(&role.preferred)
            .and_then(|names| self.find(&names))
        else {
            return Retry::Unavailable;
        };
        if self.get_default(role.role) != role.expected {
            return release();
        }
        match self.assign(epoch, role.role, &target) {
            None => Retry::Superseded,
            Some(status) if status.is_err() => Retry::Failed,
            Some(_) => {
                info!(
                    "Restored captured audio endpoint for role [{}]",
                    role.role.0
                );
                Retry::Released
            }
        }
    }

    /// Hides Steam's speakers, so Windows picks other endpoints for the roles they still have,
    /// and shows them again
    fn fall_back(&self, steam: &str, roles: &mut [RoleRestore], epoch: u64) -> FallBack {
        let owned: Vec<_> = roles
            .iter_mut()
            .filter(|role| role.expected == steam && self.get_default(role.role) == steam)
            .collect();
        if owned.is_empty() {
            return FallBack::Done;
        }
        if !is_current(epoch) {
            return FallBack::Superseded;
        }
        if dhclient::is_shutdown_requested() {
            info!("Skipping the Steam audio visibility fallback during shutdown");
            return FallBack::Failed;
        }
        let marker = get_marker_path();
        if let Err(e) = fs::write(&marker, format!("{steam}\n")) {
            warn!(
                "Couldn't record the Steam audio visibility transition; skipping the visibility fallback: {e}"
            );
            return FallBack::Failed;
        }
        let mut owned: Vec<_> = owned
            .into_iter()
            .map(|role| {
                role.falling_back = true;
                (role, String::new())
            })
            .collect();
        // Published before Windows moves any role, so a new stream can tell the endpoint it
        // finds from the user's choice
        if !update(epoch, |registry| {
            owned.iter().for_each(|(role, _)| registry.publish(role));
        }) {
            return FallBack::Superseded;
        }

        let hidden = self.set_visible(steam, false);
        if hidden.is_ok() {
            for (role, fallback) in &mut owned {
                *fallback = self.get_default(role.role);
            }
        }
        let mut shown = self.set_visible(steam, true);
        for _ in 0..2 {
            if shown.is_err() {
                thread::sleep(Duration::from_millis(250));
                shown = self.set_visible(steam, true);
            }
        }
        if shown.is_ok() {
            let _ = fs::remove_file(marker);
        } else {
            warn!("Failed to enable Steam audio device: {shown}");
        }
        if !is_current(epoch) {
            ROLES.into_iter().for_each(|role| self.reassert(role));
            return FallBack::Superseded;
        }
        if hidden.is_err() {
            warn!("Failed to disable Steam audio device: {hidden}");
            return FallBack::Failed;
        }

        let mut no_device = false;
        let mut failures = 0;
        for (role, fallback) in owned {
            role.falling_back = false;
            let current = self.get_default(role.role);
            if current == steam && !fallback.is_empty() {
                match self.assign(epoch, role.role, &fallback) {
                    None => return FallBack::Superseded,
                    Some(status) if status.is_err() => failures += 1,
                    Some(_) => role.expected = fallback,
                }
            } else if current == steam {
                no_device = true;
            } else if current == fallback && !fallback.is_empty() {
                role.expected = fallback;
            } else {
                if !self.adopt(epoch, role.role) {
                    return FallBack::Superseded;
                }
                update(epoch, |registry| registry.forget(role));
                role.expected.clear();
                continue;
            }
            if !update(epoch, |registry| {
                registry.publish(role);
                registry.desired[role.role.0 as usize].clone_from(&role.expected);
            }) {
                self.reassert(role.role);
                return FallBack::Superseded;
            }
        }
        if shown.is_err() {
            return FallBack::Failed;
        }
        if failures > 0 {
            warn!(
                "Keeping {failures} failed role-specific audio fallback reset(s) queued for retry"
            );
            return FallBack::Done;
        }
        if no_device {
            return FallBack::NoDevice;
        }
        info!("Successfully reset default audio device");
        FallBack::Done
    }

    fn restore_roles(
        &self,
        steam: &str,
        mut roles: Vec<RoleRestore>,
        epoch: u64,
        mut can_fall_back: bool,
        wake: Sender<()>,
        wakes: &Receiver<()>,
    ) {
        let ignored = steam.to_owned();
        let listener = Listener::register(&self.enumerator, move |event| {
            if matches!(event, Event::Arrived(id) if id != ignored) {
                let _ = wake.send(());
            }
        })
        .inspect_err(|e| {
            warn!("Failed to register device arrival notification for background restore: {e}");
        });
        info!("Waiting in background to restore failed audio roles");
        let mut retry_fallback = true;
        while is_current(epoch) {
            let mut needs_fallback = false;
            let mut index = 0;
            while let Some(role) = roles.get(index) {
                let owned_by_steam = role.expected == steam;
                let released = match self.retry(role, epoch) {
                    Retry::Superseded => return,
                    Retry::Released => true,
                    Retry::Failed if !owned_by_steam => {
                        let released = self.get_default(role.role) != role.expected;
                        if released && !self.adopt(epoch, role.role) {
                            return;
                        }
                        released
                    }
                    Retry::Failed | Retry::Unavailable => {
                        needs_fallback |= owned_by_steam;
                        false
                    }
                };
                if released {
                    let role = roles.remove(index);
                    update(epoch, |registry| registry.forget(&role));
                } else {
                    index += 1;
                }
            }

            if needs_fallback && retry_fallback && can_fall_back {
                match self.fall_back(steam, &mut roles, epoch) {
                    FallBack::Done => {}
                    FallBack::Superseded => return,
                    // Steam's speakers aren't hidden again until another device arrives
                    FallBack::NoDevice => retry_fallback = false,
                    FallBack::Failed => {
                        if dhclient::is_shutdown_requested() {
                            update(epoch, |registry| {
                                roles.iter().for_each(|role| registry.forget(role));
                            });
                            return;
                        }
                        can_fall_back = false;
                        roles.iter_mut().for_each(|role| role.falling_back = false);
                        update(epoch, |registry| {
                            roles.iter().for_each(|role| registry.publish(role));
                        });
                    }
                }
            }

            // Without an original endpoint, a role only needs to leave Steam's speakers
            roles.retain(|role| {
                let done = role.expected.is_empty()
                    || role.preferred.is_empty() && (role.expected != steam || !can_fall_back);
                if done {
                    update(epoch, |registry| registry.forget(role));
                }
                !done
            });
            if roles.is_empty() {
                return;
            }

            let woken = wakes.recv_timeout(Duration::from_secs(1)).is_ok();
            while wakes.try_recv().is_ok() {}
            retry_fallback |= woken || listener.is_err();
        }
    }
}

fn get_id(device: &IMMDevice) -> Option<String> {
    let id = unsafe { device.GetId() }.ok()?;
    let text = unsafe { id.to_hstring() }.to_string_lossy();
    unsafe { CoTaskMemFree(Some(id.0.cast())) };
    Some(text)
}

/// The device's names, and whether all that it has could be read
fn get_names(device: &IMMDevice) -> Option<(Names, bool)> {
    let id = get_id(device)?;
    let store = unsafe { device.OpenPropertyStore(STGM_READ) };
    let read = |key| store.as_ref().ok().and_then(|store| read_text(store, key));
    let names = [
        Some(id),
        read(&PKEY_Device_FriendlyName),
        read(&PKEY_Device_DeviceDesc),
        read(&PKEY_DeviceInterface_FriendlyName),
    ];
    Some((names, store.is_ok()))
}

fn read_text(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    let value = unsafe { store.GetValue(key) }.ok()?;
    if value.vt() != VT_LPWSTR {
        return None;
    }
    let text = unsafe { value.Anonymous.Anonymous.Anonymous.pwszVal };
    (!text.is_null())
        .then(|| unsafe { text.to_hstring() }.to_string_lossy())
        .filter(|text| !text.is_empty())
}

/// Virtual sinks are named `virtual-(format name)(device ID)`
fn parse_virtual_sink(sink: &str) -> Option<(&'static Format, &str)> {
    let name = sink.strip_prefix("virtual-")?;
    FORMATS
        .iter()
        .find_map(|format| Some((format, name.strip_prefix(format.name)?)))
}

#[derive(Default)]
struct State {
    /// Each role's endpoint before the session
    captured: Option<[String; 3]>,
    /// The endpoint the roles were first assigned
    assigned: String,
    assigned_sink: String,
    capture_device: Option<String>,
}

pub struct Control {
    devices: Devices,
    state: Mutex<State>,
}

impl Control {
    pub fn open() -> Option<Self> {
        let devices = Devices::open()?;
        // Hidden speakers can't be found, and would be installed again
        devices.heal_visibility();
        if super::get_settings().install_steam_drivers
            && devices.find(&name_steam_speakers()).is_none()
        {
            devices.install_steam_speakers();
        }
        Some(Control {
            devices,
            state: Mutex::default(),
        })
    }

    pub fn get_sinks(&self) -> Option<Vec<String>> {
        let mut defaults = self.devices.get_defaults();
        if defaults[0].is_empty() {
            return None;
        }
        let steam = self.devices.find(&name_steam_speakers());
        {
            let mut registry = REGISTRY.lock().unwrap();
            if steam.as_ref() != Some(&defaults[0]) {
                registry.preferred.clear();
            } else if !registry.preferred.is_empty() {
                defaults[0].clone_from(&registry.preferred);
            }
        }
        let mut sinks = vec![defaults[0].clone()];
        for id in defaults.iter().filter(|id| !id.is_empty()) {
            self.devices.remember_names(id);
        }
        self.state.lock().unwrap().captured = Some(defaults);

        let configured = super::get_settings().virtual_sink;
        let virtual_sink = if configured.is_empty() {
            steam
        } else {
            let id = self.devices.find_named(&configured);
            if id.is_none() {
                warn!("Couldn't find the specified virtual audio sink {configured}");
            }
            id
        };
        if let Some(id) = virtual_sink {
            sinks.extend(
                FORMATS
                    .iter()
                    .map(|format| format!("virtual-{}{id}", format.name)),
            );
        }
        Some(sinks)
    }

    pub fn set_sink(&self, sink: &str, capture_only: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        if capture_only {
            let id = self.devices.find_named(sink);
            if id.is_none() {
                error!("Couldn't find audio sink {sink}");
                return false;
            }
            state.capture_device = id;
            return true;
        }
        self.assign_sink(&mut state, sink)
    }

    fn assign_sink(&self, state: &mut State, sink: &str) -> bool {
        let Some(id) = self.devices.prepare_sink(sink) else {
            return false;
        };
        let current = self.devices.get_defaults();
        let handoff = begin(array::from_fn(|_| id.clone()));
        let inherited = keep_owned(handoff.pending, &handoff.steam, &current);
        if state.assigned.is_empty() {
            let captured = state.captured.get_or_insert(current);
            for role in &inherited {
                captured[role.role.0 as usize].clone_from(&role.preferred);
            }
            state.assigned.clone_from(&id);
        }
        let mut failed = Vec::new();
        for role in ROLES {
            match self.devices.assign(handoff.epoch, role, &id) {
                None => return failed.is_empty(),
                Some(S_OK) => {}
                Some(_) => failed.push(role),
            }
        }
        if failed.is_empty() {
            if is_current(handoff.epoch) {
                state.assigned_sink = sink.into();
            }
            return true;
        }
        let roles: Vec<_> = inherited
            .into_iter()
            .filter(|role| failed.contains(&role.role))
            .collect();
        if !roles.is_empty() && !handoff.steam.is_empty() {
            start_restore(handoff.steam, roles, handoff.epoch, true);
        }
        false
    }

    /// Gives each role that still has our endpoint its original one. What can't be restored now
    /// is retried in the background.
    pub fn restore(&self, host: &str) {
        let state = self.state.lock().unwrap();
        let devices = &self.devices;
        let (Some(captured), false) = (&state.captured, state.assigned.is_empty()) else {
            let Some((epoch, steam)) = devices.begin_reset() else {
                return;
            };
            let mut preferred = host.to_owned();
            if host.is_empty() || host == steam {
                preferred.clone_from(&REGISTRY.lock().unwrap().preferred);
            }
            if preferred == steam {
                preferred.clear();
            }
            update(epoch, |registry| registry.preferred.clone_from(&preferred));
            let mut roles = Vec::new();
            let mut failed = false;
            for role in devices.list_steam_roles(&steam, &preferred) {
                match devices.retry(&role, epoch) {
                    Retry::Released => continue,
                    Retry::Superseded => return,
                    Retry::Failed => failed = true,
                    Retry::Unavailable => {}
                }
                roles.push(role);
            }
            if roles.is_empty() {
                update(epoch, |registry| registry.preferred.clear());
                return;
            }
            // Windows rejected the endpoint, so any other one has to do
            if failed {
                roles.iter_mut().for_each(|role| role.preferred.clear());
            }
            start_restore(steam, roles, epoch, failed || preferred.is_empty());
            return;
        };

        let assigned = &state.assigned;
        let current = devices.get_defaults();
        let is_restorable = |role: ERole| {
            let index = role.0 as usize;
            current[index] == *assigned
                && !captured[index].is_empty()
                && captured[index] != *assigned
        };
        let handoff = begin(ROLES.map(|role| {
            let endpoints = if is_restorable(role) {
                captured
            } else {
                &current
            };
            endpoints[role.0 as usize].clone()
        }));
        for role in ROLES.into_iter().filter(|role| is_restorable(*role)) {
            // MMDevice has no atomic default-role compare-and-set: a change during the write
            // can still be overwritten
            let latest = devices.get_default(role);
            if latest != *assigned {
                if !set_desired(handoff.epoch, role, &latest) {
                    return;
                }
                continue;
            }
            if devices
                .assign(handoff.epoch, role, &captured[role.0 as usize])
                .is_none()
            {
                return;
            }
        }

        let clear_preferred = || {
            update(handoff.epoch, |registry| registry.preferred.clear());
        };
        let Some(steam) = devices
            .find(&name_steam_speakers())
            .or_else(|| (!handoff.steam.is_empty()).then(|| handoff.steam.clone()))
        else {
            clear_preferred();
            return;
        };
        let current = devices.get_defaults();
        let mut roles = Vec::new();
        if *assigned == steam {
            for role in ROLES {
                let index = role.0 as usize;
                if current[index] == *assigned {
                    let original = captured[index].clone();
                    roles.push(RoleRestore {
                        role,
                        preferred: if original == *assigned {
                            String::new()
                        } else {
                            original
                        },
                        expected: assigned.clone(),
                        falling_back: false,
                    });
                }
            }
        }
        for inherited in keep_owned(handoff.pending, &handoff.steam, &current) {
            if roles.iter().all(|role| role.role != inherited.role) {
                roles.push(inherited);
            }
        }
        if roles.is_empty() {
            clear_preferred();
        } else {
            start_restore(steam, roles, handoff.epoch, true);
        }
    }

    pub fn open_microphone(&self, request: &Request) -> Option<Microphone<'_>> {
        let (device, resets_sink) = {
            let state = self.state.lock().unwrap();
            (
                state.capture_device.clone(),
                parse_virtual_sink(&state.assigned_sink).is_some(),
            )
        };
        Microphone::open(self, request, device, resets_sink)
            .inspect_err(|e| error!("Couldn't initialize audio capture: {e}"))
            .ok()
    }

    fn reset_sink(&self) {
        let mut state = self.state.lock().unwrap();
        let sink = state.assigned_sink.clone();
        info!("Resetting sink to [{sink}] after default changed");
        self.assign_sink(&mut state, &sink);
    }
}

fn read_clock() -> i64 {
    let (mut counter, mut frequency) = (0, 0);
    // These never fail since Windows XP
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(counter) * 10_000_000 / i128::from(frequency.max(1))) as i64
}

/// Reverts on drop, on the same thread: a capture never leaves it
struct ProAudioTask(Option<HANDLE>);

impl ProAudioTask {
    fn join() -> Self {
        let task = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut 0) };
        ProAudioTask(
            task.inspect_err(|e| {
                error!("Couldn't associate audio capture thread with Pro Audio MMCSS task: {e}");
            })
            .ok(),
        )
    }
}

impl Drop for ProAudioTask {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            let _ = unsafe { AvRevertMmThreadCharacteristics(task) };
        }
    }
}

pub struct Microphone<'a> {
    control: &'a Control,
    /// Whether a virtual sink takes the default back when it changes
    resets_sink: bool,
    _listener: Listener,
    /// None when a certain device is captured
    default_changed: Option<Arc<AtomicBool>>,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: OwnedHandle,
    _task: ProAudioTask,
    period_ms: u32,
    channels: usize,
    frame_samples: usize,
    samples: Vec<f32>,
    max_samples: usize,
    timeline: Option<Timeline>,
    timestamp_warning_logged: bool,
}

impl<'a> Microphone<'a> {
    fn open(
        control: &'a Control,
        request: &Request,
        device: Option<String>,
        resets_sink: bool,
    ) -> windows::core::Result<Self> {
        let enumerator = &control.devices.enumerator;
        let channels = request.mapping.len();
        let event = win::own(unsafe { CreateEventW(None, false, false, None) }?);
        let changed = Arc::new(AtomicBool::new(false));
        let listener = Listener::register(enumerator, {
            let changed = changed.clone();
            move |event| {
                if matches!(event, Event::DefaultChanged) {
                    changed.store(true, Relaxed);
                }
            }
        })?;
        let default_changed = device.is_none().then_some(changed);
        let device = match device {
            Some(id) => unsafe { enumerator.GetDevice(&HSTRING::from(id)) },
            None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) },
        }?;
        let client = open_client(&device, channels)?;

        let mut period = 0;
        unsafe { client.GetDevicePeriod(Some(&mut period), None) }?;
        let buffer_frames = unsafe { client.GetBufferSize() }? as usize;
        let capture = unsafe { client.GetService() }?;
        unsafe { client.SetEventHandle(win::borrow(&event)) }?;
        let task = ProAudioTask::join();
        let timeline = request.continuous.then(|| {
            Timeline::new(
                SAMPLE_RATE.into(),
                channels,
                request.frame_size as i64,
                (period * i64::from(SAMPLE_RATE) + 9_999_999) / 10_000_000,
                read_clock(),
            )
        });
        unsafe { client.Start() }?;
        Ok(Microphone {
            control,
            resets_sink,
            _listener: listener,
            default_changed,
            client,
            capture,
            event,
            _task: task,
            period_ms: ((period + 9999) / 10_000).clamp(1, 1000) as u32,
            channels,
            frame_samples: request.frame_size * channels,
            samples: Vec::new(),
            max_samples: buffer_frames.max(request.frame_size) * 2 * channels,
            timeline,
            timestamp_warning_logged: false,
        })
    }

    pub fn sample(&mut self) -> Sample {
        self.read_frame().unwrap_or_else(|end| end)
    }

    fn read_frame(&mut self) -> Result<Sample, Sample> {
        if self.timeline.is_none() {
            while self.samples.len() < self.frame_samples {
                if !self.read_packets(self.period_ms)? {
                    return Ok(Sample::Timeout);
                }
            }
            return Ok(Sample::Frame(
                self.samples.drain(..self.frame_samples).collect(),
            ));
        }
        // Drained before synthesizing silence, even after a timeout: an event may be late or
        // coalesced while a packet is already available
        let mut timeout = 0;
        loop {
            if let Some(timeline) = &mut self.timeline {
                timeline.advance(read_clock());
            }
            self.read_packets(timeout)?;
            if let Some(timeline) = &mut self.timeline {
                let now = read_clock();
                timeline.advance(now);
                if let Some(frame) = timeline.take(now) {
                    return Ok(Sample::Frame(frame));
                }
                timeout = timeline.get_wait_ms(now).min(self.period_ms);
            }
        }
    }

    /// Whether there were any
    fn read_packets(&mut self, timeout_ms: u32) -> Result<bool, Sample> {
        if self
            .default_changed
            .as_ref()
            .is_some_and(|changed| changed.swap(false, Relaxed))
        {
            if self.resets_sink {
                self.control.reset_sink();
            }
            return Err(Sample::Reinit);
        }
        // A timed out event doesn't prove the queue is empty
        let status = unsafe { WaitForSingleObject(win::borrow(&self.event), timeout_ms) };
        if status != WAIT_OBJECT_0 && status != WAIT_TIMEOUT {
            error!(
                "Couldn't wait for audio event: {}",
                windows::core::Error::from_thread()
            );
            return Err(Sample::Stop);
        }
        let end = |e: windows::core::Error| {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                return Sample::Reinit;
            }
            error!("Couldn't capture audio: {e}");
            Sample::Stop
        };
        let mut captured = false;
        while unsafe { self.capture.GetNextPacketSize() }.map_err(end)? > 0 {
            let mut data = ptr::null_mut();
            let (mut frames, mut flags) = (0, 0);
            let (mut position, mut timestamp) = (0, 0);
            unsafe {
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut position),
                    Some(&mut timestamp),
                )
            }
            .map_err(end)?;
            captured = true;
            let has = |flag: i32| flags & flag as u32 != 0;
            let discontinuity = has(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0);
            if discontinuity {
                debug!("Audio capture signaled buffer discontinuity");
            }
            let count = frames as usize * self.channels;
            let packet = (count > 0 && !data.is_null() && !has(AUDCLNT_BUFFERFLAGS_SILENT.0))
                .then(|| unsafe { slice::from_raw_parts(data.cast::<f32>(), count) });
            if let Some(timeline) = &mut self.timeline {
                let valid = !has(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0)
                    && timeline.put(timestamp, position, frames, packet, discontinuity);
                if !valid && !self.timestamp_warning_logged {
                    warn!("Ignoring audio packets with invalid capture timestamps");
                    self.timestamp_warning_logged = true;
                }
            } else {
                let length = count.min(self.max_samples - self.samples.len());
                if length < count {
                    warn!("Audio capture buffer overflow");
                }
                match packet {
                    Some(packet) => self.samples.extend_from_slice(&packet[..length]),
                    None => self.samples.resize(self.samples.len() + length, 0.0),
                }
            }
            let _ = unsafe { self.capture.ReleaseBuffer(frames) };
        }
        Ok(captured)
    }
}

impl Drop for Microphone<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

fn open_client(device: &IMMDevice, channels: usize) -> windows::core::Result<IAudioClient> {
    let format = FORMATS
        .iter()
        .find(|format| usize::from(format.channels) == channels)
        .ok_or(E_INVALIDARG)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }?;
    let mixer = unsafe { client.GetMixFormat() }?;
    let mixer_format = unsafe { mixer.read_unaligned() };
    let mut mask = format.masks[0];
    // Prefer the native channel layout of captured audio device when channel counts match
    if mixer_format.nChannels == format.channels
        && mixer_format.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16
        && mixer_format.cbSize >= 22
    {
        mask = unsafe { mixer.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() }.dwChannelMask;
    }
    unsafe { CoTaskMemFree(Some(mixer.cast::<c_void>())) };
    let (bits, rate) = (mixer_format.wBitsPerSample, mixer_format.nSamplesPerSec);
    info!(
        "Audio mixer format is {bits}-bit, {rate} Hz, {}",
        if rate == SAMPLE_RATE as u32 {
            "no resampling needed"
        } else {
            "will be resampled to 48000 by Windows"
        }
    );
    let wave_format = create_wave_format(FLOAT_32, format.channels, mask);
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0,
            0,
            (&raw const wave_format).cast(),
            None,
        )
    }?;
    info!(
        "Audio capture format is {}",
        describe_format(FLOAT_32, format.channels, mask)
    );
    Ok(client)
}
