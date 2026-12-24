use std::ffi::{CStr, c_char, c_void};
use std::fmt;
use std::mem::transmute;
use std::ptr;

use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{s, w};

const OK: i32 = 0;
const LIBRARY_NOT_FOUND: i32 = -2;
const NO_IMPLEMENTATION: i32 = -3;
const SETTING_NOT_FOUND: i32 = -160;

pub const CURRENT_PROFILE_LOCATION: u32 = 0;
pub const GLOBAL_PROFILE_LOCATION: u32 = 1;
pub const BASE_PROFILE_LOCATION: u32 = 2;

type UnicodeString = [u16; 2048];

#[repr(C)]
pub struct Setting {
    version: u32,
    name: UnicodeString,
    id: u32,
    /// 0 for a number
    pub kind: u32,
    pub location: u32,
    pub is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: [u32; 1025],
    pub value: u32,
    value_rest: [u32; 1024],
}

#[repr(C)]
struct Application {
    version: u32,
    is_predefined: u32,
    name: UnicodeString,
    friendly_name: UnicodeString,
    launcher: UnicodeString,
}

#[repr(C)]
struct FoundApplication {
    application: Application,
    file_in_folder: UnicodeString,
    flags: u32,
    command_line: UnicodeString,
}

#[repr(C)]
struct ProfileInfo {
    version: u32,
    name: UnicodeString,
    gpu_support: u32,
    is_predefined: u32,
    application_count: u32,
    setting_count: u32,
}

const _: () = assert!(size_of::<Setting>() == 12320);
const _: () = assert!(size_of::<Application>() == 12296);
const _: () = assert!(size_of::<FoundApplication>() == 20492);
const _: () = assert!(size_of::<ProfileInfo>() == 4116);

const fn make_version<T>() -> u32 {
    size_of::<T>() as u32 | 1 << 16
}

#[derive(Clone, Copy, PartialEq)]
pub struct Profile(*mut c_void);

// SAFETY: a profile handle isn't bound to the thread that got it
unsafe impl Send for Profile {}

impl Profile {
    pub fn is_global_placeholder(self) -> bool {
        self.0 as isize == -1
    }
}

pub struct Error {
    status: i32,
    message: String,
}

impl Error {
    pub fn is_unimplemented(&self) -> bool {
        self.status == NO_IMPLEMENTATION
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.message)
    }
}

type SessionCall = unsafe extern "C" fn(*mut c_void) -> i32;
type SettingCall = unsafe extern "C" fn(*mut c_void, *mut c_void, u32) -> i32;

#[derive(Clone, Copy)]
enum SetSetting {
    New(unsafe extern "C" fn(*mut c_void, *mut c_void, *mut Setting, u32, u32) -> i32),
    Old(unsafe extern "C" fn(*mut c_void, *mut c_void, *mut Setting) -> i32),
}

#[derive(Clone, Copy)]
enum GetSetting {
    New(unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut Setting, *mut u32) -> i32),
    Old(unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut Setting) -> i32),
}

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

/// The driver's settings functions, unloaded on drop to survive a driver reinstallation
pub struct Api {
    get_error_message: Option<unsafe extern "C" fn(i32, *mut c_char) -> i32>,
    get_driver_version: Option<unsafe extern "C" fn(*mut u32, *mut c_char) -> i32>,
    create_session: Option<unsafe extern "C" fn(*mut *mut c_void) -> i32>,
    destroy_session: Option<SessionCall>,
    load_settings: Option<SessionCall>,
    save_settings: Option<SessionCall>,
    get_base_profile: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>,
    get_global_profile: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>,
    find_profile: Option<unsafe extern "C" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32>,
    create_profile:
        Option<unsafe extern "C" fn(*mut c_void, *mut ProfileInfo, *mut *mut c_void) -> i32>,
    get_application:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const u16, *mut Application) -> i32>,
    create_application:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut Application) -> i32>,
    find_application: Option<
        unsafe extern "C" fn(
            *mut c_void,
            *const u16,
            *mut *mut c_void,
            *mut FoundApplication,
        ) -> i32,
    >,
    get_profile_info:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut ProfileInfo) -> i32>,
    set_setting: Option<SetSetting>,
    get_setting: Option<GetSetting>,
    delete_setting: Option<SettingCall>,
    delete_hidden_setting: Option<SettingCall>,
    restore_default: Option<SettingCall>,
    _library: Library,
}

impl Api {
    pub fn load() -> Result<Api, Error> {
        let missing = || Error {
            status: LIBRARY_NOT_FOUND,
            message: String::new(),
        };
        let library =
            unsafe { LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map(Library)
                .map_err(|_| missing())?;
        let query = unsafe {
            GetProcAddress(library.0, s!("nvapi_QueryInterface"))
                .or_else(|| GetProcAddress(library.0, s!("NvAPI_QueryInterface")))
        }
        .ok_or_else(missing)?;
        // SAFETY: the interface IDs identify functions of these signatures, and a null result
        // is Option's None
        unsafe {
            let query: unsafe extern "C" fn(u32) -> *mut c_void = transmute(query);
            let query_any = |ids: [u32; 2]| {
                let first = query(ids[0]);
                if first.is_null() {
                    query(ids[1])
                } else {
                    first
                }
            };
            let new_set: Option<unsafe extern "C" fn(_, _, _, _, _) -> i32> =
                transmute(query(0x8A2C_F5F5));
            let old_set: Option<unsafe extern "C" fn(_, _, _) -> i32> =
                transmute(query(0x577D_D202));
            let new_get: Option<unsafe extern "C" fn(_, _, _, _, _) -> i32> =
                transmute(query(0xEA99_498D));
            let old_get: Option<unsafe extern "C" fn(_, _, _, _) -> i32> =
                transmute(query(0x73BF_8338));
            Ok(Api {
                get_error_message: transmute(query(0x6C2D_048C)),
                get_driver_version: transmute(query(0x2926_AAAD)),
                create_session: transmute(query(0x0694_D52E)),
                destroy_session: transmute(query(0xDAD9_CFF8)),
                load_settings: transmute(query(0x375D_BD6B)),
                save_settings: transmute(query(0xFCBC_7E14)),
                get_base_profile: transmute(query(0xDA84_66A0)),
                get_global_profile: transmute(query(0x617B_FF9F)),
                find_profile: transmute(query(0x7E4A_9A0B)),
                create_profile: transmute(query(0xCC17_6068)),
                get_application: transmute(query(0xED1F_8C69)),
                create_application: transmute(query(0x4347_A9DE)),
                find_application: transmute(query(0xEEE5_66B2)),
                get_profile_info: transmute(query(0x61CD_6FD6)),
                set_setting: new_set
                    .map(SetSetting::New)
                    .or(old_set.map(SetSetting::Old)),
                get_setting: new_get
                    .map(GetSetting::New)
                    .or(old_get.map(GetSetting::Old)),
                delete_setting: transmute(query(0xE4A2_6362)),
                delete_hidden_setting: transmute(query_any([0xD20D_29DF, 0xE4A2_6362])),
                restore_default: transmute(query_any([0x7DD5_B261, 0x53F0_381E])),
                _library: library,
            })
        }
    }

    fn check(&self, status: Option<i32>) -> Result<(), Error> {
        let status = status.unwrap_or(NO_IMPLEMENTATION);
        if status == OK {
            return Ok(());
        }
        let mut message = [0 as c_char; 64];
        if let Some(get) = self.get_error_message {
            unsafe { get(status, message.as_mut_ptr()) };
        }
        message[63] = 0;
        Err(Error {
            status,
            message: unsafe { CStr::from_ptr(message.as_ptr()) }
                .to_string_lossy()
                .into_owned(),
        })
    }

    pub fn get_driver_version(&self) -> Result<u32, Error> {
        let mut version = 0;
        let mut branch = [0 as c_char; 64];
        self.check(
            self.get_driver_version
                .map(|get| unsafe { get(&mut version, branch.as_mut_ptr()) }),
        )?;
        Ok(version)
    }
}

/// A driver settings session. Changes apply once saved.
pub struct Session {
    api: Api,
    handle: *mut c_void,
}

// SAFETY: a session handle isn't bound to the thread that created it
unsafe impl Send for Session {}

impl Session {
    pub fn create(api: Api) -> Result<Session, Error> {
        let mut handle = ptr::null_mut();
        api.check(
            api.create_session
                .map(|create| unsafe { create(&mut handle) }),
        )?;
        Ok(Session { api, handle })
    }

    pub fn load_settings(&self) -> Result<(), Error> {
        self.api.check(
            self.api
                .load_settings
                .map(|load| unsafe { load(self.handle) }),
        )
    }

    pub fn save_settings(&self) -> Result<(), Error> {
        self.api.check(
            self.api
                .save_settings
                .map(|save| unsafe { save(self.handle) }),
        )
    }

    pub fn get_base_profile(&self) -> Result<Profile, Error> {
        let mut profile = ptr::null_mut();
        self.api.check(
            self.api
                .get_base_profile
                .map(|get| unsafe { get(self.handle, &mut profile) }),
        )?;
        Ok(Profile(profile))
    }

    pub fn get_global_profile(&self) -> Result<Option<Profile>, Error> {
        let mut profile = ptr::null_mut();
        self.api.check(
            self.api
                .get_global_profile
                .map(|get| unsafe { get(self.handle, &mut profile) }),
        )?;
        Ok((!profile.is_null()).then_some(Profile(profile)))
    }

    pub fn find_profile(&self, name: &str) -> Result<Profile, Error> {
        let name = to_unicode_string(name);
        let mut profile = ptr::null_mut();
        self.api.check(
            self.api
                .find_profile
                .map(|find| unsafe { find(self.handle, name.as_ptr(), &mut profile) }),
        )?;
        Ok(Profile(profile))
    }

    pub fn create_profile(&self, name: &str) -> Result<Profile, Error> {
        let mut info = make_profile_info(name);
        let mut profile = ptr::null_mut();
        self.api.check(
            self.api
                .create_profile
                .map(|create| unsafe { create(self.handle, &mut info, &mut profile) }),
        )?;
        Ok(Profile(profile))
    }

    pub fn has_application(&self, profile: Profile, name: &str) -> bool {
        let name = to_unicode_string(name);
        let mut application = make_application("");
        self.api.get_application.is_some_and(|get| unsafe {
            get(self.handle, profile.0, name.as_ptr(), &mut application) == OK
        })
    }

    pub fn create_application(&self, profile: Profile, name: &str) -> Result<(), Error> {
        let mut application = make_application(name);
        self.api.check(
            self.api
                .create_application
                .map(|create| unsafe { create(self.handle, profile.0, &mut application) }),
        )
    }

    pub fn find_application(&self, name: &str) -> Option<Profile> {
        let name = to_unicode_string(name);
        let mut profile = ptr::null_mut();
        let mut found = FoundApplication {
            application: make_application(""),
            file_in_folder: [0; 2048],
            flags: 0,
            command_line: [0; 2048],
        };
        found.application.version = size_of::<FoundApplication>() as u32 | 4 << 16;
        let status = unsafe {
            self.api.find_application?(self.handle, name.as_ptr(), &mut profile, &mut found)
        };
        (status == OK && !profile.is_null()).then_some(Profile(profile))
    }

    pub fn get_profile_name(&self, profile: Profile) -> Option<String> {
        let mut info = make_profile_info("");
        let status = unsafe { self.api.get_profile_info?(self.handle, profile.0, &mut info) };
        let length = info.name.iter().position(|&unit| unit == 0)?;
        (status == OK && length != 0).then(|| String::from_utf16_lossy(&info.name[..length]))
    }

    /// None when the setting isn't found
    pub fn get_setting(&self, profile: Profile, id: u32) -> Result<Option<Setting>, Error> {
        let mut setting = make_setting(0, 0);
        let status = self.api.get_setting.map(|get| match get {
            GetSetting::New(get) => {
                let mut flags = 0;
                unsafe { get(self.handle, profile.0, id, &mut setting, &mut flags) }
            }
            GetSetting::Old(get) => unsafe { get(self.handle, profile.0, id, &mut setting) },
        });
        if status == Some(SETTING_NOT_FOUND) {
            return Ok(None);
        }
        self.api.check(status)?;
        Ok(Some(setting))
    }

    pub fn set_setting(&self, profile: Profile, id: u32, value: u32) -> Result<(), Error> {
        let mut setting = make_setting(id, value);
        self.api.check(self.api.set_setting.map(|set| match set {
            SetSetting::New(set) => unsafe { set(self.handle, profile.0, &mut setting, 0, 0) },
            SetSetting::Old(set) => unsafe { set(self.handle, profile.0, &mut setting) },
        }))
    }

    pub fn delete_setting(&self, profile: Profile, id: u32) -> Result<(), Error> {
        self.reset(self.api.delete_setting, profile, id)
    }

    pub fn delete_hidden_setting(&self, profile: Profile, id: u32) -> Result<(), Error> {
        self.reset(self.api.delete_hidden_setting, profile, id)
    }

    pub fn restore_default(&self, profile: Profile, id: u32) -> Result<(), Error> {
        self.reset(self.api.restore_default, profile, id)
    }

    fn reset(&self, call: Option<SettingCall>, profile: Profile, id: u32) -> Result<(), Error> {
        let status = call.map(|call| unsafe { call(self.handle, profile.0, id) });
        if status == Some(SETTING_NOT_FOUND) {
            return Ok(());
        }
        self.api.check(status)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(destroy) = self.api.destroy_session {
            unsafe { destroy(self.handle) };
        }
    }
}

fn to_unicode_string(text: &str) -> UnicodeString {
    let mut out = [0; 2048];
    for (to, from) in out[..2047].iter_mut().zip(text.encode_utf16()) {
        *to = from;
    }
    out
}

fn make_profile_info(name: &str) -> ProfileInfo {
    ProfileInfo {
        version: make_version::<ProfileInfo>(),
        name: to_unicode_string(name),
        gpu_support: 0,
        is_predefined: 0,
        application_count: 0,
        setting_count: 0,
    }
}

fn make_application(name: &str) -> Application {
    Application {
        version: make_version::<Application>(),
        is_predefined: 0,
        name: to_unicode_string(name),
        friendly_name: to_unicode_string(name),
        launcher: [0; 2048],
    }
}

fn make_setting(id: u32, value: u32) -> Setting {
    Setting {
        version: make_version::<Setting>(),
        name: [0; 2048],
        id,
        kind: 0,
        location: CURRENT_PROFILE_LOCATION,
        is_current_predefined: 0,
        is_predefined_valid: 0,
        predefined: [0; 1025],
        value,
        value_rest: [0; 1024],
    }
}
