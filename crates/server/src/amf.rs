//! The native AMD encoder: AMF fed with D3D11 textures the color converter renders into

use std::collections::{BTreeSet, VecDeque};
use std::ffi::{c_int, c_void};
use std::mem::{self, ManuallyDrop};
use std::panic::{self, AssertUnwindSafe};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use parking_lot::{Condvar, Mutex, MutexGuard};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::core::{GUID, HRESULT, Interface as _, PCWSTR, w};

mod config;
mod sdk;

use crate::video::backend::EncodeParams;
use config::{Applied, Format, MAX_INPUT_QUEUE_SIZE, Plan, Settings, Stream};
use sdk::{Component, Context, Data, Runtime, Surface, SurfaceObserverVtable};
pub use sdk::{describe_version, get_runtime_version};

/// The runtime can hold a surface or two beyond its input queue
const MAX_SURFACES: usize = MAX_INPUT_QUEUE_SIZE + 2;
const SURFACE_GENERATION: PCWSTR = w!("VibepolloSlotGeneration");
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(2);

static ACTIVE_ENCODERS: AtomicI32 = AtomicI32::new(0);

#[repr(i32)]
#[derive(Clone, Copy)]
pub enum Failure {
    None = 0,
    EncoderCreate = 1,
    EncoderInit = 2,
    UnsupportedFormat = 3,
    DeviceOrCapture = 4,
    Conversion = 5,
}

impl Failure {
    pub fn get_name(self) -> &'static str {
        match self {
            Failure::None => "none",
            Failure::EncoderCreate => "encoder creation",
            Failure::EncoderInit => "encoder initialization",
            Failure::UnsupportedFormat => "unsupported format or settings",
            Failure::DeviceOrCapture => "device or capture setup",
            Failure::Conversion => "conversion setup",
        }
    }
}

fn get_removed_reason(device: &ID3D11Device) -> Option<HRESULT> {
    unsafe { device.GetDeviceRemovedReason() }
        .err()
        .map(|e| e.code())
}

fn get_frame_period_ms(framerate: c_int) -> u64 {
    if framerate > 0 {
        1000_u64.div_ceil(framerate as u64)
    } else {
        17
    }
}

pub struct Frame {
    pub data: Vec<u8>,
    pub index: u64,
    pub idr: bool,
    pub after_rfi: bool,
}

#[derive(Default)]
pub struct Output {
    pub frames: Vec<Frame>,
    pub accepted_at: Option<Instant>,
    pub fatal: bool,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum SlotState {
    #[default]
    Free,
    Reserved,
    InFlight,
}

#[derive(Clone, Copy, Default)]
struct Slot {
    state: SlotState,
    /// The runtime can release a surface while it's still in SubmitInput
    released: bool,
    /// Tells a late release of the slot's earlier surface from one of the current surface
    generation: i64,
}

#[derive(Default)]
struct State {
    slots: Vec<Slot>,
    live_surfaces: usize,
    in_flight: usize,

    rfi_frames: BTreeSet<u64>,
    completed: VecDeque<Frame>,
    accepted_count: u64,
    completed_count: u64,
    last_completed: u64,
    pipeline_depth: Option<u64>,
    last_progress: Option<Instant>,

    poll_requested: bool,
    poll_waiters: usize,
    drain_requested: bool,
    drain_complete: bool,
    stop: bool,
    fatal: bool,
}

impl State {
    fn has_submit_capacity(&self, lookahead: u64) -> bool {
        let outstanding = self.accepted_count.saturating_sub(self.completed_count);
        outstanding == 0
            || match self.pipeline_depth {
                // Some runtimes hold several surfaces back before their first output
                None => self.accepted_count < get_initial_surface_count(lookahead) as u64,
                Some(depth) => outstanding <= depth.max(lookahead),
            }
    }

    fn take_completed(&mut self, frames: &mut Vec<Frame>) {
        frames.extend(self.completed.drain(..));
    }

    fn has_stalled(&self) -> bool {
        self.last_progress
            .is_some_and(|progress| progress.elapsed() >= PROGRESS_TIMEOUT)
    }
}

fn get_initial_surface_count(lookahead: u64) -> usize {
    4 + lookahead as usize * 2
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn wait_for_output(
        &self,
        state: &mut MutexGuard<State>,
        deadline: Instant,
        is_done: impl Fn(&State) -> bool,
    ) {
        state.poll_waiters += 1;
        state.poll_requested = true;
        self.changed.notify_all();
        self.changed.wait_while_until(
            state,
            |state| !(state.fatal || !state.completed.is_empty() || is_done(state)),
            deadline,
        );
        state.poll_waiters -= 1;
        self.changed.notify_all();
    }
}

#[repr(C)]
struct Observer {
    vtable: &'static SurfaceObserverVtable,
    slot: usize,
    shared: Arc<Shared>,
}

unsafe extern "system" fn on_surface_data_release(this: *mut c_void, surface: *mut c_void) {
    let observer = unsafe { &*this.cast::<Observer>() };
    let slot = observer.slot;
    // Once live_surfaces drops the encoder may free the observer
    let shared = observer.shared.clone();
    let generation = unsafe { Surface::borrow(surface) }
        .map_or(0, |surface| surface.get(SURFACE_GENERATION, 0_i64).1);

    let mut state = shared.state.lock();
    state.live_surfaces = state.live_surfaces.saturating_sub(1);
    let slot = &mut state.slots[slot];
    if generation != slot.generation {
        return;
    }
    slot.released = true;
    if slot.state == SlotState::InFlight {
        slot.state = SlotState::Free;
        state.in_flight = state.in_flight.saturating_sub(1);
        shared.changed.notify_all();
    }
}

struct Observers {
    observers: ManuallyDrop<Box<[Observer]>>,
    shared: Arc<Shared>,
}

impl Observers {
    fn new(shared: &Arc<Shared>) -> Self {
        static VTABLE: SurfaceObserverVtable = SurfaceObserverVtable {
            on_surface_data_release,
        };
        let observers = (0..MAX_SURFACES).map(|slot| Observer {
            vtable: &VTABLE,
            slot,
            shared: shared.clone(),
        });
        Self {
            observers: ManuallyDrop::new(observers.collect()),
            shared: shared.clone(),
        }
    }
}

impl Drop for Observers {
    fn drop(&mut self) {
        let live = self.shared.state.lock().live_surfaces;
        if live == 0 {
            unsafe { ManuallyDrop::drop(&mut self.observers) };
        } else {
            warn!("AMF: the runtime still holds {live} input surfaces of a closed encoder");
        }
    }
}

enum QueryKind {
    Produced,
    NoOutput { needs_input: bool },
    Eof,
    Failed,
}

struct Query {
    kind: QueryKind,
    disarmed: bool,
    has_waiter: bool,
    fatal: bool,
}

struct Reader {
    component: Component,
    device: ID3D11Device,
    shared: Arc<Shared>,
    output_type: PCWSTR,
    lookahead: u64,
    max_failures: u32,
    has_query_timeout: bool,
    query: Mutex<Failures>,
    /// Holds output back until its input is accounted for, SubmitInput may complete it at once
    publication: Mutex<()>,
}

// output_type is a static string
unsafe impl Send for Reader {}
unsafe impl Sync for Reader {}

#[derive(Default)]
struct Failures {
    query: u32,
    output: u32,
}

impl Reader {
    fn read_frame(&self, data: &Data) -> Frame {
        const KEYFRAME: i64 = 0;
        let mut frame = Frame {
            data: Vec::new(),
            index: data.get_pts().max(0) as u64,
            idr: data.get(self.output_type, -1_i64).1 == KEYFRAME,
            after_rfi: false,
        };
        match data.to_buffer() {
            None => error!("AMF: output is not a buffer"),
            Some(buffer) => {
                frame.data = buffer.as_bytes().to_vec();
                if frame.data.is_empty() {
                    error!(
                        "AMF: encoder returned an empty output buffer for frame {}",
                        frame.index
                    );
                }
            }
        }
        frame
    }

    fn query_locked(&self, failures: &mut Failures) -> Query {
        let queried_through = self.shared.state.lock().accepted_count;
        let (result, data) = self.component.query_output();
        let mut query = Query {
            kind: QueryKind::Produced,
            disarmed: false,
            has_waiter: false,
            fatal: false,
        };

        if let Some(data) = data {
            let frame = self.read_frame(&data);
            let _publication = self.publication.lock();
            let mut state = self.shared.state.lock();
            self.publish(&mut state, frame, failures);
            query.fatal = state.fatal;
            self.shared.changed.notify_all();
            return query;
        }

        match result {
            sdk::EOF => {
                query.kind = QueryKind::Eof;
                let mut state = self.shared.state.lock();
                if state.drain_requested {
                    state.drain_complete = !state.fatal;
                } else {
                    error!("AMF: output query reached EOF without a drain request");
                    state.fatal = true;
                }
                query.fatal = state.fatal;
                self.shared.changed.notify_all();
            }
            sdk::OK | sdk::REPEAT | sdk::NEED_MORE_INPUT => {
                query.kind = QueryKind::NoOutput {
                    needs_input: result == sdk::NEED_MORE_INPUT,
                };
                failures.query = 0;
                let mut state = self.shared.state.lock();
                query.has_waiter = state.poll_waiters != 0;
                if !query.has_waiter
                    && !state.drain_requested
                    && queried_through == state.accepted_count
                {
                    state.poll_requested = false;
                    query.disarmed = true;
                }
            }
            _ => {
                query.kind = QueryKind::Failed;
                failures.query += 1;
                let mut state = self.shared.state.lock();
                if let Some(reason) = get_removed_reason(&self.device) {
                    error!(
                        "AMF: output query detected D3D11 device loss, reason: 0x{:08X}",
                        reason.0
                    );
                    state.fatal = true;
                } else if failures.query >= self.max_failures && !state.fatal {
                    error!("AMF: repeated QueryOutput failures (error={result}); signaling reinit");
                    state.fatal = true;
                }
                query.fatal = state.fatal;
                if state.fatal {
                    self.shared.changed.notify_all();
                }
            }
        }
        query
    }

    fn publish(&self, state: &mut State, mut frame: Frame, failures: &mut Failures) {
        if frame.data.is_empty() {
            failures.output += 1;
            if failures.output >= self.max_failures {
                error!("AMF: encoder repeatedly returned invalid output; signaling reinit");
                state.fatal = true;
            }
            return;
        }
        if state.completed.len() >= MAX_SURFACES {
            error!("AMF: completed-output queue exceeded its bounded capacity; signaling reinit");
            state.fatal = true;
            return;
        }
        *failures = Failures::default();
        frame.after_rfi = state.rfi_frames.remove(&frame.index);
        while state.rfi_frames.len() > 256 {
            state.rfi_frames.pop_first();
        }
        state.completed_count += 1;
        let depth = state
            .accepted_count
            .saturating_sub(state.completed_count)
            .max(self.lookahead);
        state.pipeline_depth = Some(state.pipeline_depth.map_or(depth, |d| d.min(depth)));
        state.last_completed = state.last_completed.max(frame.index);
        state.last_progress = Some(Instant::now());
        state.completed.push_back(frame);
        if self.lookahead == 0
            && !state.drain_requested
            && state.completed_count >= state.accepted_count
        {
            state.poll_requested = false;
        }
    }

    fn query_until(&self, frame: u64, deadline: Instant) {
        let Some(mut failures) = self.query.try_lock() else {
            return;
        };
        loop {
            {
                let state = self.shared.state.lock();
                if state.fatal
                    || !state.completed.is_empty()
                    || state.last_completed >= frame
                    || Instant::now() >= deadline
                {
                    return;
                }
            }
            let query = self.query_locked(&mut failures);
            match query.kind {
                _ if query.fatal => return,
                QueryKind::Eof | QueryKind::Failed => return,
                QueryKind::NoOutput { .. } if !self.has_query_timeout => thread::yield_now(),
                _ => {}
            }
        }
    }

    fn pump(&self) {
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        let Shared { state, changed } = &*self.shared;
        loop {
            {
                let mut state = state.lock();
                changed.wait_while(&mut state, |state| {
                    !(state.stop || state.poll_requested || state.drain_requested || state.fatal)
                });
                if state.stop || state.fatal {
                    return;
                }
            }

            let query = {
                let mut failures = self.query.lock();
                let state = state.lock();
                // The encode thread may have queried while this waited for the lock
                if state.fatal || !(state.poll_requested || state.drain_requested) {
                    continue;
                }
                drop(state);
                self.query_locked(&mut failures)
            };
            let pause = Duration::from_millis(1);
            match query.kind {
                _ if query.fatal => return,
                QueryKind::Produced => {}
                QueryKind::Eof => return,
                QueryKind::NoOutput { .. } if query.disarmed => {}
                QueryKind::NoOutput { needs_input } => {
                    if self.has_query_timeout && !needs_input {
                        continue;
                    }
                    if query.has_waiter {
                        thread::yield_now();
                    } else {
                        changed.wait_while_for(
                            &mut state.lock(),
                            |state| !(state.stop || state.fatal || state.drain_requested),
                            pause,
                        );
                    }
                }
                QueryKind::Failed => {
                    changed.wait_while_for(
                        &mut state.lock(),
                        |state| !(state.stop || state.fatal),
                        pause,
                    );
                }
            }
        }
    }
}

struct Pool {
    device: ID3D11Device,
    desc: D3D11_TEXTURE2D_DESC,
    textures: Vec<ID3D11Texture2D>,
    next: usize,
}

impl Pool {
    fn new(device: ID3D11Device, plan: &Plan, count: usize) -> Option<Self> {
        let bind = if plan.preanalysis {
            D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0
        } else {
            D3D11_BIND_RENDER_TARGET.0
        };
        let mut pool = Self {
            device,
            desc: D3D11_TEXTURE2D_DESC {
                Width: plan.stream.width as u32,
                Height: plan.stream.height as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: if plan.stream.p010 {
                    DXGI_FORMAT_P010
                } else {
                    DXGI_FORMAT_NV12
                },
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind as u32,
                ..Default::default()
            },
            textures: Vec::new(),
            next: 0,
        };
        for _ in 0..count {
            pool.textures.push(pool.create_texture()?);
        }
        Some(pool)
    }

    fn create_texture(&self) -> Option<ID3D11Texture2D> {
        // AMFTextureArrayIndexGUID
        let array_index_guid = GUID::from_u128(0x28115527_e7c3_4b66_99d3_4f2ae6b47faf);
        let array_index: c_int = 0;
        let mut texture = None;
        if let Err(e) = unsafe {
            self.device
                .CreateTexture2D(&self.desc, None, Some(&mut texture))
        } {
            error!(
                "AMF: failed to create direct-render input texture, HRESULT: 0x{:08X}",
                e.code().0
            );
            return None;
        }
        let texture = texture?;
        let _ = unsafe {
            texture.SetPrivateData(
                &array_index_guid,
                size_of_val(&array_index) as u32,
                Some(ptr::from_ref(&array_index).cast()),
            )
        };
        Some(texture)
    }

    fn find_slot(&self, state: &State, preferred: Option<usize>) -> Option<usize> {
        let count = self.textures.len();
        preferred
            .into_iter()
            .chain((0..count).map(|offset| (self.next + offset) % count))
            .find(|&slot| state.slots[slot].state == SlotState::Free)
    }

    fn wait_for_slot(
        &mut self,
        shared: &Shared,
        state: &mut MutexGuard<State>,
        preferred: Option<usize>,
        deadline: Instant,
        is_done: impl Fn(&State) -> bool,
    ) -> Option<usize> {
        if let Some(slot) = self.find_slot(state, preferred) {
            return Some(slot);
        }
        if !state.fatal && self.textures.len() < MAX_SURFACES {
            let texture = MutexGuard::unlocked(state, || self.create_texture());
            if let Some(slot) = self.find_slot(state, preferred) {
                return Some(slot);
            }
            if let Some(texture) = texture.filter(|_| !state.fatal) {
                self.textures.push(texture);
                debug!(
                    "AMF: expanded direct-render input pool to {} surfaces",
                    self.textures.len()
                );
                return Some(self.textures.len() - 1);
            }
        }
        shared.changed.wait_while_until(
            state,
            |state| !(state.fatal || is_done(state) || self.find_slot(state, preferred).is_some()),
            deadline,
        );
        self.find_slot(state, preferred)
    }

    fn reserve(&mut self, state: &mut State, slot: usize) {
        self.next = (slot + 1) % self.textures.len();
        let slot = &mut state.slots[slot];
        slot.state = SlotState::Reserved;
        slot.released = false;
        slot.generation += 1;
    }
}

/// Long-term references a frame after a loss can refer to instead of being an IDR. Slot 0 is the
/// last IDR, so one before the loss stays when it hits all the newer ones.
#[derive(Default)]
struct References {
    slots: Vec<Option<u64>>,
    next: usize,
    pending: Option<usize>,
}

/// Counts an encoder, for how the settings are resolved for the next ones
struct Active;

impl Active {
    fn count(planned: i32) -> Self {
        let registered = ACTIVE_ENCODERS.fetch_add(1, Ordering::AcqRel) + 1;
        if registered != planned {
            debug!(
                "AMF: active session count changed during initialization (planned={planned}, registered={registered})"
            );
        }
        Self
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let active = ACTIVE_ENCODERS.fetch_sub(1, Ordering::AcqRel) - 1;
        info!("AMF: native encoder session closed (active={active})");
    }
}

pub struct Encoder {
    pump: Option<JoinHandle<()>>,
    // Dropped in this order: the component and the context terminate, which releases their surfaces
    reader: Arc<Reader>,
    context: Context,
    pool: Pool,
    observers: Observers,
    shared: Arc<Shared>,
    _runtime: Runtime,

    plan: Plan,
    applied: Applied,
    input_queue_size: usize,
    references: References,
    last_submitted: u64,
    lookahead_frames: VecDeque<u64>,
    prepared: Option<usize>,
    last_rendered: Option<usize>,

    submit_failures: u32,
    surface_failures: u32,
    backpressure_started: Option<Instant>,
    catchup_misses: u32,
    catchup_batches: u32,
    dropped_inputs: u32,

    active: Option<Active>,
}

// The runtime takes calls from any thread, one at a time
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn open(device: &ID3D11Device, params: &EncodeParams) -> Result<Self, Failure> {
        Self::create(device, Stream::new(params))
    }

    fn create(device: &ID3D11Device, stream: Stream) -> Result<Self, Failure> {
        let settings = &Settings::get(stream.video_format);
        let planned = ACTIVE_ENCODERS.load(Ordering::Acquire) + 1;
        info!(
            "AMF: creating native encoder session {}x{}@{} codec={} bitrate={}kbps (active={planned})",
            stream.width, stream.height, stream.framerate, stream.video_format, stream.bitrate_kbps
        );
        let mut encoder = Self::new(device.clone(), Plan::resolve(stream, settings, planned))?;
        encoder.active = Some(Active::count(planned));
        Ok(encoder)
    }

    fn new(device: ID3D11Device, plan: Plan) -> Result<Self, Failure> {
        let codec = &plan.codec;
        let stream = &plan.stream;
        let runtime = Runtime::load().ok_or(Failure::EncoderCreate)?;
        let context = runtime.create_context().map_err(|e| {
            error!("AMF: CreateContext failed, error: {e}");
            Failure::DeviceOrCapture
        })?;
        context.set(w!("DeviceSurfaceCacheSize"), 50_i64);
        let result = context.init_dx11(&device);
        if result != sdk::OK {
            error!("AMF: InitDX11 failed, error: {result}");
            return Err(Failure::DeviceOrCapture);
        }
        let component = runtime
            .create_component(&context, codec.component)
            .map_err(|e| {
                error!(
                    "AMF: CreateComponent failed for codec {}, error: {e}",
                    codec.name
                );
                match e {
                    _ if get_removed_reason(&device).is_some() => Failure::DeviceOrCapture,
                    sdk::NOT_SUPPORTED => Failure::UnsupportedFormat,
                    _ => Failure::EncoderCreate,
                }
            })?;

        let applied = config::configure(&component, &plan)?;
        let surface_format = if stream.p010 {
            sdk::SURFACE_P010
        } else {
            sdk::SURFACE_NV12
        };
        let result = component.init(surface_format, stream.width, stream.height);
        if result != sdk::OK {
            error!("AMF: encoder Init failed with the requested encode settings, error: {result}");
            return Err(match result {
                _ if get_removed_reason(&device).is_some() => Failure::DeviceOrCapture,
                sdk::NOT_SUPPORTED | sdk::INVALID_ARG => Failure::UnsupportedFormat,
                _ => Failure::EncoderInit,
            });
        }
        let verified = config::verify(&component, &plan, &applied)?;

        let lookahead = u64::from(plan.preanalysis);
        let pool = Pool::new(device.clone(), &plan, get_initial_surface_count(lookahead))
            .ok_or(Failure::DeviceOrCapture)?;
        let shared = Arc::<Shared>::default();
        {
            let mut state = shared.state.lock();
            state.slots = vec![Slot::default(); MAX_SURFACES];
            state.last_progress = Some(Instant::now());
        }
        let reader = Arc::new(Reader {
            component,
            device,
            shared: shared.clone(),
            output_type: codec.output_type,
            lookahead,
            max_failures: if stream.framerate > 0 {
                stream.framerate.max(30) as u32
            } else {
                60
            },
            has_query_timeout: verified.has_query_timeout,
            query: Mutex::default(),
            publication: Mutex::default(),
        });
        let mut encoder = Self {
            pump: None,
            reader: reader.clone(),
            context,
            pool,
            observers: Observers::new(&shared),
            shared,
            _runtime: runtime,
            input_queue_size: verified.input_queue_size,
            references: References {
                slots: vec![None; applied.ltr_slots],
                ..Default::default()
            },
            applied,
            plan,
            last_submitted: 0,
            lookahead_frames: VecDeque::new(),
            prepared: None,
            last_rendered: None,
            submit_failures: 0,
            surface_failures: 0,
            backpressure_started: None,
            catchup_misses: 0,
            catchup_batches: 0,
            dropped_inputs: 0,
            active: None,
        };
        let pump = thread::Builder::new()
            .name("amf-output".into())
            .spawn(move || {
                if panic::catch_unwind(AssertUnwindSafe(|| reader.pump())).is_err() {
                    error!("AMF: output pump failed");
                    reader.shared.state.lock().fatal = true;
                    reader.shared.changed.notify_all();
                }
            })
            .map_err(|e| {
                error!("AMF: couldn't start the output pump: {e}");
                Failure::DeviceOrCapture
            })?;
        encoder.pump = Some(pump);

        let Plan { codec, stream, .. } = &encoder.plan;
        info!(
            "AMF: standalone {} encoder created ({}x{} @ {}fps, LTR={}, PA={}, lookahead={lookahead}, input_queue={}, input_surfaces={}, client_slices={})",
            codec.name,
            stream.width,
            stream.height,
            stream.framerate,
            encoder.applied.ltr_slots,
            if encoder.plan.preanalysis {
                "on"
            } else {
                "off"
            },
            encoder.input_queue_size,
            encoder.pool.textures.len(),
            stream.slices_per_frame,
        );
        Ok(encoder)
    }

    fn retain_prepared(&mut self, state: &mut State) {
        if let Some(slot) = self.prepared.take() {
            if state.slots[slot].state == SlotState::Reserved {
                state.slots[slot].state = SlotState::Free;
                self.last_rendered = Some(slot);
            }
            self.shared.changed.notify_all();
        }
    }

    fn get_driver_deadline(&self) -> Instant {
        let period = get_frame_period_ms(self.plan.stream.framerate);
        Instant::now() + Duration::from_millis((period - 1).clamp(1, 20))
    }

    pub fn has_output_due(&self) -> bool {
        let state = self.shared.state.lock();
        !state.completed.is_empty()
            || state.completed_count < state.accepted_count.saturating_sub(self.reader.lookahead)
    }

    pub fn has_completed_output(&self) -> bool {
        !self.shared.state.lock().completed.is_empty()
    }

    /// Whether the preanalysis holds frames back until others come
    pub fn has_retained_tail(&self) -> bool {
        let state = self.shared.state.lock();
        let outstanding = state.accepted_count.saturating_sub(state.completed_count);
        (1..=self.reader.lookahead).contains(&outstanding)
    }

    pub fn set_bitrate(&self, bitrate_kbps: c_int) -> bool {
        bitrate_kbps > 0
            && config::set_bitrate(
                &self.reader.component,
                &self.plan,
                &self.applied,
                bitrate_kbps,
            )
    }

    pub fn encode(&mut self, frame: u64, force_idr: bool) -> Output {
        // Two frames cover the encoder's usual spikes. A frame that is late anyway is dropped
        // rather than queued.
        let budget = get_frame_period_ms(self.plan.stream.framerate) * 2 - 1;
        let deadline = Instant::now() + Duration::from_millis(budget.clamp(2, 50));
        let mut output = Output::default();
        let Some((slot, source)) = self.select_input(deadline, &mut output) else {
            return output;
        };
        let required = self.submit(slot, source, frame, force_idr, deadline, &mut output);
        if output.accepted_at.is_some() {
            self.collect(required, deadline, &mut output);
        } else {
            let mut state = self.shared.state.lock();
            if state.slots[slot].state == SlotState::Reserved {
                state.slots[slot].state = SlotState::Free;
                self.shared.changed.notify_all();
            }
        }
        output
    }

    fn select_input(
        &mut self,
        deadline: Instant,
        output: &mut Output,
    ) -> Option<(usize, Option<usize>)> {
        let shared = self.shared.clone();
        let lookahead = self.reader.lookahead;
        let mut state = shared.state.lock();
        state.take_completed(&mut output.frames);
        if state.fatal {
            output.fatal = true;
            return None;
        }
        if !output.frames.is_empty() {
            self.retain_prepared(&mut state);
            return None;
        }

        if !state.has_submit_capacity(lookahead) {
            shared.wait_for_output(&mut state, deadline, |state| {
                state.has_submit_capacity(lookahead)
            });
            state.take_completed(&mut output.frames);
            output.fatal = state.fatal;
            if output.fatal || !output.frames.is_empty() {
                self.retain_prepared(&mut state);
                return None;
            }
            if !state.has_submit_capacity(lookahead) {
                self.retain_prepared(&mut state);
                self.dropped_inputs += 1;
                if self.dropped_inputs == 1
                    || self.dropped_inputs.is_multiple_of(self.reader.max_failures)
                {
                    debug!(
                        "AMF: dropped stale input instead of increasing encoder latency (drops={}, accepted={}, outputs={}, lookahead={lookahead})",
                        self.dropped_inputs, state.accepted_count, state.completed_count
                    );
                }
                if state.has_stalled() {
                    error!(
                        "AMF: strict-depth wait made no output progress for 2 seconds; signaling reinit"
                    );
                    output.fatal = true;
                }
                return None;
            }
        }

        if let Some(slot) = self.prepared.take() {
            self.last_rendered = Some(slot);
            return Some((slot, None));
        }
        let Some(source) = self.last_rendered else {
            error!("AMF: encode called before any input surface was rendered");
            output.fatal = true;
            return None;
        };
        let slot = self.pool.wait_for_slot(
            &shared,
            &mut state,
            Some(source),
            deadline.min(self.get_driver_deadline()),
            |state| !state.completed.is_empty(),
        );
        state.take_completed(&mut output.frames);
        output.fatal = state.fatal;
        if output.fatal || !output.frames.is_empty() {
            return None;
        }
        let slot = slot?;
        self.pool.reserve(&mut state, slot);
        self.last_rendered = Some(slot);
        Some((slot, (slot != source).then_some(source)))
    }

    fn disable_rfi(&mut self, label: &str, result: i32) {
        warn!(
            "AMF: failed to apply {label} (error={result}); disabling RFI and falling back to IDR recovery"
        );
        self.references = References::default();
    }

    fn force_idr(&self, surface: &Surface) -> bool {
        let set = |name, value: sdk::Variant, label| {
            let result = surface.set(name, value);
            if result != sdk::OK {
                error!("AMF: failed to set {label} on recovery frame, error={result}");
            }
            result == sdk::OK
        };
        match self.plan.codec.format {
            Format::H264 => {
                set(w!("ForcePictureType"), 2_i64.into(), "H.264 IDR type")
                    && set(w!("InsertSPS"), true.into(), "H.264 SPS insertion")
                    && set(w!("InsertPPS"), true.into(), "H.264 PPS insertion")
            }
            Format::Hevc => {
                set(w!("HevcForcePictureType"), 2_i64.into(), "HEVC IDR type")
                    && set(w!("HevcInsertHeader"), true.into(), "HEVC header insertion")
            }
            Format::Av1 => {
                set(w!("Av1ForceFrameType"), 1_i64.into(), "AV1 keyframe type")
                    && set(
                        w!("Av1ForceInsertSequenceHeader"),
                        true.into(),
                        "AV1 sequence header insertion",
                    )
            }
        }
    }

    fn note_backpressure(&mut self) -> bool {
        self.submit_failures += 1;
        let started = *self.backpressure_started.get_or_insert_with(Instant::now);
        self.submit_failures >= self.reader.max_failures || started.elapsed() >= PROGRESS_TIMEOUT
    }

    fn submit(
        &mut self,
        slot: usize,
        source: Option<usize>,
        frame: u64,
        force_idr: bool,
        deadline: Instant,
        output: &mut Output,
    ) -> Option<u64> {
        let shared = self.shared.clone();
        let reader = self.reader.clone();
        let texture = &self.pool.textures[slot];
        if let Some(source) = source {
            match unsafe { reader.device.GetImmediateContext() } {
                Ok(context) => unsafe {
                    context.CopyResource(texture, &self.pool.textures[source]);
                },
                Err(e) => {
                    error!(
                        "AMF: could not acquire D3D11 context for repeated lookahead input: {e}"
                    );
                    output.fatal = true;
                    return None;
                }
            }
        }
        if let Some(reason) = get_removed_reason(&reader.device) {
            error!(
                "AMF: D3D11 device lost before native input submission, reason: 0x{:08X}",
                reason.0
            );
            output.fatal = true;
            return None;
        }

        let observer = ptr::from_ref(&self.observers.observers[slot]).cast();
        let surface = match unsafe { self.context.wrap_texture(texture, observer) } {
            Ok(surface) => surface,
            Err(e) => {
                error!("AMF: CreateSurfaceFromDX11Native failed, error: {e}");
                self.surface_failures += 1;
                if let Some(reason) = get_removed_reason(&reader.device) {
                    error!("AMF: D3D11 device lost, reason: 0x{:08X}", reason.0);
                    output.fatal = true;
                } else if self.surface_failures >= reader.max_failures {
                    error!("AMF: repeated native surface creation failures; signaling reinit");
                    output.fatal = true;
                }
                return None;
            }
        };
        self.surface_failures = 0;
        let generation = {
            let mut state = shared.state.lock();
            state.live_surfaces += 1;
            state.slots[slot].generation
        };
        // Hardware surfaces can be aligned to 16 lines
        surface.set_crop(self.plan.stream.width, self.plan.stream.height);
        surface.set_pts(frame as i64);
        surface.set(SURFACE_GENERATION, generation);

        const LTR_INTERVAL: u64 = 4;
        let reference = self.references.pending.filter(|_| !force_idr);
        let mut mark = None;
        let mut next_mark = self.references.next;
        let mut recovers = false;
        let slots = self.references.slots.len();
        if force_idr {
            if !self.force_idr(&surface) {
                output.fatal = true;
                return None;
            }
            mark = (slots > 0).then_some(0);
            next_mark = usize::from(slots > 1);
        } else if let Some(reference) = reference {
            let bitfield = 1_i64 << reference;
            let result = surface.set(self.plan.codec.force_ltr_reference, bitfield);
            recovers = result == sdk::OK;
            if !recovers {
                self.disable_rfi("forced LTR reference", result);
                if !self.force_idr(&surface) {
                    output.fatal = true;
                    return None;
                }
            }
        } else if slots > 0 && frame.is_multiple_of(LTR_INTERVAL) {
            mark = Some(next_mark);
            next_mark += 1;
            if next_mark >= slots {
                next_mark = usize::from(slots > 1);
            }
        }
        if let Some(slot) = mark {
            let result = surface.set(self.plan.codec.mark_ltr, slot as i64);
            if result != sdk::OK {
                self.disable_rfi("LTR mark", result);
                mark = None;
            }
        }

        // SubmitInput can block for long in a stalled runtime
        {
            let has_capacity = |state: &State| state.in_flight <= self.input_queue_size;
            let mut state = shared.state.lock();
            if !has_capacity(&state) {
                if !state.fatal && state.completed.is_empty() {
                    shared.wait_for_output(&mut state, deadline, has_capacity);
                }
                state.take_completed(&mut output.frames);
                output.fatal = state.fatal;
                if output.fatal || !output.frames.is_empty() {
                    return None;
                }
                if !has_capacity(&state) {
                    let in_flight = state.in_flight;
                    drop(state);
                    let is_stuck = self.note_backpressure();
                    if self.submit_failures == 1 || self.submit_failures.is_multiple_of(10) {
                        warn!(
                            "AMF: not entering SubmitInput while the reported queue is saturated (consecutive={}, in_flight={in_flight}, queue={})",
                            self.submit_failures, self.input_queue_size
                        );
                    }
                    if is_stuck {
                        error!(
                            "AMF: saturated input queue made no bounded progress; signaling reinit"
                        );
                        output.fatal = true;
                    }
                    return None;
                }
            }
        }
        if Instant::now() >= deadline {
            return None;
        }

        let mut retries = 0;
        let (result, publication) = loop {
            let publication = reader.publication.lock();
            let result = reader.component.submit(&surface);
            if !matches!(result, sdk::INPUT_FULL | sdk::DECODER_NO_FREE_SURFACES) {
                break (result, publication);
            }
            drop(publication);

            let mut state = shared.state.lock();
            let is_over = |state: &State| {
                state.fatal || !state.completed.is_empty() || Instant::now() >= deadline
            };
            if retries < 20 && !is_over(&state) {
                retries += 1;
                let completed = state.completed_count;
                let in_flight = state.in_flight;
                shared.wait_for_output(
                    &mut state,
                    deadline.min(Instant::now() + Duration::from_millis(1)),
                    |state| state.completed_count > completed || state.in_flight < in_flight,
                );
                if !is_over(&state) {
                    continue;
                }
            }
            state.take_completed(&mut output.frames);
            output.fatal = state.fatal;
            if output.fatal || !output.frames.is_empty() {
                return None;
            }
            let in_flight = state.in_flight;
            drop(state);
            warn!(
                "AMF: SubmitInput still {} after retries, dropping frame {frame} (in_flight={in_flight})",
                if result == sdk::INPUT_FULL {
                    "AMF_INPUT_FULL"
                } else {
                    "AMF_DECODER_NO_FREE_SURFACES"
                }
            );
            if self.note_backpressure() {
                error!(
                    "AMF: submit backpressure made no bounded progress; signaling reinit (consecutive={}, in_flight={in_flight})",
                    self.submit_failures
                );
                output.fatal = true;
            }
            return None;
        };
        // NEED_MORE_INPUT took the surface too, the lookahead only defers its output
        if !matches!(result, sdk::OK | sdk::NEED_MORE_INPUT) {
            drop(publication);
            error!("AMF: SubmitInput failed, error: {result}");
            self.submit_failures += 1;
            if let Some(reason) = get_removed_reason(&reader.device) {
                error!(
                    "AMF: D3D11 device lost after SubmitInput, reason: 0x{:08X}",
                    reason.0
                );
                output.fatal = true;
            } else if self.submit_failures >= reader.max_failures {
                error!(
                    "AMF: {} consecutive SubmitInput failures, signaling reinit",
                    self.submit_failures
                );
                output.fatal = true;
            }
            return None;
        }
        self.submit_failures = 0;
        self.backpressure_started = None;
        // The runtime has its own reference, this one would delay the texture's release
        drop(surface);

        let lookahead = reader.lookahead;
        self.last_submitted = self.last_submitted.max(frame);
        self.lookahead_frames.push_back(frame);
        while self.lookahead_frames.len() as u64 > lookahead + 1 {
            self.lookahead_frames.pop_front();
        }
        let required =
            (self.lookahead_frames.len() as u64 > lookahead).then(|| self.lookahead_frames[0]);

        let references = &mut self.references;
        if force_idr || reference.is_some() {
            for (slot, marked) in references.slots.iter_mut().enumerate() {
                if Some(slot) != reference {
                    *marked = None;
                }
            }
            references.pending = None;
        }
        if let Some(slot) = mark {
            references.slots[slot] = Some(frame);
            references.next = next_mark;
        }

        let mut state = shared.state.lock();
        let now = Instant::now();
        output.accepted_at = Some(now);
        if state.slots[slot].released {
            state.slots[slot].state = SlotState::Free;
            shared.changed.notify_all();
        } else {
            state.slots[slot].state = SlotState::InFlight;
            state.in_flight += 1;
        }
        state.accepted_count += 1;
        if state.accepted_count == lookahead + 1 {
            state.last_progress = Some(now);
        }
        if recovers {
            state.rfi_frames.insert(frame);
        }
        drop(state);
        drop(publication);
        required
    }

    fn collect(&mut self, required: Option<u64>, deadline: Instant, output: &mut Output) {
        let shared = &*self.shared;
        let mut state = shared.state.lock();
        state.take_completed(&mut output.frames);
        let is_reached = |state: &State| required.is_some_and(|r| state.last_completed >= r);

        if let Some(required) = required
            && !is_reached(&state)
            && output.frames.is_empty()
        {
            state.poll_waiters += 1;
            if self.reader.lookahead == 0 {
                MutexGuard::unlocked(&mut state, || {
                    self.reader.query_until(required, deadline);
                });
                state.take_completed(&mut output.frames);
            }
            if !is_reached(&state) && output.frames.is_empty() {
                shared.wait_for_output(&mut state, deadline, is_reached);
            }
            state.poll_waiters -= 1;
        }
        if !is_reached(&state) {
            state.poll_requested = true;
        }
        shared.changed.notify_all();
        state.take_completed(&mut output.frames);
        output.fatal = state.fatal;

        if required.is_none() || is_reached(&state) {
            self.catchup_misses = 0;
        } else {
            self.catchup_misses += 1;
            if self.catchup_misses.is_multiple_of(self.reader.max_failures) {
                warn!(
                    "AMF: encoder output has not caught up for {} submitted frames (owned_surfaces={}, accepted={}, outputs={})",
                    self.catchup_misses,
                    state.in_flight,
                    state.accepted_count,
                    state.completed_count
                );
            }
        }
        if required.is_some() && state.has_stalled() {
            error!("AMF: accepted input but produced no output for 2 seconds; signaling reinit");
            output.fatal = true;
        }
        if let [_, .., last] = &output.frames[..] {
            self.catchup_batches += 1;
            if self
                .catchup_batches
                .is_multiple_of(self.reader.max_failures)
            {
                debug!(
                    "AMF: observed {} multi-frame catch-up batches; latest drained {} frames through frame {}",
                    self.catchup_batches,
                    output.frames.len(),
                    last.index
                );
            }
        }
    }

    pub fn drain_output(&self, timeout: Duration) -> Output {
        let mut output = Output::default();
        let mut state = self.shared.state.lock();
        if !state.fatal
            && !state.drain_complete
            && (state.drain_requested || state.accepted_count > state.completed_count)
        {
            if state.completed.is_empty() && !timeout.is_zero() {
                self.shared
                    .wait_for_output(&mut state, Instant::now() + timeout, |state| {
                        state.drain_complete
                    });
            } else if !mem::replace(&mut state.poll_requested, true) {
                self.shared.changed.notify_all();
            }
        }
        state.take_completed(&mut output.frames);
        output.fatal = state.fatal;
        output
    }

    fn begin_drain(&self) -> bool {
        {
            let mut state = self.shared.state.lock();
            if state.drain_requested {
                return true;
            }
            state.drain_requested = true;
            state.drain_complete = false;
            state.poll_requested = true;
        }
        self.shared.changed.notify_all();

        let mut retries = 0;
        let result = loop {
            let result = self.reader.component.drain();
            if !matches!(result, sdk::INPUT_FULL | sdk::REPEAT) || retries == 100 {
                break result;
            }
            retries += 1;
            let mut state = self.shared.state.lock();
            self.shared
                .changed
                .wait_for(&mut state, Duration::from_millis(1));
            if state.fatal {
                break result;
            }
        };
        if matches!(result, sdk::OK | sdk::EOF) {
            return true;
        }
        let mut state = self.shared.state.lock();
        state.drain_requested = false;
        state.poll_requested = false;
        self.shared.changed.notify_all();
        error!("AMF: failed to begin delayed-output drain, error: {result}");
        false
    }

    pub fn invalidate(&mut self, first: u64, last: u64) -> bool {
        let slots = &mut self.references.slots;
        if slots.is_empty() {
            return false;
        }
        let best = slots
            .iter()
            .enumerate()
            .filter_map(|(slot, frame)| frame.filter(|&frame| frame < first).zip(Some(slot)))
            .max_by_key(|&(frame, slot)| (frame, std::cmp::Reverse(slot)));
        let Some((frame, slot)) = best else {
            warn!("AMF: RFI failed, no valid LTR frame before frame {first}");
            return false;
        };
        // Frames submitted since the loss can depend on it
        let last = last.max(self.last_submitted);
        for marked in slots {
            if marked.is_some_and(|frame| (first..=last).contains(&frame)) {
                *marked = None;
            }
        }
        self.references.pending = Some(slot);
        info!(
            "AMF: RFI pending, using LTR index {slot} (frame {frame}) for invalidated frames {first}-{last}"
        );
        true
    }

    pub fn set_hdr_metadata(&self, metadata: Option<&HdrMetadata>) -> bool {
        let component = &self.reader.component;
        let property = self.plan.codec.hdr_metadata;
        let Some(metadata) = metadata else {
            let result = component.set(property, None::<&sdk::Buffer>);
            if result != sdk::OK {
                warn!("AMF: failed to clear HDR metadata, error: {result}");
            }
            return result == sdk::OK;
        };

        #[repr(C)]
        struct AmfHdrMetadata {
            chromaticities: [[u16; 2]; 4],
            /// 1/10000 nit
            max_mastering_luminance: u32,
            min_mastering_luminance: u32,
            max_content_light_level: u16,
            max_frame_average_light_level: u16,
        }
        let Ok(buffer) = self.context.alloc_host_buffer(size_of::<AmfHdrMetadata>()) else {
            warn!("AMF: failed to allocate HDR metadata buffer");
            return false;
        };
        let native = buffer.get_native().cast::<AmfHdrMetadata>();
        if native.is_null() {
            warn!("AMF: failed to allocate HDR metadata buffer");
            return false;
        }
        unsafe {
            native.write_unaligned(AmfHdrMetadata {
                chromaticities: metadata.chromaticities,
                max_mastering_luminance: u32::from(metadata.max_display_luminance) * 10000,
                min_mastering_luminance: metadata.min_display_luminance.into(),
                max_content_light_level: metadata.max_content_light_level,
                max_frame_average_light_level: metadata.max_frame_average_light_level,
            });
        }
        let result = component.set(property, Some(&buffer));
        if result != sdk::OK {
            warn!("AMF: failed to apply HDR metadata, error: {result}");
            return false;
        }
        info!(
            "AMF: HDR metadata set (max luminance: {} nits)",
            metadata.max_display_luminance
        );
        true
    }

    /// The texture to draw the next frame into
    pub fn acquire_input(&mut self) -> Option<&ID3D11Texture2D> {
        if self.prepared.is_none() {
            let deadline = self.get_driver_deadline();
            let mut state = self.shared.state.lock();
            let slot = self
                .pool
                .wait_for_slot(&self.shared, &mut state, None, deadline, |_| false)
                .filter(|_| !state.fatal);
            let Some(slot) = slot else {
                error!("AMF: no free direct-render input surface after bounded wait");
                return None;
            };
            self.pool.reserve(&mut state, slot);
            self.prepared = Some(slot);
        }
        self.prepared.map(|slot| &self.pool.textures[slot])
    }

    pub fn cancel_input(&mut self) {
        if let Some(slot) = self.prepared.take() {
            let mut state = self.shared.state.lock();
            if state.slots[slot].state == SlotState::Reserved {
                state.slots[slot].state = SlotState::Free;
            }
            self.shared.changed.notify_all();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.shared.state.lock().stop = true;
        self.shared.changed.notify_all();
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}

#[repr(C)]
pub struct HdrMetadata {
    chromaticities: [[u16; 2]; 4],
    max_display_luminance: u16,
    min_display_luminance: u16,
    max_content_light_level: u16,
    max_frame_average_light_level: u16,
}

impl From<&crate::video::backend::HdrMetadata> for HdrMetadata {
    fn from(metadata: &crate::video::backend::HdrMetadata) -> Self {
        let [red, green, blue] = metadata.primaries;
        Self {
            chromaticities: [red, green, blue, metadata.white],
            max_display_luminance: metadata.max_display_luminance,
            min_display_luminance: metadata.min_display_luminance,
            max_content_light_level: metadata.max_content_light_level,
            max_frame_average_light_level: metadata.max_frame_average_light_level,
        }
    }
}

type WriteFrame = unsafe extern "C" fn(
    context: *mut c_void,
    data: *const u8,
    length: usize,
    index: u64,
    idr: bool,
    after_rfi: bool,
);

#[repr(C)]
struct EncodeResult {
    accepted: bool,
    fatal: bool,
    since_accepted_ns: i64,
}

impl Output {
    fn pass(self, context: *mut c_void, write: WriteFrame) -> EncodeResult {
        for frame in &self.frames {
            unsafe {
                write(
                    context,
                    frame.data.as_ptr(),
                    frame.data.len(),
                    frame.index,
                    frame.idr,
                    frame.after_rfi,
                );
            }
        }
        EncodeResult {
            accepted: self.accepted_at.is_some(),
            fatal: self.fatal,
            since_accepted_ns: self
                .accepted_at
                .map_or(0, |accepted| accepted.elapsed().as_nanos() as i64),
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_create(
    device: *mut c_void,
    stream: *const Stream,
    failure: *mut Failure,
) -> *mut Encoder {
    let created = unsafe { ID3D11Device::from_raw_borrowed(&device) }
        .ok_or(Failure::DeviceOrCapture)
        .and_then(|device| Encoder::create(device, unsafe { *stream }));
    unsafe { failure.write(*created.as_ref().err().unwrap_or(&Failure::None)) };
    created.map_or(ptr::null_mut(), |encoder| Box::into_raw(Box::new(encoder)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_destroy(encoder: *mut Encoder) {
    if !encoder.is_null() {
        drop(unsafe { Box::from_raw(encoder) });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_encode(
    encoder: *mut Encoder,
    frame: u64,
    force_idr: bool,
    context: *mut c_void,
    write: WriteFrame,
) -> EncodeResult {
    let encoder = unsafe { &mut *encoder };
    encoder.encode(frame, force_idr).pass(context, write)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_drain_output(
    encoder: *mut Encoder,
    timeout_ms: u32,
    context: *mut c_void,
    write: WriteFrame,
) -> EncodeResult {
    let encoder = unsafe { &*encoder };
    encoder
        .drain_output(Duration::from_millis(timeout_ms.into()))
        .pass(context, write)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_has_output_due(encoder: *mut Encoder) -> bool {
    unsafe { &*encoder }.has_output_due()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_has_completed_output(encoder: *mut Encoder) -> bool {
    unsafe { &*encoder }.has_completed_output()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_has_retained_tail(encoder: *mut Encoder) -> bool {
    unsafe { &*encoder }.has_retained_tail()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_begin_drain(encoder: *mut Encoder) -> bool {
    unsafe { &*encoder }.begin_drain()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_invalidate(encoder: *mut Encoder, first: u64, last: u64) -> bool {
    unsafe { &mut *encoder }.invalidate(first, last)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_set_bitrate(encoder: *mut Encoder, bitrate_kbps: c_int) -> bool {
    unsafe { &*encoder }.set_bitrate(bitrate_kbps)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_set_hdr_metadata(
    encoder: *mut Encoder,
    metadata: *const HdrMetadata,
) -> bool {
    unsafe { (&*encoder).set_hdr_metadata(metadata.as_ref()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_get_input_texture(encoder: *mut Encoder) -> *mut c_void {
    unsafe { &*encoder }.pool.textures[0].as_raw()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_acquire_input(encoder: *mut Encoder) -> *mut c_void {
    unsafe { &mut *encoder }
        .acquire_input()
        .map_or(ptr::null_mut(), |texture| texture.as_raw())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_amf_cancel_input(encoder: *mut Encoder) {
    unsafe { &mut *encoder }.cancel_input();
}
