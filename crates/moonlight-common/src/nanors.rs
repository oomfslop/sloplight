use std::ffi::{c_int, c_uint};

#[repr(C)]
pub struct ReedSolomon {
    pub ds: c_int,
    pub ps: c_int,
    pub ts: c_int,
    pub axpy: Option<unsafe extern "C" fn(a: *mut u8, b: *mut u8, u: u8, k: c_uint)>,
    pub scal: Option<unsafe extern "C" fn(a: *mut u8, u: u8, k: c_uint)>,
    pub axiy: Option<unsafe extern "C" fn(a: *mut u8, b: *mut u8, u: u8, k: c_uint)>,
    pub align_size: usize,
    pub op_lock: c_int,
    pub p: [u8; 0],
}

unsafe extern "C" {
    pub fn reed_solomon_init();
    pub fn reed_solomon_new(data_shards: c_int, parity_shards: c_int) -> *mut ReedSolomon;
    pub fn reed_solomon_release(rs: *mut ReedSolomon);
    pub fn reed_solomon_decode(
        rs: *mut ReedSolomon,
        shards: *mut *mut u8,
        marks: *mut u8,
        nr_shards: c_int,
        bs: c_int,
    ) -> c_int;
}
