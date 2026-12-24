//! Bindings for the parts of the AMF SDK (1.5.2) interface the encoder uses

use std::ffi::c_void;
use std::fmt::Display;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::slice;

use log::{error, info};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, Interface as _, PCWSTR, s, w};

pub const OK: i32 = 0;
pub const ACCESS_DENIED: i32 = 3;
pub const INVALID_ARG: i32 = 4;
pub const NOT_IMPLEMENTED: i32 = 9;
pub const NOT_SUPPORTED: i32 = 10;
pub const NOT_FOUND: i32 = 11;
pub const EOF: i32 = 23;
pub const REPEAT: i32 = 24;
pub const INPUT_FULL: i32 = 25;
pub const DECODER_NO_FREE_SURFACES: i32 = 35;
pub const NEED_MORE_INPUT: i32 = 44;

pub const SURFACE_NV12: i32 = 1;
pub const SURFACE_P010: i32 = 10;

const VARIANT_BOOL: i32 = 1;
const VARIANT_INT64: i32 = 2;
const VARIANT_RATE: i32 = 7;
const VARIANT_INTERFACE: i32 = 12;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rate {
    pub num: u32,
    pub den: u32,
}

#[repr(C)]
union VariantValue {
    boolean: u8,
    integer: i64,
    rate: Rate,
    interface: *mut c_void,
    size: [u64; 2],
}

#[repr(C)]
pub struct Variant {
    kind: i32,
    value: VariantValue,
}

const _: () = assert!(size_of::<Variant>() == 24);

impl Variant {
    fn new(kind: i32, set: impl FnOnce(&mut VariantValue)) -> Self {
        let mut value = VariantValue { size: [0; 2] };
        set(&mut value);
        Self { kind, value }
    }
}

impl From<bool> for Variant {
    fn from(value: bool) -> Self {
        Self::new(VARIANT_BOOL, |v| v.boolean = value.into())
    }
}

impl From<i64> for Variant {
    fn from(value: i64) -> Self {
        Self::new(VARIANT_INT64, |v| v.integer = value)
    }
}

impl From<Rate> for Variant {
    fn from(value: Rate) -> Self {
        Self::new(VARIANT_RATE, |v| v.rate = value)
    }
}

/// The receiver takes its own reference
impl From<Option<&Buffer>> for Variant {
    fn from(value: Option<&Buffer>) -> Self {
        Self::new(VARIANT_INTERFACE, |v| {
            v.interface = value.map_or(ptr::null_mut(), |buffer| buffer.0.0.as_ptr());
        })
    }
}

pub trait Property: Into<Variant> + Copy + Default + PartialEq + Display {
    fn from_int(value: i64) -> Self;
}

impl Property for bool {
    fn from_int(value: i64) -> Self {
        value != 0
    }
}

impl Property for i64 {
    fn from_int(value: i64) -> Self {
        value
    }
}

unsafe fn find_method<F: Copy>(object: NonNull<c_void>, slot: usize) -> F {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    unsafe { object.cast::<NonNull<F>>().read().add(slot).read() }
}

macro_rules! call {
    ($object:expr, $slot:literal $(, $argument:expr => $type:ty)* ; $result:ty) => {{
        let object: NonNull<c_void> = $object;
        unsafe {
            let method: unsafe extern "system" fn(*mut c_void $(, $type)*) -> $result =
                find_method(object, $slot);
            method(object.as_ptr() $(, $argument)*)
        }
    }};
}

pub struct Interface(NonNull<c_void>);

/// AMF objects are free-threaded
unsafe impl Send for Interface {}
unsafe impl Sync for Interface {}

impl Interface {
    fn receive(result: i32, object: *mut c_void) -> Result<Self, i32> {
        let object = NonNull::new(object).map(Self);
        if result == OK {
            object.ok_or(result)
        } else {
            Err(result)
        }
    }

    pub fn set(&self, name: PCWSTR, value: impl Into<Variant>) -> i32 {
        call!(self.0, 3, name => PCWSTR, value.into() => Variant; i32)
    }

    pub fn get<T: Property>(&self, name: PCWSTR, initial: T) -> (i32, T) {
        let mut variant = Variant::new(0, |_| ());
        let result = call!(self.0, 4, name => PCWSTR, &mut variant => *mut Variant; i32);
        if result != OK {
            return (result, initial);
        }
        let value = match variant.kind {
            VARIANT_BOOL => i64::from(unsafe { variant.value.boolean }),
            VARIANT_INT64 => unsafe { variant.value.integer },
            _ => 0,
        };
        (result, T::from_int(value))
    }
}

impl Drop for Interface {
    fn drop(&mut self) {
        call!(self.0, 1; i32);
    }
}

macro_rules! define_interfaces {
    ($($name:ident),*) => {$(
        pub struct $name(Interface);

        impl Deref for $name {
            type Target = Interface;

            fn deref(&self) -> &Interface {
                &self.0
            }
        }
    )*};
}

define_interfaces!(Context, Component, Surface, Data, Buffer);

#[repr(C)]
pub struct SurfaceObserverVtable {
    pub on_surface_data_release: unsafe extern "system" fn(this: *mut c_void, surface: *mut c_void),
}

impl Context {
    pub fn init_dx11(&self, device: &ID3D11Device) -> i32 {
        const DX11_1: i32 = 111;
        call!(self.0.0, 18, device.as_raw() => *mut c_void, DX11_1 => i32; i32)
    }

    pub fn alloc_host_buffer(&self, size: usize) -> Result<Buffer, i32> {
        const MEMORY_HOST: i32 = 1;
        let mut buffer = ptr::null_mut();
        let result = call!(self.0.0, 43, MEMORY_HOST => i32, size => usize, &mut buffer => *mut *mut c_void; i32);
        Interface::receive(result, buffer).map(Buffer)
    }

    /// # Safety
    /// `observer` starts with a pointer to a [`SurfaceObserverVtable`] and outlives the surface,
    /// which the runtime may hold longer than the caller.
    pub unsafe fn wrap_texture(
        &self,
        texture: &ID3D11Texture2D,
        observer: *const c_void,
    ) -> Result<Surface, i32> {
        let mut surface = ptr::null_mut();
        let result = call!(self.0.0, 49, texture.as_raw() => *mut c_void, &mut surface => *mut *mut c_void, observer => *const c_void; i32);
        Interface::receive(result, surface).map(Surface)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        call!(self.0.0, 13; i32);
    }
}

impl Component {
    pub fn get_max(&self, name: PCWSTR) -> Option<i64> {
        #[repr(C)]
        struct PropertyInfo {
            reserved: *const c_void,
            name: PCWSTR,
            description: PCWSTR,
            kind: i32,
            content_type: u32,
            default: Variant,
            min: Variant,
            max: Variant,
        }
        const { assert!(std::mem::offset_of!(PropertyInfo, max) == 80) };

        let mut info: *const PropertyInfo = ptr::null();
        // MSVC, which the runtime is built with, lays overloads out in reverse declaration order
        let result =
            call!(self.0.0, 14, name => PCWSTR, &mut info => *mut *const PropertyInfo; i32);
        let max = &unsafe { info.as_ref() }.filter(|_| result == OK)?.max;
        (max.kind == VARIANT_INT64).then_some(unsafe { max.value.integer })
    }

    pub fn init(&self, format: i32, width: i32, height: i32) -> i32 {
        call!(self.0.0, 17, format => i32, width => i32, height => i32; i32)
    }

    pub fn drain(&self) -> i32 {
        call!(self.0.0, 20; i32)
    }

    pub fn submit(&self, surface: &Surface) -> i32 {
        call!(self.0.0, 22, surface.0.0.as_ptr() => *mut c_void; i32)
    }

    pub fn query_output(&self) -> (i32, Option<Data>) {
        let mut data = ptr::null_mut();
        let result = call!(self.0.0, 23, &mut data => *mut *mut c_void; i32);
        (result, NonNull::new(data).map(|data| Data(Interface(data))))
    }

    pub fn get_caps(&self) -> Result<Interface, i32> {
        let mut caps = ptr::null_mut();
        let result = call!(self.0.0, 26, &mut caps => *mut *mut c_void; i32);
        Interface::receive(result, caps)
    }
}

impl Drop for Component {
    fn drop(&mut self) {
        call!(self.0.0, 19; i32);
    }
}

impl Surface {
    /// # Safety
    /// `surface` is a live surface for the lifetime of the result, which holds no reference.
    pub unsafe fn borrow(surface: *mut c_void) -> Option<ManuallyDrop<Self>> {
        NonNull::new(surface).map(|surface| ManuallyDrop::new(Self(Interface(surface))))
    }

    pub fn set_pts(&self, pts: i64) {
        call!(self.0.0, 19, pts => i64; ());
    }

    pub fn set_crop(&self, width: i32, height: i32) {
        call!(self.0.0, 29, 0 => i32, 0 => i32, width => i32, height => i32; i32);
    }
}

impl Data {
    pub fn get_pts(&self) -> i64 {
        call!(self.0.0, 20; i64)
    }

    pub fn to_buffer(&self) -> Option<Buffer> {
        let iid = GUID::from_u128(0xb04b7248_b6f0_4321_b691_baa4740f9fcb);
        let mut buffer = ptr::null_mut();
        let result = call!(self.0.0, 2, &iid => *const GUID, &mut buffer => *mut *mut c_void; i32);
        Interface::receive(result, buffer).map(Buffer).ok()
    }
}

impl Buffer {
    pub fn get_native(&self) -> *mut c_void {
        call!(self.0.0, 25; *mut c_void)
    }

    pub fn as_bytes(&self) -> &[u8] {
        let size = call!(self.0.0, 24; usize);
        let data = self.get_native().cast::<u8>();
        if data.is_null() {
            return &[];
        }
        unsafe { slice::from_raw_parts(data, size) }
    }
}

fn query_version(module: HMODULE) -> Option<u64> {
    let query = unsafe { GetProcAddress(module, s!("AMFQueryVersion")) }?;
    let query = unsafe {
        std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "C" fn(*mut u64) -> i32,
        >(query)
    };
    let mut version = 0;
    (unsafe { query(&mut version) } == OK).then_some(version)
}

pub fn describe_version(version: u64) -> String {
    let [major, minor, release, build] = [48, 32, 16, 0].map(|shift| version >> shift & 0xffff);
    format!("{major}.{minor}.{release}.{build}")
}

/// Of the installed driver
pub fn get_runtime_version() -> Option<u64> {
    let module = unsafe { LoadLibraryW(w!("amfrt64.dll")) }.ok()?;
    let version = query_version(module);
    let _ = unsafe { FreeLibrary(module) };
    version
}

pub struct Runtime {
    module: HMODULE,
    factory: NonNull<c_void>,
}

impl Runtime {
    pub fn load() -> Option<Self> {
        const VERSION: u64 = 1 << 48 | 5 << 32 | 2 << 16;

        let Ok(module) = (unsafe { LoadLibraryW(w!("amfrt64.dll")) }) else {
            error!("AMF: failed to load amfrt64.dll");
            return None;
        };
        let mut runtime = Self {
            module,
            factory: NonNull::dangling(),
        };
        let Some(init) = (unsafe { GetProcAddress(module, s!("AMFInit")) }) else {
            error!("AMF: missing entry points in amfrt64.dll");
            return None;
        };
        let init = unsafe {
            std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "C" fn(u64, *mut *mut c_void) -> i32,
            >(init)
        };
        let Some(version) = query_version(module) else {
            error!("AMF: failed to query runtime version");
            return None;
        };
        info!("AMF runtime version: {}", describe_version(version));

        let mut factory = ptr::null_mut();
        let result = unsafe { init(VERSION, &mut factory) };
        let Some(factory) = NonNull::new(factory).filter(|_| result == OK) else {
            error!("AMF: AMFInit failed");
            return None;
        };
        runtime.factory = factory;
        Some(runtime)
    }

    pub fn create_context(&self) -> Result<Context, i32> {
        let mut context = ptr::null_mut();
        let result = call!(self.factory, 0, &mut context => *mut *mut c_void; i32);
        Interface::receive(result, context).map(Context)
    }

    pub fn create_component(&self, context: &Context, id: PCWSTR) -> Result<Component, i32> {
        let mut component = ptr::null_mut();
        let result = call!(self.factory, 1, context.0.0.as_ptr() => *mut c_void, id => PCWSTR, &mut component => *mut *mut c_void; i32);
        Interface::receive(result, component).map(Component)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.module) };
    }
}
