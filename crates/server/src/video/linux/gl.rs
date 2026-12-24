//! Scaling and converting captured images with OpenGL

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use glow::{HasContext, NativeFramebuffer, NativeProgram, NativeTexture, PixelUnpackData};
use log::{debug, error, info, warn};

use super::dmabuf::{self, Mapping};
use super::egl::{self, Context, Image};
use super::snapshot::Snapshot;
use super::{Content, LinuxImage};
use crate::linux_capture::{Cursor, GammaLut, Surface};
use crate::video::backend::Image as CapturedImage;

/// A picture of a capture as a texture
pub struct SourceTexture {
    context: Arc<Context>,
    texture: NativeTexture,
    size: (i32, i32),
    image: Option<Image>,
}

impl SourceTexture {
    fn new(context: &Arc<Context>, size: (i32, i32)) -> Option<Self> {
        Some(Self {
            context: context.clone(),
            texture: create_texture(&context.gl)?,
            size,
            image: None,
        })
    }

    pub fn new_black(context: &Arc<Context>, size: (i32, i32)) -> Option<Self> {
        let source = Self::new(context, size)?;
        let gl = &context.gl;
        unsafe {
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, size.0, size.1);
            gl.bind_texture(glow::TEXTURE_2D, None);
            let framebuffer = create_framebuffer(gl, Some(source.texture))?;
            gl.clear_buffer_f32_slice(glow::COLOR, 0, &[0.0; 4]);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.delete_framebuffer(framebuffer);
        }
        context.log_errors("a black image");
        Some(source)
    }

    pub fn import(context: &Arc<Context>, surface: &Surface) -> Option<Self> {
        let size = (surface.width as i32, surface.height as i32);
        let Some(image) = context.get_display().import(surface) else {
            error!(
                "Couldn't import RGB Image: {} (source DMA-BUF {})",
                egl::get_error(),
                dmabuf::describe(surface)
            );
            return None;
        };
        let gl = &context.gl;
        context.clear_errors();
        // Leaves its texture bound
        let mut source = Self::new(context, size)?;
        let is_attached = context.attach_image(glow::TEXTURE_2D, &image);
        let error = unsafe { gl.get_error() };
        unsafe { gl.bind_texture(glow::TEXTURE_2D, None) };
        if !is_attached {
            return None;
        }
        if error != glow::NO_ERROR {
            static HAS_WARNED: AtomicBool = AtomicBool::new(false);
            if !HAS_WARNED.swap(true, Ordering::Relaxed) {
                warn!(
                    "GL rejected imported RGB DMA-BUF texture (fourcc={:#x}, error={error:#06x}, modifier={:#x}).",
                    surface.fourcc, surface.modifier
                );
            }
            return None;
        }
        source.image = Some(image);
        Some(source)
    }

    /// Copies the pixels of a linear surface through the CPU
    fn upload(context: &Arc<Context>, surface: &Surface) -> Option<Self> {
        if surface.requires_direct_import {
            static HAS_WARNED: AtomicBool = AtomicBool::new(false);
            if !HAS_WARNED.swap(true, Ordering::Relaxed) {
                warn!(
                    "Managed Vibeshine framebuffer could not use GPU import or copy (fourcc={:#x}, modifier={:#x}); using the linear CPU upload fallback.",
                    surface.fourcc, surface.modifier
                );
            }
        }
        // The formats that end with alpha have it in the low byte
        let (internal, external, kind) = match &surface.fourcc.to_le_bytes() {
            b"AR24" | b"XR24" => (glow::RGBA8, glow::BGRA, glow::UNSIGNED_BYTE),
            b"AB24" | b"XB24" => (glow::RGBA8, glow::RGBA, glow::UNSIGNED_BYTE),
            b"RA24" => (glow::RGBA8, glow::RGBA, UNSIGNED_INT_8_8_8_8),
            b"BA24" => (glow::RGBA8, glow::BGRA, UNSIGNED_INT_8_8_8_8),
            b"AR30" | b"XR30" => (
                glow::RGB10_A2,
                glow::BGRA,
                glow::UNSIGNED_INT_2_10_10_10_REV,
            ),
            b"AB30" | b"XB30" => (
                glow::RGB10_A2,
                glow::RGBA,
                glow::UNSIGNED_INT_2_10_10_10_REV,
            ),
            _ => {
                error!(
                    "CPU DMA-BUF upload does not support fourcc {:#x}",
                    surface.fourcc
                );
                return None;
            }
        };
        let pitch = surface.planes[0].pitch;
        if !pitch.is_multiple_of(4) {
            return None;
        }
        let mapping = Mapping::new(surface)
            .inspect_err(|e| error!("Couldn't map RGB DMA-BUF for CPU upload: {e}"))
            .ok()?;
        let size = (surface.width as i32, surface.height as i32);
        let source = Self::new(context, size)?;
        let gl = &context.gl;
        context.clear_errors();
        unsafe { gl.tex_storage_2d(glow::TEXTURE_2D, 1, internal, size.0, size.1) };
        let read = mapping.read(|pixels| {
            upload_pixels(gl, size, (pitch / 4) as i32, (external, kind), pixels);
        });
        let error = unsafe { gl.get_error() };
        unsafe { gl.bind_texture(glow::TEXTURE_2D, None) };
        read.inspect_err(|e| error!("CPU DMA-BUF texture upload failed: {e}"))
            .ok()?;
        if error != glow::NO_ERROR {
            error!("CPU DMA-BUF texture upload failed: {error:#06x}");
            return None;
        }
        static HAS_WARNED: AtomicBool = AtomicBool::new(false);
        if !HAS_WARNED.swap(true, Ordering::Relaxed) {
            warn!("Using CPU DMA-BUF upload fallback for cross-device KMS capture.");
        }
        Some(source)
    }

    /// Copies a part of it to memory as packed BGRA
    pub fn read(&self, offset: (i32, i32), size: (i32, i32), pixels: &mut Vec<u8>) -> Option<()> {
        type GetTextureSubImage = unsafe extern "system" fn(
            texture: u32,
            level: i32,
            x: i32,
            y: i32,
            z: i32,
            width: i32,
            height: i32,
            depth: i32,
            format: u32,
            kind: u32,
            size: i32,
            pixels: *mut c_void,
        );
        let Some(get_texture_sub_image) =
            (unsafe { egl::load_function::<GetTextureSubImage>("glGetTextureSubImage") })
        else {
            error!("glGetTextureSubImage is not available");
            return None;
        };
        let gl = &self.context.gl;
        pixels.resize(size.0 as usize * size.1 as usize * 4, 0);
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            // Don't remove these lines, see https://github.com/LizardByte/Sunshine/issues/453
            let [width, height] = [glow::TEXTURE_WIDTH, glow::TEXTURE_HEIGHT]
                .map(|name| gl.get_tex_level_parameter_i32(glow::TEXTURE_2D, 0, name));
            debug!("width and height: w {width} h {height}");
            get_texture_sub_image(
                self.texture.0.get(),
                0,
                offset.0,
                offset.1,
                0,
                size.0,
                size.1,
                1,
                glow::BGRA,
                glow::UNSIGNED_BYTE,
                pixels.len() as i32,
                pixels.as_mut_ptr().cast(),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        self.context.log_errors("reading an image");
        Some(())
    }
}

impl Drop for SourceTexture {
    fn drop(&mut self) {
        unsafe { self.context.gl.delete_texture(self.texture) };
    }
}

const UNSIGNED_INT_8_8_8_8: u32 = 0x8035;

/// Into the bound texture
fn upload_pixels(
    gl: &glow::Context,
    (width, height): (i32, i32),
    row_length: i32,
    (format, kind): (u32, u32),
    pixels: &[u8],
) {
    unsafe {
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row_length);
        gl.tex_sub_image_2d(
            glow::TEXTURE_2D,
            0,
            0,
            0,
            width,
            height,
            format,
            kind,
            PixelUnpackData::Slice(Some(pixels)),
        );
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
    }
}

pub fn create_texture(gl: &glow::Context) -> Option<NativeTexture> {
    unsafe {
        let texture = gl
            .create_texture()
            .inspect_err(|e| error!("GL: couldn't create a texture: {e}"))
            .ok()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        for (name, value) in [
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
        }
        Some(texture)
    }
}

/// Leaves it bound
fn create_framebuffer(
    gl: &glow::Context,
    texture: Option<NativeTexture>,
) -> Option<NativeFramebuffer> {
    unsafe {
        let framebuffer = gl
            .create_framebuffer()
            .inspect_err(|e| error!("GL: couldn't create a framebuffer: {e}"))
            .ok()?;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
        if texture.is_some() {
            gl.framebuffer_texture(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, texture, 0);
        }
        gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
        Some(framebuffer)
    }
}

/// Makes textures of surfaces, in the way that worked first
#[derive(Default)]
pub struct Importer {
    snapshot: Snapshot,
    has_logged_snapshot: bool,
    has_logged_direct: bool,
}

impl Importer {
    /// The previous texture may no longer be read after this
    pub fn import(&mut self, context: &Arc<Context>, surface: &Surface) -> Option<SourceTexture> {
        if let Some(source) = SourceTexture::import(context, surface) {
            if surface.requires_direct_import && !self.has_logged_direct {
                info!("Using direct KMS framebuffer DMA-BUF import");
                self.has_logged_direct = true;
            }
            return Some(source);
        }
        if self.snapshot.has_output() {
            unsafe { context.gl.finish() };
        }
        let mut imported = None;
        (self.snapshot).copy(context.get_display(), surface, &mut |copy| {
            imported = SourceTexture::import(context, copy);
            imported.is_some()
        });
        if imported.is_some() {
            if !self.has_logged_snapshot {
                info!("Using GPU DMA-BUF snapshot fallback for capture");
                self.has_logged_snapshot = true;
            }
            return imported;
        }
        if !context.is_current() || !dmabuf::has_linear_layout(surface) {
            return None;
        }
        SourceTexture::upload(context, surface)
    }
}

/// Loads captured images into a [`Scaler`], with the context current
pub struct Loader {
    importer: Importer,
    source: Option<(u64, SourceTexture)>,
    black: Option<SourceTexture>,
    offset: (i32, i32),
}

impl Loader {
    /// `offset` is where the picture is in surfaces
    pub fn new(offset: (i32, i32)) -> Self {
        Self {
            importer: Importer::default(),
            source: None,
            black: None,
            offset,
        }
    }

    /// Has to be called before dropping this, which doesn't have the context
    pub fn clear(&mut self) {
        self.source = None;
        self.black = None;
    }

    pub fn load(
        &mut self,
        context: &Arc<Context>,
        scaler: &mut Scaler,
        image: &dyn CapturedImage,
    ) -> Option<()> {
        let image: &dyn std::any::Any = image;
        match &image.downcast_ref::<LinuxImage>()?.content {
            Content::Empty => {
                if self.black.is_none() {
                    self.black = SourceTexture::new_black(context, scaler.in_size);
                }
                scaler.load(self.black.as_ref()?, (0, 0), None);
            }
            Content::Memory { data, row_pitch } => {
                let (width, height) = (scaler.in_size.0 as usize, scaler.in_size.1 as usize);
                if *row_pitch < width * 4 || data.len() < row_pitch * (height - 1) + width * 4 {
                    error!("The captured image is smaller than the display");
                    return None;
                }
                scaler.load_pixels(data, *row_pitch);
            }
            Content::Surface(content) => {
                if self.source.as_ref().map(|source| source.0) != Some(content.token) {
                    let source = self.importer.import(context, &content.surface)?;
                    self.source = Some((content.token, source));
                }
                let (_, source) = self.source.as_ref()?;
                scaler.load(source, self.offset, content.cursor.as_ref());
            }
            Content::Cuda(_) => {
                error!("CUDA textures can't be loaded with OpenGL");
                return None;
            }
        }
        Some(())
    }
}

/// The two planes of an NV12 or P010 image, the second at half the size
pub struct Target {
    framebuffers: [NativeFramebuffer; 2],
    textures: [NativeTexture; 2],
    _images: Option<[Image; 2]>,
}

impl Target {
    /// Of planes of 8 or 16 bits
    pub fn new(context: &Context, (width, height): (i32, i32), depth: i32) -> Option<Self> {
        let gl = &context.gl;
        let formats = match depth {
            ..=8 => [glow::R8, glow::RG8],
            9..=16 => [glow::R16, glow::RG16],
            _ => {
                error!("Unsupported target color depth: {depth}");
                return None;
            }
        };
        let textures = [create_texture(gl)?, create_texture(gl)?];
        for (id, (texture, format)) in textures.into_iter().zip(formats).enumerate() {
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_storage_2d(glow::TEXTURE_2D, 1, format, width >> id, height >> id);
            }
        }
        Self::from_textures(context, textures, None)
    }

    /// Of the surfaces of the planes
    pub fn import(context: &Context, planes: &[Surface; 2]) -> Option<Self> {
        let gl = &context.gl;
        let [y, uv] = planes
            .each_ref()
            .map(|plane| context.get_display().import(plane));
        let (Some(y), Some(uv)) = (y, uv) else {
            error!("Couldn't import YUV target: {}", egl::get_error());
            return None;
        };
        let images = [y, uv];
        let textures = [create_texture(gl)?, create_texture(gl)?];
        for (texture, image) in textures.into_iter().zip(&images) {
            unsafe { gl.bind_texture(glow::TEXTURE_2D, Some(texture)) };
            if !context.attach_image(glow::TEXTURE_2D, image) {
                return None;
            }
        }
        Self::from_textures(context, textures, Some(images))
    }

    fn from_textures(
        context: &Context,
        textures: [NativeTexture; 2],
        images: Option<[Image; 2]>,
    ) -> Option<Self> {
        let gl = &context.gl;
        let create = |texture, black| {
            let framebuffer = create_framebuffer(gl, Some(texture))?;
            unsafe { gl.clear_buffer_f32_slice(glow::COLOR, 0, &[black; 4]) };
            Some(framebuffer)
        };
        let framebuffers = [create(textures[0], 0.0)?, create(textures[1], 0.5)?];
        unsafe { gl.bind_framebuffer(glow::FRAMEBUFFER, None) };
        context.log_errors("a target");
        Some(Self {
            framebuffers,
            textures,
            _images: images,
        })
    }

    pub fn get_textures(&self) -> [NativeTexture; 2] {
        self.textures
    }
}

/// Converts pictures to the planes of a [`Target`]. It uses the first two texture units.
pub struct Scaler {
    context: Arc<Context>,
    y_program: NativeProgram,
    uv_program: NativeProgram,
    cursor_program: NativeProgram,
    in_size: (i32, i32),
    /// Where the picture is in the target
    viewport: [i32; 4],
    /// The part of the picture that is encoded, with the cursor
    picture: NativeTexture,
    picture_framebuffer: NativeFramebuffer,
    copy_framebuffer: NativeFramebuffer,
    cursor: NativeTexture,
    cursor_serial: Option<u64>,
    lut: NativeTexture,
    lut_serial: Option<u64>,
    /// What is converted
    loaded: NativeTexture,
}

fn compile(gl: &glow::Context, kind: u32, name: &str, source: &str) -> Option<glow::NativeShader> {
    unsafe {
        let shader = gl
            .create_shader(kind)
            .inspect_err(|e| error!("{name}: {e}"))
            .ok()?;
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            error!("{name}: {}", gl.get_shader_info_log(shader));
            return None;
        }
        Some(shader)
    }
}

pub fn link(
    gl: &glow::Context,
    vertex: (&str, &str),
    fragment: (&str, &str),
) -> Option<NativeProgram> {
    unsafe {
        let shaders = [
            compile(gl, glow::VERTEX_SHADER, vertex.0, vertex.1)?,
            compile(gl, glow::FRAGMENT_SHADER, fragment.0, fragment.1)?,
        ];
        let program = gl
            .create_program()
            .inspect_err(|e| error!("GL linker: {e}"))
            .ok()?;
        for shader in shaders {
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        for shader in shaders {
            gl.detach_shader(program, shader);
            gl.delete_shader(shader);
        }
        if !gl.get_program_link_status(program) {
            error!("GL linker: {}", gl.get_program_info_log(program));
            return None;
        }
        Some(program)
    }
}

macro_rules! shader {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!(
                "../../../../../server/src_assets/linux/assets/shaders/opengl/",
                $name
            )),
        )
    };
}

/// Where a picture is centered in a frame that keeps its aspect ratio, and its scale
pub fn fit(in_size: (i32, i32), out_size: (i32, i32)) -> ([i32; 4], f32) {
    let scale = (out_size.0 as f32 / in_size.0 as f32).min(out_size.1 as f32 / in_size.1 as f32);
    let size = (in_size.0 as f32 * scale, in_size.1 as f32 * scale);
    let offset = (
        (out_size.0 as f32 - size.0) / 2.0,
        (out_size.1 as f32 - size.1) / 2.0,
    );
    let viewport = [offset.0, offset.1, size.0, size.1].map(|value| value as i32);
    (viewport, scale)
}

impl Scaler {
    /// `depth` is that of the target's colors
    pub fn new(
        context: &Arc<Context>,
        in_size: (i32, i32),
        out_size: (i32, i32),
        depth: i32,
        color: &[[f32; 4]; 3],
    ) -> Option<Self> {
        let gl = &context.gl;
        let format = match depth {
            8 => glow::RGBA8,
            10 => glow::RGB10_A2,
            12 => glow::RGBA12,
            16 => glow::RGBA16,
            _ => {
                error!("Unsupported color depth for EGL frame: {depth}");
                return None;
            }
        };
        let picture = create_texture(gl)?;
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(picture));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, format, in_size.0, in_size.1);
        }
        let cursor = create_texture(gl)?;
        let (viewport, _) = fit(in_size, out_size);

        let scene = shader!("Scene.vert");
        let cursor_program = link(gl, scene, shader!("Scene.frag"))?;
        let uv_program = link(gl, shader!("ConvertUV.vert"), shader!("ConvertUV.frag"))?;
        let y_program = link(gl, scene, shader!("ConvertY.frag"))?;
        let get_location = |program, name| {
            let location = unsafe { gl.get_uniform_location(program, name) };
            if location.is_none() {
                error!("Couldn't find uniform [{name}]");
            }
            location
        };
        unsafe {
            let location = get_location(uv_program, "width_i")?;
            gl.use_program(Some(uv_program));
            gl.uniform_1_f32(Some(&location), 1.0 / viewport[2] as f32);
            for program in [y_program, uv_program] {
                let image = get_location(program, "image")?;
                let lut = get_location(program, "output_lut")?;
                gl.use_program(Some(program));
                gl.uniform_1_i32(Some(&image), 0);
                gl.uniform_1_i32(Some(&lut), 1);
            }
        }
        set_color(gl, [y_program, uv_program], color)?;

        let picture_framebuffer = create_framebuffer(gl, Some(picture))?;
        let copy_framebuffer = create_framebuffer(gl, None)?;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
        }
        let mut scaler = Self {
            context: context.clone(),
            y_program,
            uv_program,
            cursor_program,
            in_size,
            viewport,
            picture,
            picture_framebuffer,
            copy_framebuffer,
            cursor,
            cursor_serial: None,
            lut: create_texture(gl)?,
            lut_serial: None,
            loaded: picture,
        };
        scaler.set_gamma(&GammaLut::default());
        context.log_errors("a scaler");
        Some(scaler)
    }

    /// Loads BGRA pixels
    pub fn load_pixels(&mut self, pixels: &[u8], row_pitch: usize) {
        let gl = &self.context.gl;
        self.loaded = self.picture;
        unsafe { gl.bind_texture(glow::TEXTURE_2D, Some(self.picture)) };
        let format = (glow::BGRA, glow::UNSIGNED_BYTE);
        upload_pixels(gl, self.in_size, (row_pitch / 4) as i32, format, pixels);
    }

    /// Loads the part of the source at `offset`, and blends the cursor
    pub fn load(&mut self, source: &SourceTexture, offset: (i32, i32), cursor: Option<&Cursor>) {
        let gl = &self.context.gl;
        let (width, height) = self.in_size;
        let is_part = offset != (0, 0) || source.size != self.in_size;
        unsafe {
            if is_part {
                self.loaded = self.picture;
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.copy_framebuffer));
                gl.framebuffer_texture(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    Some(source.texture),
                    0,
                );
                gl.read_buffer(glow::COLOR_ATTACHMENT0);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.picture));
                let (x, y) = offset;
                gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, x, y, width, height);
            } else {
                self.loaded = source.texture;
            }
            let Some(cursor) = cursor else {
                return;
            };

            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.picture_framebuffer));
            gl.use_program(Some(self.cursor_program));
            if !is_part {
                gl.bind_texture(glow::TEXTURE_2D, Some(source.texture));
                gl.viewport(0, 0, width, height);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
                self.loaded = self.picture;
            }
            gl.bind_texture(glow::TEXTURE_2D, Some(self.cursor));
            if self.cursor_serial != Some(cursor.serial) {
                self.cursor_serial = Some(cursor.serial);
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    cursor.source_width as i32,
                    cursor.source_height as i32,
                    0,
                    glow::BGRA,
                    glow::UNSIGNED_BYTE,
                    PixelUnpackData::Slice(Some(&cursor.pixels)),
                );
            }
            gl.enable(glow::BLEND);
            gl.viewport(
                cursor.x,
                cursor.y,
                cursor.width as i32,
                cursor.height as i32,
            );
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.disable(glow::BLEND);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
    }

    /// The ramps the display would apply to the picture
    pub fn set_gamma(&mut self, gamma: &GammaLut) {
        if self.lut_serial == Some(gamma.serial) {
            return;
        }
        let entries = match gamma.entries.as_slice() {
            entries @ [_, _, ..] => entries,
            _ => &[[0; 3], [u16::MAX; 3]],
        };
        let pixels: Vec<u8> = (entries.as_flattened().iter())
            .flat_map(|value| value.to_ne_bytes())
            .collect();
        let gl = &self.context.gl;
        unsafe {
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.lut));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGB16 as i32,
                entries.len() as i32,
                1,
                0,
                glow::RGB,
                glow::UNSIGNED_SHORT,
                PixelUnpackData::Slice(Some(&pixels)),
            );
            gl.active_texture(glow::TEXTURE0);
        }
        self.lut_serial = Some(gamma.serial);
    }

    /// The loaded picture and the ramps not applied to it yet
    pub fn get_loaded(&self) -> (NativeTexture, NativeTexture) {
        (self.loaded, self.lut)
    }

    /// Replaces the loaded picture by a processed one of the same size
    pub fn set_loaded(&mut self, texture: NativeTexture) {
        self.loaded = texture;
    }

    pub fn convert(&self, target: &Target) {
        let gl = &self.context.gl;
        unsafe {
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.lut));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.loaded));
            let passes = [self.y_program, self.uv_program];
            for (id, (program, framebuffer)) in
                passes.into_iter().zip(target.framebuffers).enumerate()
            {
                let [x, y, width, height] = self.viewport.map(|value| value / (id as i32 + 1));
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                gl.use_program(Some(program));
                gl.viewport(x, y, width, height);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.flush();
        }
    }
}

/// Fills the uniform block of both programs, whose layout is the same
fn set_color(
    gl: &glow::Context,
    programs: [NativeProgram; 2],
    color: &[[f32; 4]; 3],
) -> Option<()> {
    let block = "ColorMatrix";
    let [y, u, v] = color;
    let members: [(&str, &[f32]); 5] = [
        ("color_vec_y", y),
        ("color_vec_u", u),
        ("color_vec_v", v),
        ("range_y", &[1.0, 0.0]),
        ("range_uv", &[1.0, 0.0]),
    ];
    let program = programs[0];
    unsafe {
        let Some(index) = gl.get_uniform_block_index(program, block) else {
            error!("Couldn't find index of [{block}]");
            return None;
        };
        let size = gl.get_active_uniform_block_parameter_i32(
            program,
            index,
            glow::UNIFORM_BLOCK_DATA_SIZE,
        );
        let names = members.map(|(name, _)| name);
        let indices = gl.get_uniform_indices(program, &names);
        for (name, index) in names.iter().zip(&indices) {
            if index.is_none() {
                error!("Couldn't find [{block}.{name}]");
            }
        }
        let indices = indices.into_iter().collect::<Option<Vec<_>>>()?;
        let offsets = gl.get_active_uniforms_parameter(program, &indices, glow::UNIFORM_OFFSET);
        let mut data = vec![0; size as usize];
        for ((_, values), offset) in members.iter().zip(offsets) {
            for (value, bytes) in (values.iter()).zip(data[offset as usize..].chunks_exact_mut(4)) {
                bytes.copy_from_slice(&value.to_ne_bytes());
            }
        }
        let buffer = gl.create_buffer().ok()?;
        gl.bind_buffer(glow::UNIFORM_BUFFER, Some(buffer));
        gl.buffer_data_u8_slice(glow::UNIFORM_BUFFER, &data, glow::STATIC_DRAW);
        gl.bind_buffer_base(glow::UNIFORM_BUFFER, 0, Some(buffer));
        for program in programs {
            let index = gl.get_uniform_block_index(program, block)?;
            gl.uniform_block_binding(program, index, 0);
        }
    }
    Some(())
}
