use std::ffi::{OsStr, OsString};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use log::{info, warn};
use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTER_PERFDATA, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID,
    D3DKMT_QUERYADAPTERINFO, D3DKMT_QUERYSTATISTICS, D3DKMT_QUERYSTATISTICS_0,
    D3DKMT_QUERYSTATISTICS_ADAPTER, D3DKMT_QUERYSTATISTICS_QUERY_SEGMENT,
    D3DKMT_QUERYSTATISTICS_RESULT, D3DKMT_QUERYSTATISTICS_SEGMENT, D3DKMTCloseAdapter,
    D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, D3DKMTQueryStatistics,
    KMTQAITYPE_ADAPTERPERFDATA,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, FILETIME, LUID, MAX_PATH};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceIndexToLuid, FreeMibTable, GetBestInterfaceEx, GetIfEntry2, GetIfTable2,
    IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_ROW2,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_LUID_LH};
use windows::Win32::Networking::WinSock::{AF_INET, IN_ADDR, IN_ADDR_0, SOCKADDR_IN};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW,
    INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddCounterW, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{
    GetSystemDirectoryW, GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::core::{PCWSTR, w};

use super::{ClientGpu, Info, Interface, Stats};

/// A NET_LUID
pub type InterfaceId = u64;

fn from_wide(text: &[u16]) -> String {
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

pub fn read_cpu_times() -> Option<(u64, u64)> {
    let [mut idle, mut kernel, mut user] = [FILETIME::default(); 3];
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    let to_u64 =
        |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    // The kernel time includes the idle time
    let total = to_u64(kernel) + to_u64(user);
    Some((total.saturating_sub(to_u64(idle)), total))
}

/// Used and total bytes
pub fn read_memory() -> Option<(u64, u64)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some((
        status.ullTotalPhys - status.ullAvailPhys,
        status.ullTotalPhys,
    ))
}

/// The interface of the route to the internet, else the first one that is up
pub fn find_interface() -> Option<InterfaceId> {
    let destination = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_addr: u32::from_ne_bytes([8, 8, 8, 8]),
            },
        },
        ..Default::default()
    };
    let mut index = 0;
    let mut luid = NET_LUID_LH::default();
    if unsafe { GetBestInterfaceEx((&raw const destination).cast(), &mut index) } == 0
        && unsafe { ConvertInterfaceIndexToLuid(index, &mut luid) } == ERROR_SUCCESS
    {
        return Some(unsafe { luid.Value });
    }
    let mut table = ptr::null_mut();
    if unsafe { GetIfTable2(&mut table) } != ERROR_SUCCESS || table.is_null() {
        return None;
    }
    let rows = unsafe {
        std::slice::from_raw_parts(
            (&raw const (*table).Table).cast::<MIB_IF_ROW2>(),
            (*table).NumEntries as usize,
        )
    };
    let found = rows
        .iter()
        .find(|row| row.Type != IF_TYPE_SOFTWARE_LOOPBACK && row.OperStatus == IfOperStatusUp)
        .map(|row| unsafe { row.InterfaceLuid.Value });
    unsafe { FreeMibTable(table.cast()) };
    found
}

pub fn read_interface(luid: &InterfaceId) -> Option<Interface> {
    let mut row = MIB_IF_ROW2 {
        InterfaceLuid: NET_LUID_LH { Value: *luid },
        ..Default::default()
    };
    (unsafe { GetIfEntry2(&mut row) } == ERROR_SUCCESS).then(|| Interface {
        name: from_wide(&row.Alias),
        link_speed_mbps: row.ReceiveLinkSpeed / 1_000_000,
        received_bytes: row.InOctets,
        sent_bytes: row.OutOctets,
    })
}

/// A performance counter of every instance that matches a wildcard path
struct Counter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl Counter {
    fn open(path: PCWSTR) -> Option<Counter> {
        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(None, 0, &mut query) } != 0 {
            return None;
        }
        let mut counter = Counter {
            query,
            counter: PDH_HCOUNTER::default(),
        };
        // Falls back to the localized name
        if unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter.counter) } != 0
            && unsafe { PdhAddCounterW(query, path, 0, &mut counter.counter) } != 0
        {
            return None;
        }
        // Rate counters need a first collection
        unsafe { PdhCollectQueryData(query) };
        Some(counter)
    }

    /// The valid values with their instance names
    fn collect(&self) -> Option<Vec<(String, f64)>> {
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let (mut size, mut count) = (0, 0);
        let status = unsafe {
            PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None)
        };
        if status != PDH_MORE_DATA {
            return None;
        }
        // The names follow the items in the same buffer
        let mut items = vec![
            PDH_FMT_COUNTERVALUE_ITEM_W::default();
            (size as usize).div_ceil(size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>())
        ];
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                Some(items.as_mut_ptr()),
            )
        };
        if status != 0 {
            return None;
        }
        Some(
            items[..count as usize]
                .iter()
                .filter(|item| {
                    [PDH_CSTATUS_VALID_DATA, PDH_CSTATUS_NEW_DATA].contains(&item.FmtValue.CStatus)
                })
                .map(|item| {
                    let name = if item.szName.is_null() {
                        String::new()
                    } else {
                        String::from_utf16_lossy(unsafe { item.szName.as_wide() })
                    };
                    (name, unsafe { item.FmtValue.Anonymous.doubleValue })
                })
                .collect(),
        )
    }

    fn reset_rate(&self) {
        unsafe { PdhCollectQueryData(self.query) };
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// The load of all adapters and of the one whose instances contain `adapter`
fn collect_load(counter: Option<&Counter>, adapter: &str) -> (Option<f32>, Option<f32>) {
    let Some(values) = counter.and_then(Counter::collect) else {
        return (None, None);
    };
    let total: f64 = values.iter().map(|(_, value)| value).sum();
    let of_adapter = values
        .iter()
        .filter(|(name, value)| {
            !adapter.is_empty() && name.contains(adapter) && value.is_finite() && *value >= 0.0
        })
        .map(|(_, value)| *value)
        .reduce(|total, value| total + value);
    (
        Some(total.min(100.0) as f32),
        of_adapter.map(|value| value.min(100.0) as f32),
    )
}

/// The non-software adapter with the most dedicated memory, near enough to the one that
/// captures and encodes
#[derive(Default)]
struct Adapter {
    luid: LUID,
    name: String,
    vram_total: u64,
    /// Part of its counters' instance names
    instance: String,
}

impl Adapter {
    fn find() -> Option<Adapter> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        (0..)
            .map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok())
            .filter_map(|adapter| unsafe { adapter.GetDesc1() }.ok())
            .filter(|desc| {
                desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0
                    && desc.DedicatedVideoMemory > 0
            })
            .reduce(|best, desc| {
                if desc.DedicatedVideoMemory > best.DedicatedVideoMemory {
                    desc
                } else {
                    best
                }
            })
            .map(|desc| Adapter {
                luid: desc.AdapterLuid,
                name: from_wide(&desc.Description).trim_end_matches(' ').into(),
                vram_total: desc.DedicatedVideoMemory as u64,
                instance: format!(
                    "luid_0x{:08x}_0x{:08x}",
                    desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart
                ),
            })
    }

    fn collect_vram(&self, counter: Option<&Counter>) -> Option<u64> {
        let used: f64 = counter?
            .collect()?
            .into_iter()
            .filter(|(name, _)| name.contains(&self.instance))
            .map(|(_, value)| value)
            .sum();
        Some((used as u64).min(self.vram_total)).filter(|used| *used > 0)
    }
}

/// The kernel's adapter statistics. While the GPU hangs or resets the calls fail with a status,
/// where nvml.dll has crashed the process.
#[derive(Default)]
struct KernelStats {
    luid: LUID,
    handle: u32,
    /// Once these worked NVML isn't used again
    has_read_temperature: bool,
    has_read_vram: bool,
    /// The LUID may be stale after a driver restart
    has_failed: bool,
}

impl KernelStats {
    fn set_adapter(&mut self, luid: LUID) {
        if luid != self.luid {
            self.close();
            self.luid = luid;
        }
    }

    fn close(&mut self) {
        if self.handle != 0 {
            let _ = unsafe {
                D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
                    hAdapter: self.handle,
                })
            };
            self.handle = 0;
        }
    }

    fn read_temperature(&mut self) -> Option<f32> {
        if self.luid == LUID::default() {
            return None;
        }
        if self.handle == 0 {
            let mut open = D3DKMT_OPENADAPTERFROMLUID {
                AdapterLuid: self.luid,
                hAdapter: 0,
            };
            self.has_failed = unsafe { D3DKMTOpenAdapterFromLuid(&mut open) }.is_err();
            if self.has_failed {
                return None;
            }
            self.handle = open.hAdapter;
        }
        let mut data = D3DKMT_ADAPTER_PERFDATA::default();
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: self.handle,
            Type: KMTQAITYPE_ADAPTERPERFDATA,
            pPrivateDriverData: (&raw mut data).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTER_PERFDATA>() as u32,
        };
        self.has_failed = unsafe { D3DKMTQueryAdapterInfo(&mut query) }.is_err();
        if self.has_failed {
            self.close();
            return None;
        }
        if data.Temperature == 0 {
            return None;
        }
        self.has_read_temperature = true;
        // In tenths of a degree
        Some(data.Temperature as f32 / 10.0)
    }

    fn query(&self, segment: Option<u32>) -> Option<D3DKMT_QUERYSTATISTICS_RESULT> {
        const { assert!(size_of::<D3DKMT_QUERYSTATISTICS>() == 0x328) };
        let mut query = D3DKMT_QUERYSTATISTICS {
            Type: D3DKMT_QUERYSTATISTICS_ADAPTER,
            AdapterLuid: self.luid,
            ..Default::default()
        };
        if let Some(segment) = segment {
            query.Type = D3DKMT_QUERYSTATISTICS_SEGMENT;
            query.Anonymous = D3DKMT_QUERYSTATISTICS_0 {
                QuerySegment: D3DKMT_QUERYSTATISTICS_QUERY_SEGMENT { SegmentId: segment },
            };
        }
        // The kernel writes the result into the query
        unsafe { D3DKMTQueryStatistics(&raw mut query) }
            .is_ok()
            .then_some(query.QueryResult)
    }

    /// Used and total bytes of the dedicated segments
    fn read_vram(&mut self) -> Option<(u64, u64)> {
        if self.luid == LUID::default() {
            return None;
        }
        let adapter = self.query(None);
        self.has_failed = adapter.is_none();
        let segments = unsafe { adapter?.AdapterInformation.NbSegments }.min(16);
        let (used, total) = (0..segments)
            .filter_map(|segment| self.query(Some(segment)))
            .map(|result| unsafe { result.SegmentInformation })
            .filter(|segment| segment.Aperture == 0)
            .fold((0, 0), |(used, total), segment| {
                (used + segment.BytesResident, total + segment.CommitLimit)
            });
        if used == 0 && total == 0 {
            return None;
        }
        self.has_read_vram = true;
        Some((used, total))
    }
}

impl Drop for KernelStats {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_registry_text(key: PCWSTR, value: PCWSTR, flags: REG_ROUTINE_FLAGS) -> Option<Vec<u16>> {
    let mut text = [0u16; 512];
    let mut size = size_of_val(&text) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            value,
            flags,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let end = text.iter().position(|c| *c == 0)?;
    (end > 0).then(|| text[..end].to_vec())
}

/// Where old drivers installed NVML
fn find_registered_nvml() -> Option<PathBuf> {
    let path = read_registry_text(
        w!("SOFTWARE\\NVIDIA Corporation\\Global\\NVSMI"),
        w!("NVSMIPATH"),
        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_SUBKEY_WOW6464KEY,
    )?;
    let mut path = PathBuf::from(OsString::from_wide(&path));
    let is_library = path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("nvml.dll"));
    if !is_library {
        path.push("nvml.dll");
    }
    if !path.is_absolute() {
        warn!("host_stats(win): ignoring non-absolute NVML registry path");
        return None;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let attributes = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attributes == INVALID_FILE_ATTRIBUTES
        || attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT).0 != 0
    {
        warn!("host_stats(win): ignoring NVML registry path with unsafe file attributes");
        return None;
    }
    Some(path)
}

/// Loaded for the first sample the kernel can't give
static NVML: LazyLock<Option<Nvml>> = LazyLock::new(|| {
    let load = |path: &Path| Nvml::builder().lib_path(path.as_os_str()).init().ok();
    let mut system = [0; MAX_PATH as usize];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    let installed = system
        .get(..length)
        .filter(|system| !system.is_empty())
        .map(|system| PathBuf::from(OsString::from_wide(system)).join(OsStr::new("nvml.dll")))
        .filter(|path| path.exists());
    match installed {
        Some(path) => load(&path),
        None => load(&find_registered_nvml()?),
    }
});

/// Used and total bytes of the device nearest to `expected_total`, else the largest
fn read_nvml_vram(expected_total: u64) -> Option<(u64, u64)> {
    let nvml = NVML.as_ref()?;
    // `Device::memory_info` leaves out the reserved memory and needs driver 510
    let get_memory_info = *nvml.lib().nvmlDeviceGetMemoryInfo.as_ref().ok()?;
    let mut best: Option<(u64, u64)> = None;
    for index in 0..nvml.device_count().unwrap_or(1).max(1) {
        let Ok(device) = nvml.device_by_index(index) else {
            continue;
        };
        let mut memory = unsafe { zeroed() };
        if unsafe { get_memory_info(device.handle(), &mut memory) } != 0 || memory.total == 0 {
            continue;
        }
        let current = (memory.used, memory.total);
        if expected_total > 0 && memory.total.abs_diff(expected_total) < 256 << 20 {
            return Some(current);
        }
        if best.is_none_or(|(_, total)| memory.total > total) {
            best = Some(current);
        }
    }
    best
}

fn read_nvml_temperature() -> Option<f32> {
    let device = NVML.as_ref()?.device_by_index(0).ok()?;
    let celsius = device.temperature(TemperatureSensor::Gpu).ok()?;
    Some(celsius as f32)
}

pub struct Sensors {
    gpu_3d: Option<Counter>,
    gpu_encoder: Option<Counter>,
    /// The first may stay at 0 in session 0 on some Windows builds
    adapter_memory: Option<Counter>,
    process_memory: Option<Counter>,
    thermal_zones: Option<Counter>,
    adapter: Adapter,
    adapter_id: i32,
    kernel: KernelStats,
    vram_source: Option<&'static str>,
    adapter_searched: Option<Instant>,
}

impl Sensors {
    pub fn new() -> Self {
        let open = |path, name| {
            let counter = Counter::open(path);
            if counter.is_none() {
                info!("host_stats(win): {name} counter unavailable");
            }
            counter
        };
        let gpu_3d = open(
            w!("\\GPU Engine(*engtype_3D)\\Utilization Percentage"),
            "\\GPU Engine(*engtype_3D)",
        );
        let gpu_encoder = open(
            w!("\\GPU Engine(*engtype_VideoEncode)\\Utilization Percentage"),
            "\\GPU Engine(*engtype_VideoEncode)",
        );
        let thermal_zones = open(
            w!("\\Thermal Zone Information(*)\\Temperature"),
            "\\Thermal Zone Information(*)\\Temperature",
        );
        let adapter = Adapter::find();
        let (adapter_memory, process_memory) = if adapter.is_some() {
            (
                open(
                    w!("\\GPU Adapter Memory(*)\\Dedicated Usage"),
                    "\\GPU Adapter Memory(*)",
                ),
                open(
                    w!("\\GPU Process Memory(*)\\Dedicated Usage"),
                    "\\GPU Process Memory(*)",
                ),
            )
        } else {
            (None, None)
        };
        let adapter = adapter.unwrap_or_default();
        Sensors {
            gpu_3d,
            gpu_encoder,
            adapter_memory,
            process_memory,
            thermal_zones,
            kernel: KernelStats {
                luid: adapter.luid,
                ..Default::default()
            },
            adapter,
            adapter_id: 1,
            vram_source: None,
            adapter_searched: None,
        }
    }

    /// Used and total bytes and where they come from
    fn read_vram(&mut self) -> Option<(u64, u64, &'static str)> {
        let known_total = self.adapter.vram_total;
        for (counter, source) in [
            (&self.adapter_memory, "pdh-adapter"),
            (&self.process_memory, "pdh-process"),
        ] {
            if let Some(used) = self.adapter.collect_vram(counter.as_ref()) {
                return Some((used, known_total, source));
            }
        }
        let limit = |used: u64, total: u64| match known_total {
            0 => (used, total),
            known => (used.min(known), known),
        };
        let mut sample = None;
        if let Some((used, total)) = self.kernel.read_vram() {
            let (used, total) = limit(used, total);
            sample = Some((used, total, "d3dkmt"));
        } else if !self.kernel.has_read_vram
            && let Some((used, total)) = read_nvml_vram(known_total).filter(|(used, _)| *used > 0)
        {
            let (used, total) = limit(used, total);
            sample = Some((used, total, "nvml"));
        }
        sample
    }

    pub fn sample(&mut self, stats: &mut Stats) {
        let mut gpu = ClientGpu {
            id: self.adapter_id,
            name: self.adapter.name.clone(),
            ..Default::default()
        };
        (stats.gpu_percent, gpu.usage_percent) =
            collect_load(self.gpu_3d.as_ref(), &self.adapter.instance);
        (stats.gpu_encoder_percent, gpu.encoder_percent) =
            collect_load(self.gpu_encoder.as_ref(), &self.adapter.instance);
        // In kelvins. Windows has no CPU core sensor API, so this is the hottest thermal zone.
        stats.cpu_temp_c = self
            .thermal_zones
            .as_ref()
            .and_then(Counter::collect)
            .and_then(|zones| zones.into_iter().map(|(_, kelvin)| kelvin).reduce(f64::max))
            .map(|kelvin| (kelvin - 273.15) as f32)
            .filter(|celsius| *celsius > 0.0 && *celsius <= 150.0);

        stats.vram_total_bytes = self.adapter.vram_total;
        if let Some((used, total, source)) = self.read_vram() {
            stats.vram_used_bytes = used;
            stats.vram_total_bytes = total;
            if self.vram_source != Some(source) {
                self.vram_source = Some(source);
                info!(
                    "host_stats(win): vram source = {source} (used={} MiB, total={} MiB, instance='{}')",
                    used >> 20,
                    total >> 20,
                    self.adapter.instance
                );
            }
            // NVML's device may be another adapter
            if source != "nvml" {
                gpu.vram_used_bytes = Some(used);
                gpu.vram_total_bytes = Some(total);
            }
        }
        stats.gpu_temp_c = self.kernel.read_temperature();
        gpu.temperature_c = stats.gpu_temp_c;
        if !self.adapter.instance.is_empty() {
            stats.client_gpu = Some(gpu);
        }
        if stats.gpu_temp_c.is_none() && !self.kernel.has_read_temperature {
            stats.gpu_temp_c = read_nvml_temperature();
        }
        self.refresh_adapter();
    }

    /// A driver restart gives the adapter another LUID
    fn refresh_adapter(&mut self) {
        let is_due = self
            .adapter_searched
            .is_none_or(|searched| searched.elapsed() > Duration::from_secs(30));
        if !self.kernel.has_failed || !is_due {
            return;
        }
        self.adapter_searched = Some(Instant::now());
        if let Some(adapter) = Adapter::find() {
            if adapter.luid != self.adapter.luid {
                self.adapter_id += 1;
            }
            self.kernel.set_adapter(adapter.luid);
            self.adapter = adapter;
        }
    }

    pub fn fill_info(&self, info: &mut Info) {
        info.cpu_model = read_registry_text(
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
        )
        .map(|name| String::from_utf16_lossy(&name).trim_end_matches(' ').into())
        .unwrap_or_default();
        info.gpu_model = self.adapter.name.clone();
        info.vram_total_bytes = self.adapter.vram_total;
        let mut system = SYSTEM_INFO::default();
        unsafe { GetSystemInfo(&mut system) };
        info.cpu_logical_cores = system.dwNumberOfProcessors as i32;
    }

    pub fn reset_rates(&mut self) {
        for counter in [&self.gpu_3d, &self.gpu_encoder].into_iter().flatten() {
            counter.reset_rate();
        }
    }
}
