use std::ffi::OsStr;
use std::fs;
use std::mem::zeroed;
use std::path::Path;

use log::info;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::{Device, Nvml};

use super::{ClientGpu, Info, Interface, Stats};

pub type InterfaceId = String;

pub fn read_cpu_times() -> Option<(u64, u64)> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next() != Some("cpu") {
        return None;
    }
    // user, nice, system, idle, iowait, irq, softirq and steal
    let times: Vec<u64> = fields.take(8).map_while(|time| time.parse().ok()).collect();
    if times.len() < 8 {
        return None;
    }
    let total: u64 = times.iter().sum();
    Some((total - times[3] - times[4], total))
}

/// Used and total bytes
pub fn read_memory() -> Option<(u64, u64)> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let read = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
        let kib: u64 = line.split_ascii_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    };
    let total = read("MemTotal:").filter(|total| *total > 0)?;
    let available = read("MemAvailable:").unwrap_or(0);
    Some((total.saturating_sub(available), total))
}

pub fn find_interface() -> Option<InterfaceId> {
    let routes = fs::read_to_string("/proc/net/route").ok()?;
    routes.lines().skip(1).find_map(|route| {
        let mut fields = route.split_ascii_whitespace();
        let interface = fields.next()?;
        (fields.next()? == "00000000").then(|| interface.to_owned())
    })
}

pub fn read_interface(name: &InterfaceId) -> Option<Interface> {
    let counters = fs::read_to_string("/proc/net/dev").ok()?;
    let fields: Vec<u64> = counters.lines().skip(2).find_map(|line| {
        let (interface, fields) = line.split_once(':')?;
        (interface.trim() == name).then(|| {
            fields
                .split_ascii_whitespace()
                .map_while(|field| field.parse().ok())
                .collect()
        })
    })?;
    // -1 while the link is down, and unreadable on virtual interfaces
    let link_speed_mbps = fs::read_to_string(format!("/sys/class/net/{name}/speed"))
        .ok()
        .and_then(|speed| speed.trim().parse().ok())
        .unwrap_or(0);
    Some(Interface {
        name: name.clone(),
        link_speed_mbps,
        received_bytes: *fields.first()?,
        sent_bytes: *fields.get(8)?,
    })
}

fn read_cpu_model() -> Option<String> {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").ok()?;
    cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        matches!(key.trim_end(), "model name" | "Hardware" | "Processor")
            .then(|| value.trim_start().to_owned())
    })
}

/// The hottest CPU zone
fn read_cpu_temperature() -> Option<f32> {
    fs::read_dir("/sys/class/thermal")
        .ok()?
        .flatten()
        .filter(|zone| {
            zone.file_name()
                .to_string_lossy()
                .starts_with("thermal_zone")
        })
        .filter(|zone| {
            let kind = fs::read_to_string(zone.path().join("type")).unwrap_or_default();
            ["cpu", "x86_pkg_temp", "coretemp", "k10temp"]
                .iter()
                .any(|name| kind.contains(name))
        })
        .filter_map(|zone| {
            let milli: i64 = fs::read_to_string(zone.path().join("temp"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            Some(milli as f32 / 1000.0)
        })
        .filter(|celsius| *celsius > -1.0)
        .max_by(f32::total_cmp)
}

fn open_nvml() -> Option<Nvml> {
    let path = [
        "/usr/lib/libnvidia-ml.so.1",
        "/usr/lib64/libnvidia-ml.so.1",
        "/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
        "/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
        "/usr/lib/aarch64-linux-gnu/libnvidia-ml.so.1",
        "/lib/aarch64-linux-gnu/libnvidia-ml.so.1",
        "/usr/lib/wsl/lib/libnvidia-ml.so.1",
    ];
    path.into_iter()
        .filter(|path| Path::new(path).exists())
        .find_map(|path| Nvml::builder().lib_path(OsStr::new(path)).init().ok())
        .filter(|nvml| nvml.device_by_index(0).is_ok())
}

/// Used and total bytes. `Device::memory_info` leaves out the reserved memory and needs driver 510.
fn read_vram(nvml: &Nvml, device: &Device) -> Option<(u64, u64)> {
    let get_memory_info = *nvml.lib().nvmlDeviceGetMemoryInfo.as_ref().ok()?;
    let mut memory = unsafe { zeroed() };
    (unsafe { get_memory_info(device.handle(), &mut memory) } == 0)
        .then_some((memory.used, memory.total))
}

pub struct Sensors {
    nvml: Option<Nvml>,
}

impl Sensors {
    pub fn new() -> Self {
        let nvml = open_nvml();
        if nvml.is_none() {
            info!("host_stats(linux): NVML not available; GPU stats will be N/A.");
        }
        Sensors { nvml }
    }

    pub fn sample(&mut self, stats: &mut Stats) {
        stats.cpu_temp_c = read_cpu_temperature();
        let Some((nvml, device)) = self
            .nvml
            .as_ref()
            .and_then(|nvml| Some((nvml, nvml.device_by_index(0).ok()?)))
        else {
            return;
        };
        stats.gpu_percent = device
            .utilization_rates()
            .ok()
            .map(|rates| rates.gpu as f32);
        stats.gpu_encoder_percent = device
            .encoder_utilization()
            .ok()
            .map(|encoder| encoder.utilization as f32);
        stats.gpu_temp_c = device
            .temperature(TemperatureSensor::Gpu)
            .ok()
            .map(|celsius| celsius as f32);
        let vram = read_vram(nvml, &device);
        (stats.vram_used_bytes, stats.vram_total_bytes) = vram.unwrap_or_default();
        stats.client_gpu = Some(ClientGpu {
            id: 1,
            name: device.name().unwrap_or_default(),
            usage_percent: stats.gpu_percent,
            encoder_percent: stats.gpu_encoder_percent,
            temperature_c: stats.gpu_temp_c,
            vram_used_bytes: vram.map(|(used, _)| used),
            vram_total_bytes: vram.map(|(_, total)| total),
        });
    }

    pub fn fill_info(&self, info: &mut Info) {
        info.cpu_model = read_cpu_model().unwrap_or_default();
        info.cpu_logical_cores = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(0) as i32;
        if let Some(nvml) = &self.nvml
            && let Ok(device) = nvml.device_by_index(0)
            && let Ok(name) = device.name()
        {
            info.gpu_model = name;
            info.vram_total_bytes = read_vram(nvml, &device).map_or(0, |(_, total)| total);
        }
    }

    pub fn reset_rates(&mut self) {}
}
