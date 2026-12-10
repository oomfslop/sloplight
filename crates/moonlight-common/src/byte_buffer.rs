use std::{
    ffi::{c_char, c_int, c_uint},
    ptr,
};

const BYTE_ORDER_BIG: c_uint = 2;

#[repr(C)]
pub struct ByteBuffer {
    pub buffer: *mut c_char,
    pub length: c_uint,
    pub position: c_uint,
    pub byte_order: c_uint,
}

unsafe fn read_array<const N: usize>(buff: *mut ByteBuffer) -> Option<[u8; N]> {
    unsafe {
        let buff = &mut *buff;
        if (buff.position as usize).wrapping_add(N) > buff.length as usize {
            return None;
        }
        let bytes = buff
            .buffer
            .wrapping_add(buff.position as usize)
            .cast::<[u8; N]>()
            .read_unaligned();
        buff.position += N as c_uint;
        Some(bytes)
    }
}

unsafe fn write_array<const N: usize>(buff: *mut ByteBuffer, bytes: [u8; N]) -> bool {
    unsafe {
        let buff = &mut *buff;
        if (buff.position as usize).wrapping_add(N) > buff.length as usize {
            return false;
        }
        buff.buffer
            .wrapping_add(buff.position as usize)
            .cast::<[u8; N]>()
            .write_unaligned(bytes);
        buff.position += N as c_uint;
        true
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbInitializeWrappedBuffer(
    buff: *mut ByteBuffer,
    data: *mut c_char,
    offset: c_int,
    length: c_int,
    byte_order: c_int,
) {
    unsafe {
        buff.write(ByteBuffer {
            buffer: data.wrapping_offset(offset as isize),
            length: length as c_uint,
            position: 0,
            byte_order: byte_order as c_uint,
        });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbAdvanceBuffer(buff: *mut ByteBuffer, offset: c_int) -> bool {
    let buff = unsafe { &mut *buff };
    let position = buff.position.wrapping_add(offset as c_uint);
    if position > buff.length {
        return false;
    }
    buff.position = position;
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbRewindBuffer(buff: *mut ByteBuffer) {
    unsafe { (*buff).position = 0 };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbGetBytes(buff: *mut ByteBuffer, data: *mut u8, length: c_int) -> bool {
    unsafe {
        let buff = &mut *buff;
        let position = buff.position.wrapping_add(length as c_uint);
        if position > buff.length {
            ptr::write_bytes(data, 0, length as usize);
            return false;
        }
        ptr::copy_nonoverlapping(
            buff.buffer.wrapping_add(buff.position as usize).cast(),
            data,
            length as usize,
        );
        buff.position = position;
        true
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbGet8(buff: *mut ByteBuffer, c: *mut u8) -> bool {
    unsafe { BbGetBytes(buff, c, 1) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbGet16(buff: *mut ByteBuffer, s: *mut u16) -> bool {
    unsafe {
        let bytes = read_array(buff);
        let decode = if (*buff).byte_order == BYTE_ORDER_BIG {
            u16::from_be_bytes
        } else {
            u16::from_le_bytes
        };
        s.write_unaligned(bytes.map_or(0, decode));
        bytes.is_some()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbGet32(buff: *mut ByteBuffer, i: *mut u32) -> bool {
    unsafe {
        let bytes = read_array(buff);
        let decode = if (*buff).byte_order == BYTE_ORDER_BIG {
            u32::from_be_bytes
        } else {
            u32::from_le_bytes
        };
        i.write_unaligned(bytes.map_or(0, decode));
        bytes.is_some()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbGet64(buff: *mut ByteBuffer, l: *mut u64) -> bool {
    unsafe {
        let bytes = read_array(buff);
        let decode = if (*buff).byte_order == BYTE_ORDER_BIG {
            u64::from_be_bytes
        } else {
            u64::from_le_bytes
        };
        l.write_unaligned(bytes.map_or(0, decode));
        bytes.is_some()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbPutBytes(buff: *mut ByteBuffer, data: *const u8, length: c_int) -> bool {
    unsafe {
        let buff = &mut *buff;
        let position = buff.position.wrapping_add(length as c_uint);
        if position > buff.length {
            return false;
        }
        ptr::copy_nonoverlapping(
            data,
            buff.buffer.wrapping_add(buff.position as usize).cast(),
            length as usize,
        );
        buff.position = position;
        true
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbPut8(buff: *mut ByteBuffer, c: u8) -> bool {
    unsafe { BbPutBytes(buff, &c, 1) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbPut16(buff: *mut ByteBuffer, s: u16) -> bool {
    unsafe {
        let bytes = if (*buff).byte_order == BYTE_ORDER_BIG {
            s.to_be_bytes()
        } else {
            s.to_le_bytes()
        };
        write_array(buff, bytes)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbPut32(buff: *mut ByteBuffer, i: u32) -> bool {
    unsafe {
        let bytes = if (*buff).byte_order == BYTE_ORDER_BIG {
            i.to_be_bytes()
        } else {
            i.to_le_bytes()
        };
        write_array(buff, bytes)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BbPut64(buff: *mut ByteBuffer, l: u64) -> bool {
    unsafe {
        let bytes = if (*buff).byte_order == BYTE_ORDER_BIG {
            l.to_be_bytes()
        } else {
            l.to_le_bytes()
        };
        write_array(buff, bytes)
    }
}
