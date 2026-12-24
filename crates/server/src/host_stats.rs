//! Host performance counters for the web UI, the session history and paired clients

#[cfg_attr(windows, path = "host_stats/windows.rs")]
#[cfg_attr(target_os = "macos", path = "host_stats/macos.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "host_stats/linux.rs")]
mod sensors;

use std::sync::mpsc::sync_channel;
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::warn;
use serde_json::{Map, Value, json};

use crate::http::RawRequest;
use crate::settings;
use crate::webui::{Reply, authenticate, reply_json};
use sensors::{InterfaceId, Sensors};

/// The adapter a paired client is told about. The fields of `Stats` may add up several.
#[derive(Clone, Default)]
struct ClientGpu {
    id: i32,
    name: String,
    usage_percent: Option<f32>,
    encoder_percent: Option<f32>,
    temperature_c: Option<f32>,
    vram_used_bytes: Option<u64>,
    vram_total_bytes: Option<u64>,
}

#[derive(Clone, Default)]
pub struct Stats {
    pub cpu_percent: Option<f32>,
    pub cpu_temp_c: Option<f32>,
    pub ram_used_bytes: u64,
    pub ram_total_bytes: u64,
    pub gpu_percent: Option<f32>,
    pub gpu_encoder_percent: Option<f32>,
    pub gpu_temp_c: Option<f32>,
    pub vram_used_bytes: u64,
    pub vram_total_bytes: u64,
    pub net_rx_bps: Option<f64>,
    pub net_tx_bps: Option<f64>,
    client_gpu: Option<ClientGpu>,
}

#[derive(Clone, Default)]
pub struct Info {
    pub cpu_model: String,
    pub gpu_model: String,
    cpu_logical_cores: i32,
    ram_total_bytes: u64,
    vram_total_bytes: u64,
    net_interface: String,
    net_link_speed_mbps: u64,
}

struct Interface {
    name: String,
    link_speed_mbps: u64,
    received_bytes: u64,
    sent_bytes: u64,
}

struct NetworkSample {
    interface: InterfaceId,
    at: Instant,
    received_bytes: u64,
    sent_bytes: u64,
}

struct Provider {
    sensors: Sensors,
    /// Busy and total time
    cpu: Option<(u64, u64)>,
    interface: Option<(InterfaceId, Instant)>,
    network: Option<NetworkSample>,
}

impl Provider {
    fn new() -> Self {
        Provider {
            sensors: Sensors::new(),
            cpu: None,
            interface: None,
            network: None,
        }
    }

    /// The interface of the default route, looked up again every 30 seconds or, without one, on
    /// every sample
    fn pick_interface(&mut self) -> Option<InterfaceId> {
        let is_current = self
            .interface
            .as_ref()
            .is_some_and(|(_, picked)| picked.elapsed() <= Duration::from_secs(30));
        if !is_current {
            self.interface = sensors::find_interface().map(|interface| (interface, Instant::now()));
        }
        self.interface
            .as_ref()
            .map(|(interface, _)| interface.clone())
    }

    fn sample_network(&mut self) -> Option<(f64, f64)> {
        let Some(id) = self.pick_interface() else {
            self.network = None;
            return None;
        };
        let interface = sensors::read_interface(&id)?;
        let now = Instant::now();
        let last = self.network.replace(NetworkSample {
            interface: id.clone(),
            at: now,
            received_bytes: interface.received_bytes,
            sent_bytes: interface.sent_bytes,
        });
        let Some(last) = last.filter(|last| last.interface == id) else {
            return Some((0.0, 0.0));
        };
        let elapsed = now.duration_since(last.at).as_secs_f64();
        let received = interface.received_bytes.checked_sub(last.received_bytes);
        let sent = interface.sent_bytes.checked_sub(last.sent_bytes);
        let (Some(received), Some(sent), true) = (received, sent, elapsed > 0.05) else {
            return Some((0.0, 0.0));
        };
        let limit = match interface.link_speed_mbps {
            0 => f64::INFINITY,
            mbps => mbps as f64 * 1_000_000.0 * 1.10,
        };
        let to_bps = |bytes: u64| (bytes as f64 * 8.0 / elapsed).min(limit);
        Some((to_bps(received), to_bps(sent)))
    }

    fn sample(&mut self) -> Stats {
        let mut stats = Stats::default();
        if let Some((busy, total)) = sensors::read_cpu_times()
            && let Some((last_busy, last_total)) = self.cpu.replace((busy, total))
            && total > last_total
        {
            let busy = busy.saturating_sub(last_busy) as f64;
            stats.cpu_percent =
                Some((busy * 100.0 / (total - last_total) as f64).min(100.0) as f32);
        }
        if let Some((used, total)) = sensors::read_memory() {
            stats.ram_used_bytes = used;
            stats.ram_total_bytes = total;
        }
        self.sensors.sample(&mut stats);
        (stats.net_rx_bps, stats.net_tx_bps) = self.sample_network().unzip();
        stats
    }

    fn get_info(&mut self) -> Info {
        let interface = self
            .pick_interface()
            .and_then(|interface| sensors::read_interface(&interface));
        let mut info = Info {
            ram_total_bytes: sensors::read_memory().map_or(0, |(_, total)| total),
            ..Info::default()
        };
        if let Some(interface) = interface {
            info.net_interface = interface.name;
            info.net_link_speed_mbps = interface.link_speed_mbps;
        }
        self.sensors.fill_info(&mut info);
        info
    }

    /// Before sampling again after a pause
    fn reset_rates(&mut self) {
        self.cpu = None;
        self.network = None;
        self.sensors.reset_rates();
    }
}

#[derive(Default)]
struct Sampler {
    thread: Option<JoinHandle<()>>,
    stopping: bool,
    enabled: bool,
    interval: Duration,
    streams: usize,
    web_demand_until: Option<Instant>,
    next_sample: Option<Instant>,
    /// A consumer waits for a sample taken after its request
    fresh_pending: bool,
    generation: u64,
    latest: Stats,
    info: Info,
}

impl Sampler {
    fn is_wanted(&self) -> bool {
        self.streams > 0
            || self
                .web_demand_until
                .is_some_and(|until| Instant::now() < until)
    }
}

static SAMPLER: LazyLock<Mutex<Sampler>> = LazyLock::new(Mutex::default);
static SAMPLER_CHANGED: Condvar = Condvar::new();

fn lock_sampler() -> MutexGuard<'static, Sampler> {
    SAMPLER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn run_sampler(mut provider: Provider) {
    let mut are_rates_current = false;
    let mut sampler = lock_sampler();
    while !sampler.stopping {
        if !sampler.enabled || !sampler.is_wanted() {
            if !sampler.enabled {
                sampler.latest = Stats::default();
            }
            are_rates_current = false;
            sampler.fresh_pending = false;
            SAMPLER_CHANGED.notify_all();
            sampler = SAMPLER_CHANGED
                .wait(sampler)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let now = Instant::now();
        if are_rates_current
            && !sampler.fresh_pending
            && let Some(next) = sampler.next_sample.filter(|next| now < *next)
        {
            let wake = match sampler.web_demand_until {
                Some(until) if sampler.streams == 0 => next.min(until),
                _ => next,
            };
            sampler = SAMPLER_CHANGED
                .wait_timeout(sampler, wake.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        drop(sampler);
        if !are_rates_current {
            provider.reset_rates();
        }
        let stats = provider.sample();
        sampler = lock_sampler();
        are_rates_current = true;
        sampler.latest = stats;
        sampler.fresh_pending = false;
        sampler.generation += 1;
        sampler.next_sample = Some(Instant::now() + sampler.interval);
        SAMPLER_CHANGED.notify_all();
    }
}

pub fn reload_settings() {
    let settings = settings::get().sunshine;
    let mut sampler = lock_sampler();
    sampler.enabled = settings.realtime_stats_enabled;
    sampler.interval =
        Duration::from_millis(settings.realtime_stats_poll_interval_ms.clamp(250, 60000) as u64);
    sampler.next_sample = None;
    SAMPLER_CHANGED.notify_all();
}

#[unsafe(no_mangle)]
extern "C" fn rust_host_stats_start() {
    lock_sampler().stopping = false;
    reload_settings();
    let (ready, started) = sync_channel(1);
    let spawned = thread::Builder::new()
        .name("host-stats".into())
        .spawn(move || {
            let mut provider = Provider::new();
            lock_sampler().info = provider.get_info();
            let _ = ready.send(());
            run_sampler(provider);
        });
    match spawned {
        Ok(thread) => {
            let _ = started.recv();
            lock_sampler().thread = Some(thread);
        }
        Err(e) => warn!("host_stats: couldn't start the sampler: {e}"),
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_host_stats_stop() {
    let thread = {
        let mut sampler = lock_sampler();
        sampler.stopping = true;
        SAMPLER_CHANGED.notify_all();
        sampler.thread.take()
    };
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_host_stats_session_started() {
    let mut sampler = lock_sampler();
    sampler.fresh_pending |= !sampler.is_wanted();
    sampler.streams += 1;
    SAMPLER_CHANGED.notify_all();
}

#[unsafe(no_mangle)]
extern "C" fn rust_host_stats_session_ended() {
    let mut sampler = lock_sampler();
    sampler.streams = sampler.streams.saturating_sub(1);
    SAMPLER_CHANGED.notify_all();
}

pub fn get_latest() -> Stats {
    lock_sampler().latest.clone()
}

pub fn get_info() -> Info {
    lock_sampler().info.clone()
}

/// Keeps the sampler running for the web UI and waits for the first sample after a pause
fn sample_for_web() -> Stats {
    let mut sampler = lock_sampler();
    if !sampler.enabled || sampler.thread.is_none() {
        return Stats::default();
    }
    sampler.fresh_pending |= !sampler.is_wanted();
    let grace = (sampler.interval + Duration::from_secs(2)).max(Duration::from_secs(12));
    sampler.web_demand_until = Some(Instant::now() + grace);
    let wanted = sampler.generation + u64::from(sampler.fresh_pending);
    SAMPLER_CHANGED.notify_all();
    let (sampler, _) = SAMPLER_CHANGED
        .wait_timeout_while(sampler, Duration::from_secs(2), |sampler| {
            !sampler.stopping && sampler.fresh_pending && sampler.generation < wanted
        })
        .unwrap_or_else(PoisonError::into_inner);
    sampler.latest.clone()
}

pub fn get_web_stats(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let stats = sample_for_web();
    let vram_used = match stats.vram_total_bytes {
        0 => stats.vram_used_bytes,
        total => stats.vram_used_bytes.min(total),
    };
    reply_json(json!({
        "cpu_percent": stats.cpu_percent.unwrap_or(-1.0),
        "cpu_temp_c": stats.cpu_temp_c.unwrap_or(-1.0),
        "ram_used_bytes": stats.ram_used_bytes,
        "ram_total_bytes": stats.ram_total_bytes,
        "ram_percent": get_percent(stats.ram_used_bytes, stats.ram_total_bytes).unwrap_or(0.0),
        "gpu_percent": stats.gpu_percent.unwrap_or(-1.0),
        "gpu_encoder_percent": stats.gpu_encoder_percent.unwrap_or(-1.0),
        "gpu_temp_c": stats.gpu_temp_c.unwrap_or(-1.0),
        "vram_used_bytes": vram_used,
        "vram_total_bytes": stats.vram_total_bytes,
        "vram_percent": get_percent(vram_used, stats.vram_total_bytes).unwrap_or(0.0),
        "net_rx_bps": stats.net_rx_bps.unwrap_or(-1.0),
        "net_tx_bps": stats.net_tx_bps.unwrap_or(-1.0),
    }))
}

pub fn get_web_info(info: &RawRequest, _: &str) -> Option<Reply> {
    if let Err(reply) = authenticate(info) {
        return Some(reply);
    }
    let host = get_info();
    reply_json(json!({
        "cpu_model": host.cpu_model,
        "gpu_model": host.gpu_model,
        "cpu_logical_cores": host.cpu_logical_cores,
        "ram_total_bytes": host.ram_total_bytes,
        "vram_total_bytes": host.vram_total_bytes,
        "net_interface": host.net_interface,
        "net_link_speed_mbps": host.net_link_speed_mbps,
    }))
}

/// None without a total
pub fn get_percent(used: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| used as f64 * 100.0 / total as f64)
}

/// Samples for paired clients come from their own provider, only on request
#[derive(Default)]
struct ClientSampler {
    thread: Option<JoinHandle<()>>,
    stopping: bool,
    pending: bool,
    generation: u64,
    latest: Option<(Instant, Value)>,
}

static CLIENT_SAMPLER: LazyLock<Mutex<ClientSampler>> = LazyLock::new(Mutex::default);
static CLIENT_SAMPLER_CHANGED: Condvar = Condvar::new();

fn lock_client_sampler() -> MutexGuard<'static, ClientSampler> {
    CLIENT_SAMPLER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn run_client_sampler() {
    let mut provider = Provider::new();
    provider.reset_rates();
    loop {
        let sampler = CLIENT_SAMPLER_CHANGED
            .wait_while(lock_client_sampler(), |sampler| {
                !sampler.stopping && !sampler.pending
            })
            .unwrap_or_else(PoisonError::into_inner);
        if sampler.stopping {
            return;
        }
        drop(sampler);
        let sample = to_client_json(&provider.sample());
        let mut sampler = lock_client_sampler();
        sampler.latest = Some((Instant::now(), sample));
        sampler.pending = false;
        sampler.generation += 1;
        CLIENT_SAMPLER_CHANGED.notify_all();
    }
}

/// Hardware metrics v1, at most `interval` old
pub fn sample_for_client(interval: Duration) -> Option<Value> {
    let mut sampler = lock_client_sampler();
    if let Some((_, sample)) = sampler
        .latest
        .as_ref()
        .filter(|(at, _)| at.elapsed() < interval)
    {
        return Some(sample.clone());
    }
    if sampler.thread.is_none() {
        sampler.stopping = false;
        sampler.thread = thread::Builder::new()
            .name("client-stats".into())
            .spawn(run_client_sampler)
            .inspect_err(|e| warn!("host_stats: couldn't start the client sampler: {e}"))
            .ok();
        sampler.thread.as_ref()?;
    }
    let wanted = sampler.generation + 1;
    sampler.pending = true;
    CLIENT_SAMPLER_CHANGED.notify_all();
    let (sampler, _) = CLIENT_SAMPLER_CHANGED
        .wait_timeout_while(sampler, Duration::from_secs(2), |sampler| {
            !sampler.stopping && sampler.generation < wanted
        })
        .unwrap_or_else(PoisonError::into_inner);
    if sampler.stopping || sampler.generation < wanted {
        return None;
    }
    sampler.latest.as_ref().map(|(_, sample)| sample.clone())
}

#[unsafe(no_mangle)]
extern "C" fn rust_hardware_metrics_stop() {
    let thread = {
        let mut sampler = lock_client_sampler();
        sampler.stopping = true;
        CLIENT_SAMPLER_CHANGED.notify_all();
        sampler.thread.take()
    };
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

fn to_client_json(stats: &Stats) -> Value {
    let add = |object: &mut Map<String, Value>, key: &str, value: Option<f32>, max: f32| {
        if let Some(value) = value.filter(|value| (0.0..=max).contains(value)) {
            object.insert(key.into(), value.into());
        }
    };
    let mut cpu = Map::new();
    add(&mut cpu, "cpu_usage_percent", stats.cpu_percent, 100.0);
    let gpus: Vec<Value> = stats
        .client_gpu
        .iter()
        .filter_map(|gpu| {
            let mut metrics = Map::new();
            add(&mut metrics, "gpu_usage_percent", gpu.usage_percent, 100.0);
            add(
                &mut metrics,
                "gpu_encoder_percent",
                gpu.encoder_percent,
                100.0,
            );
            add(&mut metrics, "gpu_temperature_c", gpu.temperature_c, 200.0);
            let total = gpu.vram_total_bytes.filter(|total| *total > 0);
            if let Some(used) = gpu
                .vram_used_bytes
                .filter(|used| total.is_none_or(|total| *used <= total))
            {
                metrics.insert("gpu_vram_used_mb".into(), (used as f64 / 1048576.0).into());
                if let Some(percent) = total.and_then(|total| get_percent(used, total)) {
                    metrics.insert("gpu_vram_usage_percent".into(), percent.into());
                }
            }
            (!metrics.is_empty())
                .then(|| json!({ "id": gpu.id, "name": gpu.name, "metrics": metrics }))
        })
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as u64);
    json!({ "version": 1, "sampled_at_unix_ms": now, "cpu": cpu, "gpus": gpus })
}
