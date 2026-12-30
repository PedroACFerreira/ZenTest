//! 4-lane 64 B/iter `wyhash`/`rapidhash`-style non-cryptographic hashing (`fast_hash64`,
//! single-pass `fast_hash128`, `CommutativeHash128`), 8-lane superscalar NH-SipHash,
//! SipHash-2-4 MACs, and lock-free cached OS CSPRNG `0600` key management (`ztest.key`).

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Path,
    sync::OnceLock,
    time::Duration,
};

use crate::sys::{
    atomic_replace_file, cache_base_dir_ref, create_private_dir_all, le_u64, open_private_rw,
    open_private_temp, try_lock_bounded,
};

#[inline(always)]
pub(crate) const fn mix64(mut h: u64) -> u64 {
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

const K0: u64 = 0xa076_1d64_78bd_642f;
const K1: u64 = 0xe703_7ed1_a0b4_28db;
const K2: u64 = 0x8ebc_6af0_9c88_c6e3;
const K3: u64 = 0x5899_65cc_7537_4cc3;
const LANE_K: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline(always)]
pub(crate) fn fold_mul128(a: u64, b: u64) -> u64 {
    let p = (a as u128).wrapping_mul(b as u128);
    (p as u64) ^ ((p >> 64) as u64)
}

#[inline(always)]
fn read_small_le(bytes: &[u8]) -> (u64, u64) {
    let len = bytes.len();
    if len >= 4 {
        let a = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as u64;
        let b = u32::from_le_bytes(bytes[len - 4..len].try_into().unwrap()) as u64;
        ((a << 32) | b, 0)
    } else if len > 0 {
        let b0 = bytes[0] as u64;
        let bm = bytes[len >> 1] as u64;
        let b1 = bytes[len - 1] as u64;
        ((b0 << 16) | (bm << 8) | b1, 0)
    } else {
        (0, 0)
    }
}

/// Ultra-fast 4-lane `64 B/iter` `rapidhash`-style folded 128-bit multiply hash.
/// Consumes 16 bytes per `mulx` across 4 independent superscalar lanes (`~25+ GiB/s`)
/// with zero serial `mix64` lane-initialization/reduction chains!
#[inline]
pub(crate) fn fast_hash128_seeded(bytes: &[u8], seed: u64) -> (u64, u64) {
    let len = bytes.len();
    let mut s0 = seed ^ fold_mul128(seed ^ K0, K1) ^ (len as u64);
    if len <= 16 {
        let (a, b) = if len >= 8 {
            (le_u64(bytes, 0), le_u64(bytes, len - 8))
        } else {
            read_small_le(bytes)
        };
        let lo = fold_mul128(a ^ s0, b ^ K1 ^ (len as u64));
        let hi = fold_mul128(b ^ s0.rotate_left(29), a ^ K2 ^ (len as u64));
        return (lo, hi);
    }

    let mut s1 = s0 ^ K1;
    let mut s2 = s0 ^ K2;
    let mut s3 = s0 ^ K3;
    let mut p = bytes;

    while p.len() >= 64 {
        s0 = fold_mul128(le_u64(p, 0) ^ s0, le_u64(p, 8) ^ K0);
        s1 = fold_mul128(le_u64(p, 16) ^ s1, le_u64(p, 24) ^ K1);
        s2 = fold_mul128(le_u64(p, 32) ^ s2, le_u64(p, 40) ^ K2);
        s3 = fold_mul128(le_u64(p, 48) ^ s3, le_u64(p, 56) ^ K3);
        p = &p[64..];
    }
    if p.len() >= 32 {
        s0 = fold_mul128(le_u64(p, 0) ^ s0, le_u64(p, 8) ^ K0);
        s1 = fold_mul128(le_u64(p, 16) ^ s1, le_u64(p, 24) ^ K1);
        p = &p[32..];
    }
    if p.len() >= 16 {
        s2 = fold_mul128(le_u64(p, 0) ^ s2, le_u64(p, 8) ^ K2);
    }
    // Overlapping final 16 bytes from `bytes[len - 16..len]` (`len > 16` guaranteed here!)
    let tail_a = le_u64(bytes, len - 16);
    let tail_b = le_u64(bytes, len - 8);
    s3 = fold_mul128(tail_a ^ s3, tail_b ^ K3);

    let m0 = fold_mul128(s0 ^ s2, K0 ^ (len as u64));
    let m1 = fold_mul128(s1 ^ s3, K1 ^ (len as u64).rotate_left(32));
    let lo = fold_mul128(m0 ^ m1, K2);
    let hi = fold_mul128(m1 ^ m0.rotate_left(31), K3);
    (lo, hi)
}

#[inline]
pub(crate) fn fast_hash64_seeded(bytes: &[u8], seed: u64) -> u64 {
    fast_hash128_seeded(bytes, seed).0
}

#[inline]
pub(crate) fn fast_hash64(bytes: &[u8]) -> u64 {
    fast_hash128_seeded(bytes, 0).0
}

#[inline]
pub(crate) fn fast_hash128(bytes: &[u8]) -> u128 {
    let (lo, hi) = fast_hash128_seeded(bytes, 0);
    (lo as u128) | ((hi as u128) << 64)
}

/// Zero-allocation, order-independent 128-bit multiset accumulator for environment variables
/// and directory-tree entries (single memory pass per key/value/filename!).
#[derive(Clone, Copy, Default)]
pub(crate) struct CommutativeHash128 {
    sum_lo: u64,
    sum_hi: u64,
    xor_lo: u64,
    xor_hi: u64,
    count: u64,
}

impl CommutativeHash128 {
    #[inline]
    pub(crate) fn insert_u128(&mut self, item: u128) {
        let lo = mix64(item as u64 ^ K0);
        let hi = mix64(((item >> 64) as u64) ^ K1);
        self.sum_lo = self.sum_lo.wrapping_add(lo);
        self.sum_hi = self.sum_hi.wrapping_add(hi.wrapping_add(u64::from(self.sum_lo < lo)));
        self.xor_lo ^= lo.rotate_left(17) ^ hi;
        self.xor_hi ^= hi.rotate_left(41) ^ lo;
        self.count = self.count.wrapping_add(1);
    }

    #[inline]
    pub(crate) fn insert_kv(&mut self, k: &[u8], v: &[u8]) {
        let (kh0, kh1) = fast_hash128_seeded(k, 0x1111_2222_3333_4444);
        let (vh0, vh1) = fast_hash128_seeded(v, kh0);
        let lo = fold_mul128(kh0 ^ (k.len() as u64), vh0 ^ LANE_K);
        let hi = fold_mul128(kh1 ^ (v.len() as u64), vh1 ^ 0xbf58_476d_1ce4_e5b9);
        self.insert_u128((lo as u128) | ((hi as u128) << 64));
    }

    #[inline]
    pub(crate) fn insert_fs_entry(
        &mut self,
        parent_hash: u64,
        name: &[u8],
        kind_tag: u64,
        a: u64,
        b: u64,
        c: u64,
    ) {
        let (nh0, nh1) = fast_hash128_seeded(name, parent_hash ^ kind_tag);
        let lo = mix64(
            fold_mul128(nh0 ^ a, b ^ K0)
                .wrapping_add(fold_mul128(c, kind_tag ^ 0x94d0_49bb_1331_11eb)),
        );
        let hi = mix64(
            fold_mul128(nh1 ^ b, c ^ K1)
                .wrapping_add(fold_mul128(a, kind_tag.rotate_left(13) ^ LANE_K)),
        );
        self.insert_u128((lo as u128) | ((hi as u128) << 64));
    }

    #[inline]
    pub(crate) fn finish(self, domain_salt: u64) -> u128 {
        let a = mix64(self.sum_lo ^ self.xor_lo ^ self.count ^ domain_salt);
        let b = mix64(
            self.sum_hi
                ^ self.xor_hi
                ^ self.count.rotate_left(32)
                ^ domain_salt.wrapping_mul(LANE_K),
        );
        let lo = mix64(a ^ b.rotate_left(23));
        let hi = mix64(b ^ a.rotate_left(37));
        (lo as u128) | ((hi as u128) << 64)
    }
}

#[inline(always)]
fn nh_acc(s: u64, rot: u32, w0: u64, k_lo: u64, w1: u64, k_hi: u64) -> u64 {
    s.rotate_left(rot).wrapping_add(fold_mul128(w0.wrapping_add(s ^ k_lo), w1.wrapping_add(k_hi)))
}

/// 8-lane 64-byte superscalar NH-style multiply-fold hash keyed from `secret` and finalized via SipHash-2-4.
pub(crate) fn keyed_fast_hash64(secret: &[u8; 32], bytes: &[u8]) -> u64 {
    let k0 = le_u64(secret, 0) ^ K0;
    let k1 = le_u64(secret, 8) ^ K1;
    let k2 = le_u64(secret, 16) ^ K2;
    let k3 = le_u64(secret, 24) ^ K3;
    let k4 = k0.rotate_left(29).wrapping_add(0x1d8e_4e27_c47d_124f);
    let k5 = k1.rotate_left(31).wrapping_add(LANE_K);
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
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        s1 = s1.rotate_left(19).wrapping_add(fold_mul128(
            u64::from_le_bytes(tail).wrapping_add(s1 ^ k1),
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

#[inline]
pub(crate) fn sign_domain_body(magic: &[u8; 8], body: &[u8]) -> Option<[u8; 8]> {
    let secret = cache_secret()?;
    Some(body_mac_tag(&secret, magic, body).to_le_bytes())
}

#[inline]
pub(crate) fn verify_domain_body(magic: &[u8; 8], body: &[u8], tag: &[u8; 8]) -> bool {
    let Some(secret) = cache_secret() else { return false };
    let expected = body_mac_tag(&secret, magic, body).to_le_bytes();
    let mut diff = 0u8;
    for i in 0..8 {
        diff |= expected[i] ^ tag[i];
    }
    diff == 0
}

fn fill_os_csprng(fresh: &mut [u8; 32]) -> bool {
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::getrandom(fresh.as_mut_ptr().cast(), 32, 0) == 32 && *fresh != [0u8; 32] {
            return true;
        }
    }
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

/// Lock-free `OnceLock` secret lookup on the hot path (`1` atomic load after initialization!).
#[inline]
pub(crate) fn cache_secret() -> Option<[u8; 32]> {
    static SECRET: OnceLock<Option<[u8; 32]>> = OnceLock::new();
    *SECRET.get_or_init(|| {
        let base = cache_base_dir_ref()?;
        load_or_init_secret_in_dir(base)
    })
}

#[cfg(unix)]
#[inline]
#[allow(clippy::needless_bool)]
fn is_symlink_open_errno(raw: Option<i32>) -> bool {
    let Some(code) = raw else { return false };
    if code == libc::ELOOP {
        return true;
    }
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    if code == libc::EMLINK {
        return true;
    }
    #[cfg(target_os = "netbsd")]
    if code == libc::EFTYPE {
        return true;
    }
    false
}

fn load_or_init_secret_in_dir(dir: &Path) -> Option<[u8; 32]> {
    enum State {
        Valid([u8; 32]),
        Missing,
        Invalid,
        Transient,
    }
    let key_path = dir.join("ztest.key");
    let read_existing = |kp: &Path| -> State {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        let mut f = match opts.open(kp) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return State::Missing,
            #[cfg(unix)]
            Err(e) if is_symlink_open_errno(e.raw_os_error()) => return State::Invalid,
            // Transient `EACCES` (e.g. concurrent permission tighten) must NOT wipe existing caches!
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
    match read_existing(&key_path) {
        State::Valid(existing) => Some(existing),
        State::Transient => None,
        State::Missing | State::Invalid => {
            create_private_dir_all(dir).ok()?;
            let lock_file = open_private_rw(&dir.join("ztest.key.lock"), false).ok()?;
            if !try_lock_bounded(&lock_file, Duration::from_secs(3)) {
                return valid_opt(read_existing(&key_path));
            }
            let rechecked = match read_existing(&key_path) {
                State::Valid(v) => Some(v),
                State::Transient => None,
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
            rechecked
        }
    }
}
