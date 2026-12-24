//! Converts SDR to HDR with NVIDIA's RTX HDR, on the GPU

use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;
use std::sync::{Arc, OnceLock};

use glow::{
    HasContext, NativeBuffer, NativeFramebuffer, NativeProgram, NativeTexture, PixelUnpackData,
};
use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
use log::error;
use parking_lot::Mutex;

use super::cuda::{Kernel, Mapping, Primary, Resource, Stream};
use super::egl::Context;
use super::gl;
use super::rtx_hdr::Settings;
use crate::nvenc::{CUDA_MEMORY_ARRAY, CUDA_MEMORY_DEVICE, CudaCopy};

/// Where the libraries are installed, None for builds without them
const RUNTIME: Option<&str> = option_env!("TRUEHDR_RUNTIME_DIR");

pub const IS_AVAILABLE: bool = RUNTIME.is_some();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// 0 to 200, like the saturation
    pub contrast: u32,
    pub saturation: u32,
    /// 10 to 100
    pub middle_gray: u32,
    /// 400 to 2000 nits
    pub peak: u32,
}

impl Tuning {
    pub const DEFAULT: Self = Self {
        contrast: 100,
        saturation: 100,
        middle_gray: 50,
        peak: 1000,
    };

    /// The library takes peaks up to 2000 nits, but doesn't get above 1000. So it runs at that,
    /// and the brightness is scaled after it.
    fn get_native(self) -> Self {
        if self.peak <= 1000 {
            return self;
        }
        let middle_gray = f64::from(self.middle_gray) * 1000.0 / f64::from(self.peak);
        Self {
            middle_gray: (middle_gray.round() as u32).clamp(10, 100),
            peak: 1000,
            ..self
        }
    }

    /// The 10 bit PQ values with the requested peak for those of the library
    fn create_peak_table(self) -> [u32; 1024] {
        let native = f64::from(self.get_native().middle_gray);
        let (gray, peak) = (f64::from(self.middle_gray), f64::from(self.peak));
        let scale = peak / 1000.0;
        std::array::from_fn(|code| {
            let p = (code as f64 / 1023.0).powf(32.0 / 2523.0);
            let nits = 10000.0
                * ((p - 3424.0 / 4096.0).max(0.0) / (2413.0 / 128.0 - 2392.0 / 128.0 * p))
                    .powf(16384.0 / 2610.0);
            let mut corrected = nits * scale;
            // The library's lowest gray is 10, so below that scaling alone would brighten the
            // midtones too
            if gray < 10.0 * scale {
                corrected = if nits <= native {
                    nits * gray / native
                } else {
                    gray + (nits - native) * (peak - gray) / (1000.0 - native)
                };
            }
            let x = (corrected / 10000.0).clamp(0.0, 1.0).powf(2610.0 / 16384.0);
            let pq = ((3424.0 / 4096.0 + 2413.0 / 128.0 * x) / (1.0 + 2392.0 / 128.0 * x))
                .powf(2523.0 / 32.0);
            ((pq * 1023.0).round() as u32).min(1023)
        })
    }
}

/// NvCVImage
#[repr(C)]
struct NvImage {
    width: u32,
    height: u32,
    pitch: i32,
    pixel_format: c_int,
    component_type: c_int,
    sizes: [u8; 4],
    memory: [u8; 4],
    pixels: *mut c_void,
    delete: [*mut c_void; 2],
    buffer_bytes: u64,
}

const _: () = assert!(size_of::<NvImage>() == 64);

impl NvImage {
    fn new() -> Box<Self> {
        Box::new(unsafe { std::mem::zeroed() })
    }
}

struct Api {
    create: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int,
    destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
    set_image: unsafe extern "C" fn(*mut c_void, *const c_char, *mut NvImage) -> c_int,
    set_u32: unsafe extern "C" fn(*mut c_void, *const c_char, u32) -> c_int,
    set_stream: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> c_int,
    create_stream: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    destroy_stream: unsafe extern "C" fn(*mut c_void) -> c_int,
    load: unsafe extern "C" fn(*mut c_void) -> c_int,
    run: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    allocate: unsafe extern "C" fn(*mut NvImage, u32, u32, u32, u32, u32, u32, u32) -> c_int,
    free: unsafe extern "C" fn(*mut NvImage),
    describe: unsafe extern "C" fn(c_int) -> *const c_char,
    /// They register callbacks in the process, so they can't be unloaded
    _libraries: Vec<std::mem::ManuallyDrop<Library>>,
}

impl Api {
    fn load() -> Result<Self, String> {
        let root = Path::new(RUNTIME.ok_or("not available in this build")?);
        let mut libraries = Vec::new();
        let mut open = |path: &OsStr| {
            let library = unsafe { Library::open(Some(path), RTLD_NOW | RTLD_GLOBAL) }
                .map_err(|e| format!("cannot load {}: {e}", path.display()))?;
            libraries.push(std::mem::ManuallyDrop::new(library));
            Ok::<_, String>(libraries.len() - 1)
        };
        // Dependencies first, as they aren't in the library path
        open(
            root.join("nvidia_vfx.libs/libcudart-256e6409.so.12.9.79")
                .as_os_str(),
        )?;
        let directory = root.join("nvvfx/libs");
        let mut open_local = |name: &str| open(directory.join(name).as_os_str());
        for name in [
            "libnppc.so.12",
            "libnppial.so.12",
            "libnppicc.so.12",
            "libnppidei.so.12",
            "libnppif.so.12",
            "libnppig.so.12",
            "libnppim.so.12",
            "libnppist.so.12",
            "libnppitc.so.12",
            "libcudnn.so.9",
        ] {
            open_local(name)?;
        }
        let images = open_local("libNVCVImage.so")?;
        open_local("libnvngxruntime.so")?;
        open_local("libVideoFXLocal.so")?;
        let effects = open_local("libVideoFX.so")?;
        open_local("libnvVFXTrueHDR.so")?;
        open_local("libnvidia-ngx-truehdr.so.1.2.3")?;

        macro_rules! get {
            ($library:expr, $name:literal) => {
                *unsafe { libraries[$library].get(concat!($name, "\0").as_bytes()) }
                    .map_err(|e| format!("missing runtime symbol {}: {e}", $name))?
            };
        }
        Ok(Self {
            create: get!(effects, "NvVFX_CreateEffect"),
            destroy: get!(effects, "NvVFX_DestroyEffect"),
            set_image: get!(effects, "NvVFX_SetImage"),
            set_u32: get!(effects, "NvVFX_SetU32"),
            set_stream: get!(effects, "NvVFX_SetCudaStream"),
            create_stream: get!(effects, "NvVFX_CudaStreamCreate"),
            destroy_stream: get!(effects, "NvVFX_CudaStreamDestroy"),
            load: get!(effects, "NvVFX_Load"),
            run: get!(effects, "NvVFX_Run"),
            allocate: get!(images, "NvCVImage_Alloc"),
            free: get!(images, "NvCVImage_Dealloc"),
            describe: get!(images, "NvCV_GetErrorStringFromCode"),
            _libraries: libraries,
        })
    }

    fn check(&self, operation: &str, status: c_int) -> Option<()> {
        if status == 0 {
            return Some(());
        }
        let message = unsafe { (self.describe)(status) };
        let message = if message.is_null() {
            "unknown NVIDIA status".into()
        } else {
            unsafe { CStr::from_ptr(message) }.to_string_lossy()
        };
        error!("RTX HDR: {operation}: {message}");
        None
    }
}

fn get_api() -> Option<&'static Api> {
    static API: OnceLock<Api> = OnceLock::new();
    static LOADING: Mutex<()> = Mutex::new(());
    let _loading = LOADING.lock();
    if API.get().is_none() {
        let api = Api::load().inspect_err(|e| error!("RTX HDR: {e}")).ok()?;
        let _ = API.set(api);
    }
    API.get()
}

/// Creates a stream with the context current. The library needs that in processes that use CUDA
/// without OpenGL.
pub fn create_stream(primary: &Arc<Primary>) -> Option<Stream> {
    let api = get_api()?;
    let mut raw = ptr::null_mut();
    api.check("create CUDA stream", unsafe {
        (api.create_stream)(&mut raw)
    })?;
    Some(Stream {
        primary: primary.clone(),
        raw,
        destroy: Some(api.destroy_stream),
    })
}

/// The conversion of pictures in the memory of CUDA. All of it needs the context current.
pub struct Effect {
    api: &'static Api,
    primary: Arc<Primary>,
    stream: *mut c_void,
    effect: *mut c_void,
    input: Box<NvImage>,
    output: Box<NvImage>,
    peak: Option<(Kernel, u64)>,
    applied: Option<Tuning>,
}

unsafe impl Send for Effect {}

impl Effect {
    /// The stream has to outlive it
    pub fn new(stream: &Stream, (width, height): (i32, i32)) -> Option<Self> {
        let sizes = 16..=8192;
        if !sizes.contains(&width) || !sizes.contains(&height) {
            error!("RTX HDR: frame dimensions must be between 16 and 8192");
            return None;
        }
        let (width, height) = (width as u32, height as u32);
        let api = get_api()?;
        let mut effect = Self {
            api,
            primary: stream.primary.clone(),
            stream: stream.raw,
            effect: ptr::null_mut(),
            input: NvImage::new(),
            output: NvImage::new(),
            peak: None,
            applied: None,
        };
        // NVCV_RGBA and NVCV_RGB10A2 of unsigned integers, interleaved in GPU memory
        unsafe {
            api.check(
                "create TrueHDR",
                (api.create)(c"TrueHDR".as_ptr(), &mut effect.effect),
            )?;
            api.check(
                "set stream",
                (api.set_stream)(effect.effect, c"CudaStream".as_ptr(), stream.raw),
            )?;
            api.check(
                "allocate RGBA8 input",
                (api.allocate)(&mut *effect.input, width, height, 6, 1, 0, 1, 1),
            )?;
            api.check(
                "allocate RGB10A2 output",
                (api.allocate)(&mut *effect.output, width, height, 13, 11, 0, 1, 1),
            )?;
            api.check(
                "set input",
                (api.set_image)(effect.effect, c"SrcImage0".as_ptr(), &mut *effect.input),
            )?;
            api.check(
                "set output",
                (api.set_image)(effect.effect, c"DstImage0".as_ptr(), &mut *effect.output),
            )?;
        }
        effect.apply(Tuning::DEFAULT)?;
        effect.set(c"DebandingOff", 0)?;
        api.check("load TrueHDR", unsafe { (api.load)(effect.effect) })?;
        Some(effect)
    }

    fn set(&self, name: &CStr, value: u32) -> Option<()> {
        let result = unsafe { (self.api.set_u32)(self.effect, name.as_ptr(), value) };
        self.api.check(&name.to_string_lossy(), result)
    }

    fn apply(&mut self, tuning: Tuning) -> Option<()> {
        const TABLE_SIZE: usize = 1024 * 4;
        if self.applied == Some(tuning) {
            return Some(());
        }
        let cuda = self.primary.api;
        if tuning.peak > 1000 {
            if self.peak.is_none() {
                let kernel = Kernel::load(&self.primary, c"map_peak")?;
                let mut table = 0;
                let result = unsafe { (cuda.allocate)(&mut table, TABLE_SIZE) };
                (self.primary).check(result, "RTX HDR: cannot allocate peak correction table")?;
                self.peak = Some((kernel, table));
            }
            let (_, table) = self.peak.as_ref()?;
            let values = tuning.create_peak_table();
            let result =
                unsafe { (cuda.copy_from_host)(*table, values.as_ptr().cast(), TABLE_SIZE) };
            (self.primary).check(result, "RTX HDR: cannot upload peak correction table")?;
        }
        let native = tuning.get_native();
        self.set(c"Contrast", tuning.contrast)?;
        self.set(c"Saturation", tuning.saturation)?;
        self.set(c"MiddleGray", native.middle_gray)?;
        self.set(c"Luminance", native.peak)?;
        self.applied = Some(tuning);
        Some(())
    }

    /// Converts the input to the output, on the stream
    fn run(&mut self, tuning: Tuning) -> Option<()> {
        if self.applied != Some(tuning) {
            let result = unsafe { (self.primary.api.synchronize_stream)(self.stream) };
            (self.primary).check(
                result,
                "RTX HDR: cannot drain the CUDA stream before updating tuning",
            )?;
        }
        self.apply(tuning)?;
        self.api
            .check("run TrueHDR", unsafe { (self.api.run)(self.effect, 1) })?;
        if tuning.peak <= 1000 {
            return Some(());
        }
        let (kernel, table) = self.peak.as_ref()?;
        let NvImage {
            mut pixels,
            pitch,
            mut width,
            mut height,
            ..
        } = *self.output;
        let (mut table, mut pitch) = (*table, pitch as u32);
        let grid = [width.div_ceil(32), height.div_ceil(8)];
        let mut arguments: [*mut c_void; 5] = [
            (&raw mut pixels).cast(),
            (&raw mut pitch).cast(),
            (&raw mut width).cast(),
            (&raw mut height).cast(),
            (&raw mut table).cast(),
        ];
        unsafe { kernel.launch(self.stream, grid, [32, 8], &mut arguments) }
    }

    /// Converts the source to packed pixels at `destination`. Only the position in the source has
    /// to be set in the copy.
    pub fn convert(
        &mut self,
        mut source: CudaCopy,
        destination: u64,
        tuning: Tuning,
    ) -> Option<()> {
        let row_size = self.input.width as usize * 4;
        let height = self.input.height as usize;
        source.destination_type = CUDA_MEMORY_DEVICE;
        source.destination_device = self.input.pixels as u64;
        source.destination_pitch = self.input.pitch as usize;
        source.width_in_bytes = row_size;
        source.height = height;
        self.copy(&source)?;
        self.run(tuning)?;
        let mut copy = CudaCopy::new();
        copy.source_type = CUDA_MEMORY_DEVICE;
        copy.source_device = self.output.pixels as u64;
        copy.source_pitch = self.output.pitch as usize;
        copy.destination_type = CUDA_MEMORY_DEVICE;
        copy.destination_device = destination;
        copy.destination_pitch = row_size;
        copy.width_in_bytes = row_size;
        copy.height = height;
        self.copy(&copy)
    }

    fn copy(&self, copy: &CudaCopy) -> Option<()> {
        let result = unsafe { (self.primary.api.copy_2d_async)(copy, self.stream) };
        self.primary.check(result, "RTX HDR: cannot copy a picture")
    }
}

impl Drop for Effect {
    fn drop(&mut self) {
        let Some(_entered) = self.primary.enter() else {
            return;
        };
        let cuda = self.primary.api;
        unsafe {
            (cuda.synchronize_stream)(self.stream);
            if let Some((_, table)) = self.peak.take() {
                (cuda.free)(table);
            }
            if !self.effect.is_null() {
                (self.api.destroy)(self.effect);
            }
            for image in [&mut self.input, &mut self.output] {
                if !image.pixels.is_null() {
                    (self.api.free)(&mut **image);
                }
            }
        }
    }
}

/// The conversion of GL textures. Everything needs both contexts current.
pub struct TrueHdrFilter {
    context: Arc<Context>,
    size: (i32, i32),
    /// Before the effect, and after it or without it
    textures: [NativeTexture; 2],
    framebuffer: NativeFramebuffer,
    program: NativeProgram,
    /// CUDA can't write to RGB10_A2 textures, but to this
    buffer: NativeBuffer,
    /// Before the effect, and of the buffer
    resources: [Resource; 2],
    effect: Effect,
}

impl TrueHdrFilter {
    pub fn new(context: &Arc<Context>, stream: &Stream, size: (i32, i32)) -> Option<Self> {
        let primary = &stream.primary;
        let effect = Effect::new(stream, size)?;
        let gl = &context.gl;
        let program = gl::link(gl, ("RTX HDR vertices", VERTEX), ("RTX HDR", FRAGMENT))?;
        let input = gl::create_texture(gl)?;
        let output = gl::create_texture(gl)?;
        unsafe {
            for (texture, internal, kind) in [
                (input, glow::RGBA8, glow::UNSIGNED_BYTE),
                (output, glow::RGB10_A2, glow::UNSIGNED_INT_2_10_10_10_REV),
            ] {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    internal as i32,
                    size.0,
                    size.1,
                    0,
                    glow::RGBA,
                    kind,
                    PixelUnpackData::Slice(None),
                );
            }
            let framebuffer = gl.create_framebuffer().ok()?;
            let buffer = gl.create_buffer().ok()?;
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(buffer));
            gl.buffer_data_size(
                glow::PIXEL_UNPACK_BUFFER,
                size.0 * size.1 * 4,
                glow::STREAM_DRAW,
            );
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            Some(Self {
                context: context.clone(),
                size,
                textures: [input, output],
                framebuffer,
                program,
                buffer,
                resources: [
                    Resource::register_texture(primary, input)?,
                    Resource::register_written_buffer(primary, buffer)?,
                ],
                effect,
            })
        }
    }

    /// Converts to PQ, without the effect if that's not enabled. `gamma` is applied before it.
    pub fn convert(
        &mut self,
        stream: &Stream,
        source: NativeTexture,
        gamma: NativeTexture,
        is_enabled: bool,
        settings: &Settings,
    ) -> Option<NativeTexture> {
        let gl = &self.context.gl;
        let (width, height) = self.size;
        let [input, output] = self.textures;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.framebuffer));
            let target = if is_enabled { input } else { output };
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target),
                0,
            );
            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                error!("RTX HDR: incomplete preprocessing framebuffer");
                return None;
            }
            gl.use_program(Some(self.program));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(gamma));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(source));
            let find = |name| gl.get_uniform_location(self.program, name);
            gl.uniform_1_i32(find("source_image").as_ref(), 0);
            gl.uniform_1_i32(find("sdr_lut").as_ref(), 1);
            gl.uniform_1_i32(find("fallback").as_ref(), i32::from(!is_enabled));
            gl.uniform_1_f32(find("white_nits").as_ref(), settings.sdr_white_nits);
            // It would change the picture between draws of the same image
            gl.disable(glow::DITHER);
            gl.disable(glow::BLEND);
            gl.viewport(0, 0, width, height);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.flush();
        }
        if is_enabled {
            let [before, after] = &self.resources;
            let mapping = Mapping::new(stream, [before, after])?;
            let (pointer, size) = mapping.get_pointer(1)?;
            if size < width as usize * height as usize * 4 {
                error!("RTX HDR: output buffer is too small");
                return None;
            }
            let mut copy = CudaCopy::new();
            copy.source_type = CUDA_MEMORY_ARRAY;
            copy.source_array = mapping.get_array(0)?;
            self.effect.convert(copy, pointer, settings.tuning)?;
            mapping.unmap()?;
            unsafe {
                gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(self.buffer));
                gl.bind_texture(glow::TEXTURE_2D, Some(output));
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    width,
                    height,
                    glow::RGBA,
                    glow::UNSIGNED_INT_2_10_10_10_REV,
                    PixelUnpackData::BufferOffset(0),
                );
                gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            }
        }
        if unsafe { gl.get_error() } != glow::NO_ERROR {
            error!("RTX HDR: OpenGL conversion failed");
            return None;
        }
        Some(output)
    }
}

const VERTEX: &str = "#version 300 es
precision highp float;
out vec2 uv;
void main() {
  vec2 p=vec2(float(gl_VertexID >> 1), float(gl_VertexID & 1));
  gl_Position=vec4(p*4.0-1.0,0.0,1.0); uv=p*2.0;
}";

const FRAGMENT: &str = "#version 300 es
precision highp float;
uniform sampler2D source_image;
uniform sampler2D sdr_lut;
uniform bool fallback;
uniform float white_nits;
in vec2 uv;
out vec4 pixel;
float lookup(float x,int channel) {
  int n=textureSize(sdr_lut,0).x;
  float p=clamp(x,0.0,1.0)*float(n-1);
  int a=int(floor(p));
  return mix(texelFetch(sdr_lut,ivec2(a,0),0)[channel],
    texelFetch(sdr_lut,ivec2(min(a+1,n-1),0),0)[channel],fract(p));
}
void main() {
  vec3 c=texture(source_image,uv).rgb;
  c=vec3(lookup(c.r,0),lookup(c.g,1),lookup(c.b,2));
  if(fallback) {
    c=mix(c/12.92,pow((c+0.055)/1.055,vec3(2.4)),greaterThan(c,vec3(0.04045)));
    c=mat3(0.627404,0.069097,0.016391, 0.329283,0.919540,0.088013, 0.043313,0.011362,0.895595)*c;
    vec3 p=pow(max(c,vec3(0.0))*white_nits/10000.0,vec3(2610.0/16384.0));
    c=pow((3424.0/4096.0+(2413.0/128.0)*p)/(1.0+(2392.0/128.0)*p),vec3(2523.0/32.0));
  }
  pixel=vec4(c,1.0);
}";
