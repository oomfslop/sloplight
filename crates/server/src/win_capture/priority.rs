//! The GPU scheduling priority of the process while it captures

use log::{error, info, warn};
use parking_lot::Mutex;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO,
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
    D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME, D3DKMT_WDDM_2_7_CAPS, D3DKMTCloseAdapter,
    D3DKMTGetProcessSchedulingPriorityClass, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo,
    D3DKMTSetProcessSchedulingPriorityClass, KMTQAITYPE_WDDM_2_7_CAPS,
};
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1;
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INC_BASE_PRIORITY_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::settings;
use crate::win::{borrow, own};

struct State {
    users: usize,
    /// What the last user restores, None if a user couldn't change it
    original: Option<D3DKMT_SCHEDULINGPRIORITYCLASS>,
    applied: Option<D3DKMT_SCHEDULINGPRIORITYCLASS>,
}

/// Captures can overlap, while one is opened again or with several streams
static STATE: Mutex<State> = Mutex::new(State {
    users: 0,
    original: None,
    applied: None,
});

fn get_priority() -> Option<D3DKMT_SCHEDULINGPRIORITYCLASS> {
    let mut priority = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
    let status =
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut priority) };
    if status.is_err() {
        warn!("Unable to query GPU priority for capture-scoped restoration");
        return None;
    }
    Some(priority)
}

fn set_priority(priority: D3DKMT_SCHEDULINGPRIORITYCLASS) -> bool {
    let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), priority) };
    if status.is_err() {
        warn!(
            "Unable to change capture-scoped GPU priority to {}",
            priority.0
        );
    }
    status.is_ok()
}

pub struct Boost(());

impl Boost {
    fn start(priority: D3DKMT_SCHEDULINGPRIORITYCLASS) -> Option<Self> {
        let mut state = STATE.lock();
        let current = get_priority();
        current?;
        // What something else set meanwhile is what to restore
        let original = if state.original.is_none() || current != state.applied {
            current
        } else {
            state.original
        };
        if !set_priority(priority) {
            return None;
        }
        state.original = original;
        state.applied = Some(priority);
        state.users += 1;
        Some(Self(()))
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        let mut state = STATE.lock();
        state.users -= 1;
        let Some(original) = state.original.filter(|_| state.users == 0) else {
            return;
        };
        // After a failure the next capture tries again
        if get_priority()
            .is_some_and(|current| Some(current) != state.applied || set_priority(original))
        {
            state.original = None;
            state.applied = None;
        }
    }
}

fn enable_privilege() {
    let enable = || -> windows::core::Result<()> {
        let mut token = HANDLE::default();
        let mut privilege = LUID::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )?;
            let token = own(token);
            LookupPrivilegeValueW(None, SE_INC_BASE_PRIORITY_NAME, &mut privilege)?;
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: privilege,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(borrow(&token), false, Some(&privileges), 0, None, None)
        }
    };
    if let Err(e) = enable() {
        warn!("Could not set privilege to increase GPU priority: {e}");
    }
}

fn is_hags_enabled(luid: LUID) -> bool {
    let mut adapter = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: luid,
        hAdapter: 0,
    };
    if unsafe { D3DKMTOpenAdapterFromLuid(&mut adapter) }.is_err() {
        error!("D3DKMTOpenAdapterFromLuid() failed while trying to determine GPU HAGS status");
        return false;
    }
    let mut caps = D3DKMT_WDDM_2_7_CAPS::default();
    let mut query = D3DKMT_QUERYADAPTERINFO {
        hAdapter: adapter.hAdapter,
        Type: KMTQAITYPE_WDDM_2_7_CAPS,
        pPrivateDriverData: (&raw mut caps).cast(),
        PrivateDriverDataSize: size_of_val(&caps) as u32,
    };
    let is_known = unsafe { D3DKMTQueryAdapterInfo(&mut query) }.is_ok();
    if !is_known {
        warn!("D3DKMTQueryAdapterInfo() failed while trying to determine GPU HAGS status");
    }
    let close = D3DKMT_CLOSEADAPTER {
        hAdapter: adapter.hAdapter,
    };
    if unsafe { D3DKMTCloseAdapter(&close) }.is_err() {
        error!("D3DKMTCloseAdapter() failed while trying to determine GPU HAGS status");
    }
    // HwSchEnabled
    is_known && unsafe { caps.Anonymous.Value } & 2 != 0
}

pub fn boost(adapter: &DXGI_ADAPTER_DESC1) -> Option<Boost> {
    enable_privilege();
    let has_hags = is_hags_enabled(adapter.AdapterLuid);
    // As of 2023.07, NVIDIA driver has unfixed bug(s) where "realtime" can cause unrecoverable encoding freeze or outright driver crash
    // This issue happens more frequently with HAGS, in DX12 games or when VRAM is filled close to max capacity
    let is_high = adapter.VendorId == 0x10de && has_hags && !settings::get().video.nv_realtime_hags;
    info!(
        "Active GPU has HAGS {}",
        if has_hags { "enabled" } else { "disabled" }
    );
    info!(
        "Using {} GPU priority",
        if is_high { "high" } else { "realtime" }
    );
    let boost = Boost::start(if is_high {
        D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH
    } else {
        D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME
    });
    if boost.is_none() {
        warn!(
            "Failed to adjust GPU priority. Please run application as administrator for optimal performance."
        );
    }
    boost
}
