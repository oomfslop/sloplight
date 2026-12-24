//! Copies DMA-BUFs that can't be ordinary textures into ones that can

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, slice};

use gbm::{BufferObject, BufferObjectFlags, Format};
use glow::{HasContext, NativeFramebuffer, NativeProgram, NativeTexture};
use log::error;

use super::dmabuf;
use super::egl::{Context, Display, Image};
use super::gl;
use crate::linux_capture::{Plane, Surface};

const RETRY_INTERVAL: Duration = Duration::from_secs(1);

fn is_waiting(retry_at: Option<Instant>) -> bool {
    retry_at.is_some_and(|at| Instant::now() < at)
}

/// Copies with the GPU of a DRM node, opened when it's needed
#[derive(Default)]
pub struct SnapshotDevice {
    snapshot: Snapshot,
    retry_at: Option<Instant>,
    display: Option<Arc<Display>>,
}

impl SnapshotDevice {
    pub fn copy(
        &mut self,
        node: &Path,
        surface: &Surface,
        import: &mut dyn FnMut(&Surface) -> bool,
    ) -> bool {
        if self.display.is_none() {
            if is_waiting(self.retry_at) {
                return false;
            }
            self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            self.display = (fs::File::options().read(true).write(true).open(node))
                .inspect_err(|e| error!("Couldn't open {}: {e}", node.display()))
                .ok()
                .and_then(|node| Display::open_gbm(node.into()));
        }
        match &self.display {
            Some(display) => self.snapshot.copy(display, surface, import),
            None => false,
        }
    }
}

#[derive(Default)]
pub struct Snapshot {
    retry_at: Option<Instant>,
    state: Option<State>,
}

struct State {
    is_nvidia: bool,
    inputs: [Option<Input>; 4],
    next_input: usize,
    output: Option<Output>,
    layout: usize,
    is_accepted: bool,
    /// Size and bits no layout was accepted for
    rejected: Option<([u32; 3], Instant)>,
    copier: Copier,
}

/// The formats and usages an importer may accept, in the order to try
const USAGES: [BufferObjectFlags; 3] = [
    BufferObjectFlags::RENDERING.union(BufferObjectFlags::LINEAR),
    BufferObjectFlags::RENDERING.union(BufferObjectFlags::SCANOUT),
    BufferObjectFlags::RENDERING,
];

/// 0 for formats this can't copy
fn get_depth(fourcc: u32) -> u32 {
    match &fourcc.to_le_bytes() {
        b"XR30" | b"AR30" | b"XB30" | b"AB30" => 10,
        b"XR24" | b"AR24" | b"XB24" | b"AB24" | b"RA24" | b"BA24" => 8,
        _ => 0,
    }
}

impl Snapshot {
    /// Whether the last copy was imported and can still be in use
    pub fn has_output(&self) -> bool {
        self.state.as_ref().is_some_and(|state| state.is_accepted)
    }

    /// Calls `import` with a copy, with what was current before, until it accepts one. The next
    /// call overwrites it.
    pub fn copy(
        &mut self,
        display: &Arc<Display>,
        surface: &Surface,
        import: &mut dyn FnMut(&Surface) -> bool,
    ) -> bool {
        let depth = get_depth(surface.fourcc);
        if display.get_gbm().is_none()
            || depth == 0
            || surface.width == 0
            || surface.height == 0
            || is_waiting(self.retry_at)
            || !dmabuf::wait_for_producer(surface)
        {
            return false;
        }
        if self.state.is_none() {
            self.state = State::new(display);
        }
        let Some(state) = &mut self.state else {
            self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            return false;
        };
        match state.copy(surface, depth, import) {
            Ok(is_imported) => is_imported,
            Err(ContextLost) => {
                self.state = None;
                self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
                false
            }
        }
    }
}

struct ContextLost;

impl State {
    fn new(display: &Arc<Display>) -> Option<Self> {
        Some(Self {
            is_nvidia: display.is_nvidia(),
            inputs: Default::default(),
            next_input: 0,
            output: None,
            layout: 0,
            is_accepted: false,
            rejected: None,
            copier: Copier::new(display)?,
        })
    }

    fn copy(
        &mut self,
        surface: &Surface,
        depth: u32,
        import: &mut dyn FnMut(&Surface) -> bool,
    ) -> Result<bool, ContextLost> {
        let shape = [surface.width, surface.height, depth];
        if let Some((rejected, retry_at)) = self.rejected
            && rejected == shape
            && Instant::now() < retry_at
        {
            return Ok(false);
        }
        let mut temporary = Input::default();
        let input = match self.find_input(surface) {
            Some(id) => self.inputs[id].get_or_insert_default(),
            None => &mut temporary,
        };
        if self.is_nvidia && !input.synchronize(surface) {
            return Ok(false);
        }

        let formats = if depth == 10 {
            [
                Format::Xrgb2101010,
                Format::Argb2101010,
                Format::Xbgr2101010,
                Format::Abgr2101010,
            ]
        } else {
            [
                Format::Xrgb8888,
                Format::Argb8888,
                Format::Xbgr8888,
                Format::Abgr8888,
            ]
        };
        let count = USAGES.len() * formats.len();
        let first = if self.is_accepted { self.layout } else { 0 };
        self.is_accepted = false;
        for layout in (0..count).map(|id| (first + id) % count) {
            let current = self.copier.context.enter().ok_or(ContextLost)?;
            let is_reusable = self
                .output
                .as_ref()
                .is_some_and(|output| output.shape == shape && self.layout == layout);
            if !is_reusable {
                if let Some(output) = self.output.take() {
                    output.delete(&self.copier.context);
                }
                let format = formats[layout % formats.len()];
                let usage = USAGES[layout / formats.len()];
                self.output = Output::new(&self.copier.context, shape, format, usage);
                if self.output.is_none() {
                    self.copier.context.clear_errors();
                }
                self.layout = layout;
            }
            let Some(output) = &self.output else {
                continue;
            };
            if !self.copier.draw(surface, input, output) || !current.leave() {
                return Ok(false);
            }
            if import(&output.surface) {
                self.is_accepted = true;
                self.rejected = None;
                return Ok(true);
            }
        }
        // Trying them all on every frame would be slow
        self.rejected = Some((shape, Instant::now() + RETRY_INTERVAL));
        Ok(false)
    }

    /// The slot of this buffer, None if it can't be told from others
    fn find_input(&mut self, surface: &Surface) -> Option<usize> {
        let [plane, rest @ ..] = &surface.planes;
        if rest.iter().any(|plane| plane.fd.is_some()) {
            return None;
        }
        let fd = plane.fd.as_ref()?;
        let key = InputKey {
            identity: dmabuf::get_identity(fd.as_raw_fd()).filter(|identity| identity.1 != 0)?,
            size: (surface.width, surface.height),
            fourcc: surface.fourcc,
            pitch: plane.pitch,
            offset: plane.offset,
            modifier: surface.modifier,
        };
        let is_known = |input: &Option<Input>| {
            (input.as_ref().and_then(|input| input.pinned.as_ref()))
                .is_some_and(|(pinned, _)| *pinned == key)
        };
        if let Some(id) = self.inputs.iter().position(is_known) {
            return Some(id);
        }
        let pinned = fd.try_clone().ok()?;
        let id = self.next_input;
        self.next_input = (id + 1) % self.inputs.len();
        self.inputs[id] = Some(Input {
            pinned: Some((key, pinned)),
            ..Input::default()
        });
        Some(id)
    }
}

#[derive(PartialEq, Eq)]
struct InputKey {
    identity: (u64, u64),
    size: (u32, u32),
    fourcc: u32,
    pitch: u32,
    offset: u32,
    modifier: u64,
}

#[derive(Default)]
struct Input {
    image: Option<Image>,
    /// The descriptor keeps the identity valid after the producer closes its own
    pinned: Option<(InputKey, OwnedFd)>,
    mapping: Option<dmabuf::Mapping>,
}

/// Whether a DRM driver exported it itself, also if that can't be told
fn is_native_export(fd: &OwnedFd) -> bool {
    let Ok(info) = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())) else {
        return true;
    };
    (info.lines().find_map(|line| line.strip_prefix("exp_name:")))
        .is_none_or(|name| matches!(name.trim(), "" | "drm"))
}

impl Input {
    /// Writes back what the CPU cache has of memory a virtual display rendered to, which an
    /// NVIDIA GPU doesn't snoop
    fn synchronize(&mut self, surface: &Surface) -> bool {
        let [plane, rest @ ..] = &surface.planes;
        let Some(fd) = &plane.fd else {
            return true;
        };
        if !surface.requires_direct_import
            || surface.modifier != 0
            || rest.iter().any(|plane| plane.fd.is_some())
            || !is_native_export(fd)
        {
            return true;
        }
        if self.mapping.is_none() {
            self.mapping = dmabuf::Mapping::new(surface).ok();
        }
        (self.mapping.as_ref()).is_some_and(|mapping| mapping.read(flush_cache) == Ok(true))
    }
}

#[cfg(target_arch = "x86_64")]
fn flush_cache(data: &[u8]) -> bool {
    use std::arch::asm;
    use std::arch::x86_64::{__cpuid, __cpuid_count, _mm_clflush, _mm_mfence, _mm_sfence};

    let stride = ((unsafe { __cpuid(1) }.ebx >> 8 & 0xff) * 8) as usize;
    if stride == 0 {
        return false;
    }
    let has_clflushopt = unsafe { __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & (1 << 23) != 0 };
    let start = data.as_ptr() as usize / stride * stride;
    let lines = (start..data.as_ptr() as usize + data.len()).step_by(stride);
    unsafe {
        if has_clflushopt {
            for line in lines {
                asm!("clflushopt [{}]", in(reg) line, options(nostack, preserves_flags));
            }
            _mm_sfence();
        } else {
            for line in lines {
                _mm_clflush(line as *const u8);
            }
            _mm_mfence();
        }
    }
    true
}

#[cfg(not(target_arch = "x86_64"))]
fn flush_cache(_: &[u8]) -> bool {
    false
}

/// A buffer to render the copy to
struct Output {
    shape: [u32; 3],
    framebuffer: NativeFramebuffer,
    texture: NativeTexture,
    _image: Image,
    _buffer: BufferObject<()>,
    surface: Surface,
}

impl Output {
    /// Its GL objects stay until the end of the context if this fails
    fn new(
        context: &Context,
        shape: [u32; 3],
        format: Format,
        usage: BufferObjectFlags,
    ) -> Option<Self> {
        let [width, height, depth] = shape;
        let buffer = (context.get_display().get_gbm()?)
            .create_buffer_object::<()>(width, height, format, usage)
            .ok()?;
        if buffer.plane_count() != 1 || buffer.stride() == 0 {
            return None;
        }
        let fd = buffer.fd().ok()?;
        // libgbm leaves it out
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        let mut surface = Surface {
            width,
            height,
            fourcc: format as u32,
            modifier: buffer.modifier().into(),
            requires_direct_import: true,
            ..Surface::default()
        };
        surface.planes[0] = Plane {
            fd: Some(fd),
            pitch: buffer.stride(),
            offset: buffer.offset(0),
        };
        let image = context.get_display().import(&surface)?;
        let gl = &context.gl;
        unsafe {
            let texture = gl.create_texture().ok()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            context.attach_image(glow::TEXTURE_2D, &image);
            let framebuffer = gl.create_framebuffer().ok()?;
            let output = Self {
                shape,
                framebuffer,
                texture,
                _image: image,
                _buffer: buffer,
                surface,
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let has_depth = |channel| gl.get_parameter_i32(channel) >= depth as i32;
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE
                || ![glow::RED_BITS, glow::GREEN_BITS, glow::BLUE_BITS]
                    .into_iter()
                    .all(has_depth)
                || gl.get_error() != glow::NO_ERROR
            {
                output.delete(context);
                return None;
            }
            Some(output)
        }
    }

    fn delete(self, context: &Context) {
        unsafe {
            context.gl.delete_framebuffer(self.framebuffer);
            context.gl.delete_texture(self.texture);
        }
    }
}

/// Copies pixels with a shader, as external textures can't be attached to framebuffers
struct Copier {
    program: NativeProgram,
    texture: NativeTexture,
    context: Context,
}

impl Copier {
    fn new(display: &Arc<Display>) -> Option<Self> {
        let context = Context::new_embedded(display)?;
        let current = context.enter()?;
        let gl = &context.gl;
        let extensions = gl.supported_extensions();
        if !["GL_OES_EGL_image", "GL_OES_EGL_image_external"]
            .into_iter()
            .all(|name| extensions.contains(name))
        {
            return None;
        }
        let vertex = "attribute vec2 position; varying vec2 uv;
            void main() { gl_Position = vec4(position * 2.0 - 1.0, 0.0, 1.0); uv = position; }";
        let fragment = "#extension GL_OES_EGL_image_external : require
            precision highp float; varying vec2 uv; uniform highp samplerExternalOES source;
            void main() { gl_FragColor = texture2D(source, uv); }";
        let program = gl::link(gl, ("snapshot vertices", vertex), ("snapshot", fragment))?;
        let corners = [0_f32, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let corners =
            unsafe { slice::from_raw_parts(corners.as_ptr().cast(), size_of_val(&corners)) };
        let texture = unsafe {
            let position = gl.get_attrib_location(program, "position")?;
            let source = gl.get_uniform_location(program, "source")?;
            gl.use_program(Some(program));
            gl.uniform_1_i32(Some(&source), 0);
            gl.disable(glow::DITHER);
            let buffer = gl.create_buffer().ok()?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, corners, glow::STATIC_DRAW);
            gl.vertex_attrib_pointer_f32(position, 2, glow::FLOAT, false, 0, 0);
            gl.enable_vertex_attrib_array(position);
            gl.create_texture().ok()?
        };
        if unsafe { gl.get_error() } != glow::NO_ERROR {
            return None;
        }
        drop(current);
        Some(Self {
            program,
            texture,
            context,
        })
    }

    fn draw(&self, surface: &Surface, input: &mut Input, output: &Output) -> bool {
        const TEXTURE_EXTERNAL: u32 = 0x8d65;
        if input.image.is_none() {
            input.image = self.context.get_display().import(surface);
        }
        let Some(image) = &input.image else {
            return false;
        };
        let gl = &self.context.gl;
        unsafe {
            // Attached for every frame, so that the driver sees new pixels
            gl.bind_texture(TEXTURE_EXTERNAL, Some(self.texture));
            for (name, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(TEXTURE_EXTERNAL, name, value as i32);
            }
            self.context.attach_image(TEXTURE_EXTERNAL, image);
            if gl.get_error() != glow::NO_ERROR {
                return false;
            }
            gl.use_program(Some(self.program));
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(output.framebuffer));
            gl.viewport(0, 0, surface.width as i32, surface.height as i32);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            // Other APIs don't wait for it
            gl.finish();
            gl.get_error() == glow::NO_ERROR
        }
    }
}
