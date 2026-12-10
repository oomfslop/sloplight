use std::{
    ffi::{c_int, c_uint},
    ptr, slice,
};

use aes::Aes128;
use aes_gcm::{AeadInPlace, Aes128Gcm, AesGcm, KeyInit, aead::consts::U16};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};

pub(crate) const ALGORITHM_AES_CBC: c_int = 1;
pub(crate) const ALGORITHM_AES_GCM: c_int = 2;

pub(crate) const CIPHER_FLAG_RESET_IV: c_int = 0x01;
pub(crate) const CIPHER_FLAG_FINISH: c_int = 0x02;
pub(crate) const CIPHER_FLAG_PAD_TO_BLOCK_SIZE: c_int = 0x04;
pub(crate) const CIPHER_FLAG_NO_REPLAY_CHECK: c_int = 0x08;

#[derive(Clone, Default)]
struct ReplayWindow {
    last_sequence_number: Option<u32>,
    received: [u64; 8],
}

impl ReplayWindow {
    fn is_replayed(&self, sequence_number: u32) -> bool {
        let Some(last) = self.last_sequence_number else {
            return false;
        };
        let offset = last.wrapping_sub(sequence_number) as usize;
        offset <= 0x8000_0000
            && (offset >= 512 || self.received[offset / 64] >> (offset % 64) & 1 != 0)
    }

    fn record(&mut self, sequence_number: u32) {
        let Some(last) = self.last_sequence_number else {
            self.last_sequence_number = Some(sequence_number);
            self.received[0] = 1;
            return;
        };
        let offset = last.wrapping_sub(sequence_number) as usize;
        if offset <= 0x8000_0000 {
            self.received[offset / 64] |= 1 << (offset % 64);
            return;
        }
        let shift = sequence_number.wrapping_sub(last) as usize;
        for i in (0..self.received.len()).rev() {
            let mut word = 0;
            if i >= shift / 64 {
                word = self.received[i - shift / 64] << (shift % 64);
                if !shift.is_multiple_of(64) && i > shift / 64 {
                    word |= self.received[i - shift / 64 - 1] >> (64 - shift % 64);
                }
            }
            self.received[i] = word;
        }
        self.received[0] |= 1;
        self.last_sequence_number = Some(sequence_number);
    }
}

enum Gcm {
    Iv12(Aes128Gcm),
    Iv16(AesGcm<Aes128, U16>),
}

fn prepare_gcm<'a>(
    slot: &'a mut Option<Gcm>,
    flags: c_int,
    key: &[u8; 16],
    iv: &[u8],
) -> Option<&'a Gcm> {
    if slot.is_none() || flags & CIPHER_FLAG_RESET_IV != 0 {
        *slot = Some(match iv.len() {
            12 => Gcm::Iv12(Aes128Gcm::new(key.into())),
            16 => Gcm::Iv16(AesGcm::new(key.into())),
            _ => return None,
        });
    }
    slot.as_ref().filter(|gcm| {
        iv.len()
            == match gcm {
                Gcm::Iv12(_) => 12,
                Gcm::Iv16(_) => 16,
            }
    })
}

#[derive(Default)]
pub struct CryptoContext {
    gcm: Option<Gcm>,
    cbc_key: Option<[u8; 16]>,
    cbc_encryptor: Option<cbc::Encryptor<Aes128>>,
    cbc_decryptor: Option<cbc::Decryptor<Aes128>>,
    pending: Vec<u8>,
    pub(crate) output: Vec<u8>,
    replay_windows: Vec<ReplayWindow>,
}

impl CryptoContext {
    pub(crate) fn encrypt_message(
        &mut self,
        algorithm: c_int,
        flags: c_int,
        key: &[u8; 16],
        iv: &[u8],
        tag: &mut [u8],
        input: &[u8],
        output_length: &mut c_int,
    ) -> bool {
        self.output.clear();
        match algorithm {
            ALGORITHM_AES_GCM => {
                let Some(gcm) = prepare_gcm(&mut self.gcm, flags, key, iv) else {
                    return false;
                };
                self.output.extend_from_slice(input);
                let encrypted = match gcm {
                    Gcm::Iv12(cipher) => {
                        cipher.encrypt_in_place_detached(iv.into(), &[], &mut self.output)
                    }
                    Gcm::Iv16(cipher) => {
                        cipher.encrypt_in_place_detached(iv.into(), &[], &mut self.output)
                    }
                };
                let Ok(full_tag) = encrypted else {
                    self.output.clear();
                    return false;
                };
                *output_length = self.output.len() as c_int;
                if tag.is_empty() || tag.len() > full_tag.len() {
                    return false;
                }
                tag.copy_from_slice(&full_tag[..tag.len()]);
                true
            }
            ALGORITHM_AES_CBC => {
                let encryptor = match &mut self.cbc_encryptor {
                    Some(encryptor) if flags & CIPHER_FLAG_RESET_IV == 0 => encryptor,
                    slot => {
                        let Some(iv) = iv.get(..16) else {
                            return false;
                        };
                        self.pending.clear();
                        slot.insert(cbc::Encryptor::new(
                            (&*self.cbc_key.get_or_insert(*key)).into(),
                            iv.into(),
                        ))
                    }
                };
                self.output.append(&mut self.pending);
                self.output.extend_from_slice(input);
                if flags & CIPHER_FLAG_PAD_TO_BLOCK_SIZE != 0 {
                    let padding = 16 - input.len() % 16;
                    self.output
                        .resize(self.output.len() + padding, padding as u8);
                }
                let whole_blocks_length = self.output.len() / 16 * 16;
                self.pending
                    .extend(self.output.drain(whole_blocks_length..));
                for block in self.output.as_chunks_mut::<16>().0 {
                    encryptor.encrypt_block_mut(block.into());
                }
                if flags & CIPHER_FLAG_FINISH != 0 {
                    self.pending.resize(16, (16 - self.pending.len()) as u8);
                    encryptor.encrypt_block_mut(self.pending.as_mut_slice().into());
                    self.output.append(&mut self.pending);
                }
                *output_length = self.output.len() as c_int;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn decrypt_message(
        &mut self,
        algorithm: c_int,
        flags: c_int,
        replay_window_index: u8,
        sequence_number: u32,
        key: &[u8; 16],
        iv: &[u8],
        tag: &[u8],
        input: &[u8],
        output_length: &mut c_int,
    ) -> bool {
        self.output.clear();
        match algorithm {
            ALGORITHM_AES_GCM => {
                let replay_window = if flags & CIPHER_FLAG_NO_REPLAY_CHECK != 0 {
                    None
                } else {
                    match self.replay_windows.get_mut(replay_window_index as usize) {
                        Some(window) if !window.is_replayed(sequence_number) => Some(window),
                        _ => return false,
                    }
                };
                let Some(gcm) = prepare_gcm(&mut self.gcm, flags, key, iv) else {
                    return false;
                };
                self.output.extend_from_slice(input);
                *output_length = self.output.len() as c_int;
                if tag.len() != 16 {
                    return false;
                }
                let decrypted = match gcm {
                    Gcm::Iv12(cipher) => cipher.decrypt_in_place_detached(
                        iv.into(),
                        &[],
                        &mut self.output,
                        tag.into(),
                    ),
                    Gcm::Iv16(cipher) => cipher.decrypt_in_place_detached(
                        iv.into(),
                        &[],
                        &mut self.output,
                        tag.into(),
                    ),
                };
                if decrypted.is_err() {
                    return false;
                }
                if let Some(window) = replay_window {
                    window.record(sequence_number);
                }
                true
            }
            ALGORITHM_AES_CBC => {
                let decryptor = match &mut self.cbc_decryptor {
                    Some(decryptor) if flags & CIPHER_FLAG_RESET_IV == 0 => decryptor,
                    slot => {
                        let Some(iv) = iv.get(..16) else {
                            return false;
                        };
                        self.pending.clear();
                        slot.insert(cbc::Decryptor::new(
                            (&*self.cbc_key.get_or_insert(*key)).into(),
                            iv.into(),
                        ))
                    }
                };
                self.output.append(&mut self.pending);
                self.output.extend_from_slice(input);
                let whole_blocks_length = self.output.len().saturating_sub(1) / 16 * 16;
                self.pending
                    .extend(self.output.drain(whole_blocks_length..));
                for block in self.output.as_chunks_mut::<16>().0 {
                    decryptor.decrypt_block_mut(block.into());
                }
                *output_length = self.output.len() as c_int;
                if flags & CIPHER_FLAG_FINISH != 0 {
                    if self.pending.len() != 16 {
                        return false;
                    }
                    decryptor.decrypt_block_mut(self.pending.as_mut_slice().into());
                    let padding = self.pending[15] as usize;
                    if !(1..=16).contains(&padding)
                        || self.pending[16 - padding..]
                            .iter()
                            .any(|&byte| byte as usize != padding)
                    {
                        return false;
                    }
                    self.output.extend_from_slice(&self.pending[..16 - padding]);
                    self.pending.clear();
                    *output_length = self.output.len() as c_int;
                }
                true
            }
            _ => false,
        }
    }
}

unsafe fn get_slice<'a>(data: *const u8, length: c_int) -> &'a [u8] {
    if data.is_null() {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data, usize::try_from(length).unwrap_or(0)) }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn PltCreateCryptoContext(replay_window_count: u8) -> *mut CryptoContext {
    Box::into_raw(Box::new(CryptoContext {
        replay_windows: vec![ReplayWindow::default(); replay_window_count as usize],
        ..Default::default()
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltDestroyCryptoContext(ctx: *mut CryptoContext) {
    if !ctx.is_null() {
        drop(unsafe { Box::from_raw(ctx) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltEncryptMessage(
    ctx: *mut CryptoContext,
    algorithm: c_int,
    flags: c_int,
    key: *const u8,
    _key_length: c_int,
    iv: *const u8,
    iv_length: c_int,
    tag: *mut u8,
    tag_length: c_int,
    input_data: *const u8,
    input_data_length: c_int,
    output_data: *mut u8,
    output_data_length: *mut c_int,
) -> bool {
    unsafe {
        let ctx = &mut *ctx;
        let tag = if tag.is_null() {
            &mut []
        } else {
            slice::from_raw_parts_mut(tag, usize::try_from(tag_length).unwrap_or(0))
        };
        let succeeded = ctx.encrypt_message(
            algorithm,
            flags,
            &*key.cast(),
            get_slice(iv, iv_length),
            tag,
            get_slice(input_data, input_data_length),
            &mut *output_data_length,
        );
        ptr::copy_nonoverlapping(ctx.output.as_ptr(), output_data, ctx.output.len());
        succeeded
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltDecryptMessage(
    ctx: *mut CryptoContext,
    algorithm: c_int,
    flags: c_int,
    replay_window_index: u8,
    sequence_number: c_uint,
    key: *const u8,
    _key_length: c_int,
    iv: *const u8,
    iv_length: c_int,
    tag: *const u8,
    tag_length: c_int,
    input_data: *const u8,
    input_data_length: c_int,
    output_data: *mut u8,
    output_data_length: *mut c_int,
) -> bool {
    unsafe {
        let ctx = &mut *ctx;
        let succeeded = ctx.decrypt_message(
            algorithm,
            flags,
            replay_window_index,
            sequence_number,
            &*key.cast(),
            get_slice(iv, iv_length),
            get_slice(tag, tag_length),
            get_slice(input_data, input_data_length),
            &mut *output_data_length,
        );
        ptr::copy_nonoverlapping(ctx.output.as_ptr(), output_data, ctx.output.len());
        succeeded
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltGenerateRandomData(data: *mut u8, length: c_int) {
    if let Ok(length @ 1..) = usize::try_from(length) {
        getrandom::getrandom(unsafe { slice::from_raw_parts_mut(data, length) })
            .expect("OS random source failed");
    }
}
