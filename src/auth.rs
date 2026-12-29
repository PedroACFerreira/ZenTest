//! Fast non-cryptographic mixing (`mix64`, `fnv1a_128`, `fast_hash64`), 8-lane superscalar
//! NH-SipHash, SipHash-2-4 MACs, and OS CSPRNG per-user `0600` key management (`ztest.key`).

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::sys::{
    atomic_replace_file, cache_base_dir, create_private_dir_all, le_u64, open_private_rw,
    open_private_temp,
};

#[inline(always)]
pub(crate) const fn mix64(mut h: u64) -> u64 {
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[inline]
pub(crate) fn fnv1a_128(bytes: &[u8]) -> u128 {
    let mut h: u128 = 0x6c62272e07bb014262b821756295c58d;
    for &b in bytes {
        h = (h ^ (b as u128)).wrapping_mul(0x0000000001000000000000000000013b);
    }
    h
}

const LANE_K: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline(always)]
fn fold_mul128(a: u64, b: u64) -> u64 {
    let p = (a as u128).wrapping_mul(b as u128);
    (p as u64) ^ ((p >> 64) as u64)
}

#[inline(always)]
fn tail_u64(rem: &[u8]) -> u64 {
    let mut tail = [0u8; 8];
    tail[..rem.len()].copy_from_slice(rem);
    u64::from_le_bytes(tail)
}

#[inline]
pub(crate) fn fast_hash64(bytes: &[u8]) -> u64 {
    if bytes.len() < 64 {
        let mut s = LANE_K ^ (bytes.len() as u64);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for ch in chunks {
            s = fold_mul128(s ^ u64::from_le_bytes(*ch), 0xbf58_476d_1ce4_e5b9);
        }
        if !rem.is_empty() {
            s = fold_mul128(s ^ tail_u64(rem), 0x94d0_49bb_1331_11eb);
        }
        return mix64(s);
    }
    let mut lanes = [1, 2, 3, 4, 5, 6, 7, 8].map(|i: u64| mix64(LANE_K.wrapping_mul(i)));
    let step = |l: u64, w: u64| {
        let x = (l ^ w).wrapping_mul(LANE_K);
        x ^ (x >> 32)
    };
    let (blocks, rest) = bytes.as_chunks::<64>();
    for b in blocks {
        for (i, lane) in lanes.iter_mut().enumerate() {
            *lane = step(*lane, le_u64(b, i * 8));
        }
    }
    let (chunks, rem) = rest.as_chunks::<8>();
    for (i, ch) in chunks.iter().enumerate() {
        lanes[i & 7] = step(lanes[i & 7], u64::from_le_bytes(*ch));
    }
    if !rem.is_empty() {
        let idx = chunks.len() & 7;
        lanes[idx] = step(lanes[idx], tail_u64(rem));
    }
    lanes.iter().fold(LANE_K ^ (bytes.len() as u64), |h, &l| mix64(h ^ l))
}

#[inline(always)]
fn nh_acc(s: u64, rot: u32, w0: u64, k_lo: u64, w1: u64, k_hi: u64) -> u64 {
    s.rotate_left(rot).wrapping_add(fold_mul128(w0.wrapping_add(s ^ k_lo), w1.wrapping_add(k_hi)))
}

/// 8-lane 64-byte superscalar NH-style multiply-fold hash keyed from `secret` and finalized via SipHash-2-4.
pub(crate) fn keyed_fast_hash64(secret: &[u8; 32], bytes: &[u8]) -> u64 {
    let k0 = le_u64(secret, 0) ^ 0xa076_1d64_78bd_642f;
    let k1 = le_u64(secret, 8) ^ 0xe703_7ed1_a0b4_28db;
    let k2 = le_u64(secret, 16) ^ 0x8ebc_6af0_9c88_c6e3;
    let k3 = le_u64(secret, 24) ^ 0x5899_65cc_7537_4cc3;
    let k4 = k0.rotate_left(29).wrapping_add(0x1d8e_4e27_c47d_124f);
    let k5 = k1.rotate_left(31).wrapping_add(0x9e37_79b9_7f4a_7c15);
    let k6 = k2.rotate_left(37).wrapping_add(0xbf58_476d_1ce4_e5b9);
    let k7 = k3.rotate_left(43).wrapping_add(0x94d0_49bb_1331_11eb);

    let mut s0 = k0 ^ (bytes.len() as u64);
    let (mut s1, mut s2, mut s3) = (k1.rotate_left(17), k2.rotate_left(33), k3.rotate_left(49));

    let (blocks, rest) = bytes.as_chunks::<64>();
    for b in blocks {
        s0 = nh_acc(s0, 29, le_u64(b, 0), k0, le_u64(b, 8), k4);
        s1 = nh_acc(s1, 31, le_u64(b, 16), k1, le_u64(b, 24), k5);
        s2 = nh_acc(s2, 37, le_u64(b, 32), k2, le_u64(b, 40), k6);
        s3 = nh_acc(s3, 43, le_u64(b, 48), k3, le_u64(b, 56), k7);
    }
    let (chunks, rem) = rest.as_chunks::<8>();
    for (i, ch) in chunks.iter().enumerate() {
        let w = u64::from_le_bytes(*ch);
        s0 = s0
            .rotate_left(23)
            .wrapping_add(fold_mul128(w.wrapping_add(s0 ^ k0), [k4, k5, k6, k7][i & 3]));
    }
    if !rem.is_empty() {
        s1 = s1.rotate_left(19).wrapping_add(fold_mul128(
            tail_u64(rem).wrapping_add(s1 ^ k1),
            k7 ^ ((rem.len() as u64) << 56),
        ));
    }
    let mut out = [0u8; 40];
    for (i, v) in [s0, s1, s2, s3, bytes.len() as u64].into_iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    siphash24_keyed(secret, &out)
}

/// Keyed SipHash-2-4 over arbitrary bytes.
pub(crate) fn siphash24_keyed(secret: &[u8; 32], data: &[u8]) -> u64 {
    let k0 = le_u64(secret, 0) ^ le_u64(secret, 16).rotate_left(17);
    let k1 = le_u64(secret, 8) ^ le_u64(secret, 24).rotate_left(31);
    let mut v0 = 0x736f6d6570736575u64 ^ k0;
    let mut v1 = 0x646f72616e646f6du64 ^ k1;
    let mut v2 = 0x6c7967656e657261u64 ^ k0;
    let mut v3 = 0x7465646279746573u64 ^ k1;

    macro_rules! sipround {
        ($n:literal) => {
            for _ in 0..$n {
                v0 = v0.wrapping_add(v1);
                v1 = v1.rotate_left(13) ^ v0;
                v0 = v0.rotate_left(32);
                v2 = v2.wrapping_add(v3);
                v3 = v3.rotate_left(16) ^ v2;
                v0 = v0.wrapping_add(v3);
                v3 = v3.rotate_left(21) ^ v0;
                v2 = v2.wrapping_add(v1);
                v1 = v1.rotate_left(17) ^ v2;
                v2 = v2.rotate_left(32);
            }
        };
    }

    let (chunks, rem) = data.as_chunks::<8>();
    for ch in chunks {
        let m = u64::from_le_bytes(*ch);
        v3 ^= m;
        sipround!(2);
        v0 ^= m;
    }
    let last = rem
        .iter()
        .enumerate()
        .fold(((data.len() & 0xff) as u64) << 56, |acc, (i, &b)| acc | ((b as u64) << (i * 8)));
    v3 ^= last;
    sipround!(2);
    v0 ^= last;
    v2 ^= 0xff;
    sipround!(4);
    v0 ^ v1 ^ v2 ^ v3
}

/// Computes an authenticated 64-bit MAC tag for `(magic_domain, body)` under `secret`.
#[inline]
pub(crate) fn body_mac_tag(secret: &[u8; 32], magic: &[u8; 8], body: &[u8]) -> u64 {
    let mut msg = [0u8; 16];
    msg[0..8].copy_from_slice(magic);
    msg[8..16].copy_from_slice(&keyed_fast_hash64(secret, body).to_le_bytes());
    siphash24_keyed(secret, &msg)
}

static SECRET_CACHE: Mutex<Option<(PathBuf, [u8; 32])>> = Mutex::new(None);

fn fill_os_csprng(fresh: &mut [u8; 32]) -> bool {
    #[cfg(unix)]
    {
        OpenOptions::new()
            .read(true)
            .open("/dev/urandom")
            .is_ok_and(|mut u| u.read_exact(fresh).is_ok() && *fresh != [0u8; 32])
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(h: *mut core::ffi::c_void, p: *mut u8, n: u32, f: u32) -> i32;
        }
        let st = unsafe { BCryptGenRandom(std::ptr::null_mut(), fresh.as_mut_ptr(), 32, 2) };
        st == 0 && *fresh != [0u8; 32]
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = fresh;
        false
    }
}

/// Loads or atomically initializes `~/.cache/ztest/ztest.key` (`0600`, 32 CSPRNG bytes).
pub(crate) fn cache_secret() -> Option<[u8; 32]> {
    let base = cache_base_dir()?;
    cache_secret_in_dir(&base)
}

pub(crate) fn cache_secret_in_dir(dir: &Path) -> Option<[u8; 32]> {
    enum State {
        Valid([u8; 32]),
        Missing,
        Invalid,
        Transient,
    }
    if let Ok(g) = SECRET_CACHE.lock()
        && let Some((ref d, k)) = *g
        && d == dir
    {
        return Some(k);
    }
    let key_path = dir.join("ztest.key");
    let read_existing = |kp: &Path| -> State {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let mut f = match opts.open(kp) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return State::Missing,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return State::Invalid,
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return State::Invalid,
            Err(_) => return State::Transient,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Ok(m) = f.metadata() else { return State::Transient };
            if !m.is_file()
                || m.len() != 32
                || m.uid() != crate::sys::euid()
                || (m.permissions().mode() & 0o077) != 0
            {
                return State::Invalid;
            }
        }
        #[cfg(not(unix))]
        if !f.metadata().is_ok_and(|m| m.is_file() && m.len() == 32) {
            return State::Invalid;
        }
        let mut k = [0u8; 32];
        match f.read_exact(&mut k) {
            Ok(()) if k != [0u8; 32] => State::Valid(k),
            Ok(()) => State::Invalid,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => State::Invalid,
            Err(_) => State::Transient,
        }
    };
    let valid_opt = |s| if let State::Valid(v) = s { Some(v) } else { None };
    let k = match read_existing(&key_path) {
        State::Valid(existing) => existing,
        State::Transient => return None,
        State::Missing | State::Invalid => {
            create_private_dir_all(dir).ok()?;
            let lock_file = open_private_rw(&dir.join("ztest.key.lock"), false).ok()?;
            let dl = Instant::now() + Duration::from_secs(2);
            while lock_file.try_lock().is_err() {
                if Instant::now() >= dl {
                    return valid_opt(read_existing(&key_path));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let rechecked = match read_existing(&key_path) {
                State::Valid(v) => Some(v),
                State::Transient => return None,
                state @ (State::Missing | State::Invalid) => {
                    let mut fresh = [0u8; 32];
                    if !fill_os_csprng(&mut fresh) {
                        return None;
                    }
                    let (mut f, tmp) = open_private_temp(&key_path, "key").ok()?;
                    if f.write_all(&fresh).is_err() || f.sync_data().is_err() {
                        drop(f);
                        let _ = fs::remove_file(&tmp);
                        return None;
                    }
                    drop(f);
                    if matches!(state, State::Invalid) {
                        let _ = atomic_replace_file(&tmp, &key_path);
                    } else if let Err(e) = fs::hard_link(&tmp, &key_path)
                        && e.kind() != ErrorKind::AlreadyExists
                        && !key_path.exists()
                    {
                        let _ = atomic_replace_file(&tmp, &key_path);
                    }
                    let _ = fs::remove_file(&tmp);
                    valid_opt(read_existing(&key_path))
                }
            };
            drop(lock_file);
            rechecked?
        }
    };
    if let Ok(mut g) = SECRET_CACHE.lock() {
        *g = Some((dir.to_path_buf(), k));
    }
    Some(k)
}
