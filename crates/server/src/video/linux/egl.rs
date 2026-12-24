//! OpenGL contexts without a window, on the GPU of a DRM node or a compositor

use std::ffi::{CStr, c_void};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, LazyLock};
use std::{mem, ptr};

use gbm::AsRaw;
use glow::HasContext;
use khronos_egl as egl;
use log::{debug, error, info, warn};

use super::dmabuf::{self, IMPLICIT_MODIFIER};
use crate::linux_capture::Surface;
use crate::linux_capture::capability::{Capability, RaiseError, Raised};

type Api = egl::DynamicInstance<egl::EGL1_5>;

static EGL: LazyLock<Option<Api>> = LazyLock::new(|| {
    unsafe { Api::load_required() }
        .inspect_err(|e| error!("Failed to load EGL library symbols: {e}"))
        .ok()
});

pub fn get_api() -> Option<&'static Api> {
    EGL.as_ref()
}

/// The code of the last EGL error of this thread
pub fn get_error() -> String {
    let error = get_api().and_then(|egl| egl.get_error());
    format!(
        "{:#06x}",
        error.map_or(egl::SUCCESS, |error| error.native())
    )
}

/// # Safety
/// `F` is the function pointer type of that function.
pub unsafe fn load_function<F>(name: &str) -> Option<F> {
    let function = get_api()?.get_proc_address(name)?;
    const { assert!(size_of::<F>() == size_of::<extern "system" fn()>()) };
    Some(unsafe { mem::transmute_copy(&function) })
}

type CreateImage = unsafe extern "system" fn(
    egl::EGLDisplay,
    egl::EGLContext,
    egl::Enum,
    egl::EGLClientBuffer,
    *const egl::Attrib,
) -> egl::EGLImage;

/// An EGL display with what it is made from
pub struct Display {
    egl: &'static Api,
    raw: egl::Display,
    create_image: CreateImage,
    gbm: Option<gbm::Device<OwnedFd>>,
}

unsafe impl Send for Display {}
unsafe impl Sync for Display {}

impl Display {
    pub fn open_gbm(node: OwnedFd) -> Option<Arc<Self>> {
        let gbm = gbm::Device::new(node)
            .inspect_err(|e| error!("Couldn't create GBM device: [{e}]"))
            .ok()?;
        const PLATFORM_GBM: egl::Enum = 0x31d7;
        let native = gbm.as_raw() as *mut c_void;
        unsafe { Self::open(PLATFORM_GBM, native, Some(gbm)) }
    }

    /// # Safety
    /// The Wayland display must outlive this.
    pub unsafe fn open_wayland(display: *mut c_void) -> Option<Arc<Self>> {
        const PLATFORM_WAYLAND: egl::Enum = 0x31d8;
        unsafe { Self::open(PLATFORM_WAYLAND, display, None) }
    }

    unsafe fn open(
        platform: egl::Enum,
        native: *mut c_void,
        gbm: Option<gbm::Device<OwnedFd>>,
    ) -> Option<Arc<Self>> {
        let egl = get_api()?;
        let raw = unsafe { egl.get_platform_display(platform, native, &[egl::ATTRIB_NONE]) }
            .inspect_err(|e| error!("Couldn't open EGL display: [{e}]"))
            .ok()?;
        egl.initialize(raw)
            .inspect_err(|e| error!("Couldn't initialize EGL display: [{e}]"))
            .ok()?;
        let Some(create_image) = (unsafe { load_function("eglCreateImage") }) else {
            error!("Failed to load EGL library symbols: eglCreateImage");
            let _ = egl.terminate(raw);
            return None;
        };
        let display = Self {
            egl,
            raw,
            create_image,
            gbm,
        };
        let query = |name| display.query(name).unwrap_or_default();
        debug!(
            "EGL: [{}]: version [{}]",
            query(egl::VENDOR),
            query(egl::VERSION)
        );
        debug!("API's supported: [{}]", query(egl::CLIENT_APIS));
        for extension in [
            "EGL_KHR_create_context",
            "EGL_KHR_surfaceless_context",
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
        ] {
            if !display.has_extension(extension) {
                error!("Missing extension: [{extension}]");
                return None;
            }
        }
        Some(Arc::new(display))
    }

    fn query(&self, name: egl::Int) -> Option<String> {
        let value = self.egl.query_string(Some(self.raw), name).ok()?;
        Some(value.to_string_lossy().into_owned())
    }

    pub fn has_extension(&self, name: &str) -> bool {
        self.query(egl::EXTENSIONS)
            .is_some_and(|extensions| extensions.split(' ').any(|extension| extension == name))
    }

    pub fn is_nvidia(&self) -> bool {
        self.query(egl::VENDOR)
            .is_some_and(|vendor| vendor.contains("NVIDIA"))
    }

    /// None for a display of a compositor
    pub fn get_gbm(&self) -> Option<&gbm::Device<OwnedFd>> {
        self.gbm.as_ref()
    }

    /// Which modifiers these formats can be imported with, without those that can't be at all
    pub fn get_dmabuf_modifiers(&self, fourccs: &[u32]) -> Vec<(u32, Vec<u64>)> {
        type QueryFormats = unsafe extern "system" fn(
            egl::EGLDisplay,
            egl::Int,
            *mut egl::Int,
            *mut egl::Int,
        ) -> egl::Boolean;
        type QueryModifiers = unsafe extern "system" fn(
            egl::EGLDisplay,
            egl::Int,
            egl::Int,
            *mut u64,
            *mut egl::Boolean,
            *mut egl::Int,
        ) -> egl::Boolean;
        let (Some(query_formats), Some(query_modifiers)) = (unsafe {
            (
                load_function::<QueryFormats>("eglQueryDmaBufFormatsEXT"),
                load_function::<QueryModifiers>("eglQueryDmaBufModifiersEXT"),
            )
        }) else {
            return Vec::new();
        };
        let display = self.raw.as_ptr();
        let mut count = 0;
        unsafe { query_formats(display, 0, ptr::null_mut(), &mut count) };
        let mut formats = vec![0; count.max(0) as usize];
        unsafe { query_formats(display, count, formats.as_mut_ptr(), &mut count) };
        (fourccs.iter())
            .filter(|fourcc| formats.contains(&(**fourcc as egl::Int)))
            .map(|&fourcc| {
                let format = fourcc as egl::Int;
                let mut count = 0;
                unsafe {
                    query_modifiers(
                        display,
                        format,
                        0,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        &mut count,
                    );
                }
                let mut modifiers = vec![0; count.max(0) as usize];
                unsafe {
                    query_modifiers(
                        display,
                        format,
                        count,
                        modifiers.as_mut_ptr(),
                        ptr::null_mut(),
                        &mut count,
                    );
                }
                (fourcc, modifiers)
            })
            .collect()
    }

    /// Imports a DMA-BUF, whose descriptors can be closed after this
    pub fn import(self: &Arc<Self>, surface: &Surface) -> Option<Image> {
        const LINUX_DMA_BUF: egl::Enum = 0x3270;
        const LINUX_DRM_FOURCC: egl::Attrib = 0x3271;
        // FD, OFFSET and PITCH, then MODIFIER_LO and _HI
        const PLANES: [[egl::Attrib; 5]; 4] = [
            [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
            [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
            [0x3278, 0x3279, 0x327a, 0x3447, 0x3448],
            [0x3440, 0x3441, 0x3442, 0x3449, 0x344a],
        ];
        let mut attributes = vec![
            egl::WIDTH as egl::Attrib,
            surface.width as egl::Attrib,
            egl::HEIGHT as egl::Attrib,
            surface.height as egl::Attrib,
            LINUX_DRM_FOURCC,
            surface.fourcc as egl::Attrib,
        ];
        for (id, fd) in dmabuf::get_planes(surface) {
            let plane = &surface.planes[id];
            let [fd_name, offset, pitch, modifier_low, modifier_high] = PLANES[id];
            attributes.extend([
                fd_name,
                fd.as_raw_fd() as egl::Attrib,
                offset,
                plane.offset as egl::Attrib,
                pitch,
                plane.pitch as egl::Attrib,
            ]);
            if surface.modifier != IMPLICIT_MODIFIER {
                attributes.extend([
                    modifier_low,
                    (surface.modifier & 0xffff_ffff) as egl::Attrib,
                    modifier_high,
                    (surface.modifier >> 32) as egl::Attrib,
                ]);
            }
        }
        attributes.push(egl::ATTRIB_NONE);
        let image = unsafe {
            (self.create_image)(
                self.raw.as_ptr(),
                egl::NO_CONTEXT,
                LINUX_DMA_BUF,
                ptr::null_mut(),
                attributes.as_ptr(),
            )
        };
        (image != egl::NO_IMAGE).then(|| Image {
            display: self.clone(),
            raw: unsafe { egl::Image::from_ptr(image) },
        })
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.egl.terminate(self.raw);
    }
}

pub struct Image {
    display: Arc<Display>,
    raw: egl::Image,
}

unsafe impl Send for Image {}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = self.display.egl.destroy_image(self.display.raw, self.raw);
    }
}

type ImageTargetTexture = unsafe extern "system" fn(target: u32, image: *mut c_void);

/// A context that is current only between [`Context::enter`] and the end of what it returns, so
/// that every thread can use and drop it.
pub struct Context {
    display: Arc<Display>,
    raw: egl::Context,
    surface: Option<egl::Surface>,
    api: egl::Enum,
    pub gl: glow::Context,
    image_target_texture: Option<ImageTargetTexture>,
}

unsafe impl Send for Context {}
unsafe impl Sync for Context {}

/// Leaves a context without its functions if they can't be loaded
struct Uninitialized<'a>(&'a Arc<Display>, egl::Context, Option<egl::Surface>);

impl Drop for Uninitialized<'_> {
    fn drop(&mut self) {
        destroy_context(self.0, self.1, self.2);
    }
}

fn destroy_context(display: &Display, context: egl::Context, surface: Option<egl::Surface>) {
    let _ = display.egl.destroy_context(display.raw, context);
    if let Some(surface) = surface {
        let _ = display.egl.destroy_surface(display.raw, surface);
    }
}

fn choose_config(display: &Display, attributes: &[egl::Int]) -> Option<egl::Config> {
    let config = (display.egl)
        .choose_first_config(display.raw, attributes)
        .inspect_err(|e| error!("Couldn't set config attributes: [{e}]"))
        .ok()?;
    if config.is_none() {
        error!("No EGL configuration supports OpenGL on the selected display");
    }
    config
}

impl Context {
    /// Of desktop OpenGL, with a high priority if the process may ask for it
    pub fn new(display: &Arc<Display>) -> Option<Self> {
        const PRIORITY_LEVEL: egl::Int = 0x3100;
        const PRIORITY_HIGH: egl::Int = 0x3101;
        let egl = display.egl;
        let config = choose_config(display, &[egl::RENDERABLE_TYPE, egl::OPENGL_BIT, egl::NONE])?;
        let previous_api = egl.query_api();
        egl.bind_api(egl::OPENGL_API)
            .inspect_err(|e| error!("Couldn't bind API: [{e}]"))
            .ok()?;
        let mut attributes = vec![egl::CONTEXT_CLIENT_VERSION, 3];
        let has_priorities = display.has_extension("EGL_IMG_context_priority");
        let mut raised = None;
        if has_priorities {
            debug!("EGL: High priority context supported");
            match Raised::raise(Capability::SysNice) {
                Ok(guard) => {
                    raised = Some(guard);
                    attributes.extend([PRIORITY_LEVEL, PRIORITY_HIGH]);
                }
                Err(RaiseError::Unavailable) => debug!(
                    "CAP_SYS_NICE is not permitted; creating an EGL context at default priority"
                ),
                Err(RaiseError::Failed) => {
                    error!("Failed to safely raise CAP_SYS_NICE for EGL context creation");
                    let _ = egl.bind_api(previous_api);
                    return None;
                }
            }
        }
        attributes.push(egl::NONE);
        let raw = egl.create_context(display.raw, config, None, &attributes);
        let has_raised = raised.take().is_some();
        let _ = egl.bind_api(previous_api);
        let raw = raw
            .inspect_err(|e| error!("Couldn't create EGL context: [{e}]"))
            .ok()?;
        if let Ok(priority) = egl.query_context(display.raw, raw, PRIORITY_LEVEL) {
            let priority = if priority == PRIORITY_HIGH {
                "HIGH"
            } else {
                "MEDIUM"
            };
            if has_priorities && !has_raised {
                warn!(
                    "EGL: context priority set to {priority} but CAP_SYS_NICE capability is missing"
                );
            } else {
                info!("EGL: context priority set to {priority}");
            }
        }
        let context = Self::load(display, raw, None, egl::OPENGL_API)?;
        let current = context.enter()?;
        for (name, parameter) in [
            ("vendor", glow::VENDOR),
            ("renderer", glow::RENDERER),
            ("version", glow::VERSION),
            ("shader", glow::SHADING_LANGUAGE_VERSION),
        ] {
            let value = unsafe { context.gl.get_parameter_string(parameter) };
            debug!("GL: {name}: {value}");
        }
        if context.image_target_texture.is_none() {
            warn!("GL: glEGLImageTargetTexture2DOES not available; DMA-BUF import will fail");
        }
        unsafe { context.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1) };
        drop(current);
        Some(context)
    }

    /// Of OpenGL ES 2, with an own surface where the display needs one
    pub fn new_embedded(display: &Arc<Display>) -> Option<Self> {
        let egl = display.egl;
        let previous_api = egl.query_api();
        egl.bind_api(egl::OPENGL_ES_API).ok()?;
        // Mesa's GBM platform can have only configs for windows
        let is_surfaceless = display.has_extension("EGL_KHR_surfaceless_context");
        let surface_type = if is_surfaceless { 0 } else { egl::PBUFFER_BIT };
        let created = choose_config(
            display,
            &[
                egl::RENDERABLE_TYPE,
                egl::OPENGL_ES2_BIT,
                egl::SURFACE_TYPE,
                surface_type,
                egl::NONE,
            ],
        )
        .and_then(|config| {
            let attributes = [egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE];
            let context = egl
                .create_context(display.raw, config, None, &attributes)
                .ok()?;
            Some((config, context))
        });
        let _ = egl.bind_api(previous_api);
        let (config, raw) = created?;
        let surface = if is_surfaceless {
            None
        } else {
            let size = [egl::WIDTH, 1, egl::HEIGHT, 1, egl::NONE];
            let surface = egl.create_pbuffer_surface(display.raw, config, &size);
            if surface.is_err() {
                destroy_context(display, raw, None);
            }
            Some(surface.ok()?)
        };
        Self::load(display, raw, surface, egl::OPENGL_ES_API)
    }

    /// Takes over the context
    fn load(
        display: &Arc<Display>,
        raw: egl::Context,
        surface: Option<egl::Surface>,
        api: egl::Enum,
    ) -> Option<Self> {
        let uninitialized = Uninitialized(display, raw, surface);
        let _current = Current::enter(display, raw, surface, api)?;
        let egl = display.egl;
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name: &CStr| {
                name.to_str()
                    .ok()
                    .and_then(|name| egl.get_proc_address(name))
                    .map_or(ptr::null(), |function| function as *const c_void)
            })
        };
        mem::forget(uninitialized);
        Some(Self {
            display: display.clone(),
            raw,
            surface,
            api,
            gl,
            image_target_texture: unsafe { load_function("glEGLImageTargetTexture2DOES") },
        })
    }

    pub fn get_display(&self) -> &Arc<Display> {
        &self.display
    }

    /// Makes it current on this thread until the returned value is dropped
    pub fn enter(&self) -> Option<Current> {
        Current::enter(&self.display, self.raw, self.surface, self.api)
    }

    pub fn is_current(&self) -> bool {
        self.display.egl.get_current_context() == Some(self.raw)
    }

    /// Shows the image in the bound texture, false if the driver can't
    pub fn attach_image(&self, target: u32, image: &Image) -> bool {
        let Some(image_target_texture) = self.image_target_texture else {
            error!("glEGLImageTargetTexture2DOES is not available; cannot import DMA-BUF");
            return false;
        };
        unsafe { image_target_texture(target, image.raw.as_ptr()) };
        true
    }

    /// Discards the errors of earlier calls
    pub fn clear_errors(&self) {
        // Without a context there would be no end to them
        for _ in 0..16 {
            if unsafe { self.gl.get_error() } == glow::NO_ERROR {
                break;
            }
        }
    }

    pub fn log_errors(&self, operation: &str) {
        for _ in 0..16 {
            let error = unsafe { self.gl.get_error() };
            if error == glow::NO_ERROR {
                break;
            }
            error!("GL: {operation}: [{error:#06x}]");
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        destroy_context(&self.display, self.raw, self.surface);
    }
}

/// What was current on this thread before
pub struct Current {
    display: Arc<Display>,
    api: egl::Enum,
    previous: Option<Previous>,
    is_entered: bool,
}

struct Previous {
    display: egl::Display,
    draw: Option<egl::Surface>,
    read: Option<egl::Surface>,
    context: egl::Context,
}

impl Current {
    fn enter(
        display: &Arc<Display>,
        context: egl::Context,
        surface: Option<egl::Surface>,
        api: egl::Enum,
    ) -> Option<Self> {
        let egl = display.egl;
        let current = Self {
            display: display.clone(),
            api: egl.query_api(),
            previous: egl.get_current_context().and_then(|context| {
                Some(Previous {
                    display: egl.get_current_display()?,
                    draw: egl.get_current_surface(egl::DRAW),
                    read: egl.get_current_surface(egl::READ),
                    context,
                })
            }),
            is_entered: true,
        };
        egl.bind_api(api)
            .and_then(|()| egl.make_current(display.raw, surface, surface, Some(context)))
            .inspect_err(|e| error!("Couldn't make current display: [{e}]"))
            .ok()?;
        Some(current)
    }

    /// False if what was current before isn't again
    pub fn leave(mut self) -> bool {
        self.restore()
    }

    fn restore(&mut self) -> bool {
        self.is_entered = false;
        let egl = self.display.egl;
        let is_released = egl.make_current(self.display.raw, None, None, None).is_ok();
        if egl.bind_api(self.api).is_err() {
            return false;
        }
        match &self.previous {
            None => is_released,
            Some(previous) => egl
                .make_current(
                    previous.display,
                    previous.draw,
                    previous.read,
                    Some(previous.context),
                )
                .is_ok(),
        }
    }
}

impl Drop for Current {
    fn drop(&mut self) {
        if self.is_entered && !self.restore() {
            error!("Couldn't restore the GL context: [{}]", get_error());
        }
    }
}
