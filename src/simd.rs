//! Architecture-tuned SIMD (`x86_64` AVX-512BW 64B / AVX2 32B / SSE2 16B, `aarch64` NEON 16B,
//! scalar fallback) leaf batch line classifier and zero-rescan \(O(N)\) ANSI/CR stripper.

#[cfg(target_arch = "x86_64")]
use std::sync::atomic::{AtomicU8, Ordering};

pub(crate) const LINE_BATCH_CAP: usize = 128;
pub(crate) const SCAN_WINDOW_MAX: usize = 32_768;
pub(crate) const NO_CTL: u16 = u16::MAX;
pub(crate) const FLAG_HAS_HI: u16 = 1 << 0;
pub(crate) const FLAG_HAS_CR: u16 = 1 << 1;
pub(crate) const FLAG_HAS_BS_BEL: u16 = 1 << 2;

/// Compact 8-byte descriptor for a `\n`-terminated line within a `<= 32 KiB` window.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct LineDesc {
    pub start: u16,
    pub end: u16,
    /// Offset relative to `start` of the first `0x1b | \r | 0x08 | 0x07` byte, or `NO_CTL`.
    pub first_ctl: u16,
    /// Bit 0: `>= 0x80`; Bit 1: `\r`; Bit 2: `0x08 | 0x07`.
    pub flags: u16,
}

#[cfg(target_arch = "x86_64")]
static X86_LEVEL: AtomicU8 = AtomicU8::new(0);

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn x86_simd_level() -> u8 {
    let lv = X86_LEVEL.load(Ordering::Relaxed);
    if lv != 0 {
        return lv;
    }
    let detected = if std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
    {
        3
    } else if std::arch::is_x86_feature_detected!("avx2") {
        2
    } else {
        1
    };
    X86_LEVEL.store(detected, Ordering::Relaxed);
    detected
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline(always)]
unsafe fn neon_nibble_mask(eq: core::arch::aarch64::uint8x16_t) -> u64 {
    use core::arch::aarch64::*;
    unsafe { vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(eq)))) }
}

/// Finds the first occurrence of `needle` in `buf`.
#[inline(always)]
pub(crate) fn find_byte(buf: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if buf.len() >= 256 {
            use core::arch::x86_64::*;
            let vn = unsafe { _mm_set1_epi8(needle as i8) };
            let ptr = buf.as_ptr();
            let mut off = 0usize;
            while off < 128 {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(off).cast()) };
                let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
                if mask != 0 {
                    return Some(off + mask.trailing_zeros() as usize);
                }
                off += 16;
            }
            return match x86_simd_level() {
                3 => unsafe { find_byte_avx512bw(&buf[128..], needle) }.map(|r| 128 + r),
                2 => unsafe { find_byte_avx2(&buf[128..], needle) }.map(|r| 128 + r),
                _ => unsafe { find_byte_sse2(&buf[128..], needle) }.map(|r| 128 + r),
            };
        }
        unsafe { find_byte_sse2(buf, needle) }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        unsafe { find_byte_neon(buf, needle) }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        buf.iter().position(|&b| b == needle)
    }
}

/// Finds the last occurrence of `needle` in `buf` (SIMD reverse scan on `x86_64` & `aarch64`).
#[inline(always)]
pub(crate) fn rfind_byte(buf: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { rfind_byte_sse2(buf, needle) }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        unsafe { rfind_byte_neon(buf, needle) }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        buf.iter().rposition(|&b| b == needle)
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline]
unsafe fn rfind_byte_neon(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::aarch64::*;
    let vn = unsafe { vdupq_n_u8(needle) };
    let ptr = buf.as_ptr();
    let mut end = buf.len();
    while end >= 16 {
        let off = end - 16;
        let m = unsafe { neon_nibble_mask(vceqq_u8(vld1q_u8(ptr.add(off)), vn)) };
        if m != 0 {
            return Some(off + 15 - ((m.leading_zeros() >> 2) as usize));
        }
        end = off;
    }
    if buf.len() >= 16 && end > 0 {
        let m = unsafe { neon_nibble_mask(vceqq_u8(vld1q_u8(ptr), vn)) };
        return (m != 0).then(|| 15 - ((m.leading_zeros() >> 2) as usize));
    }
    buf[..end].iter().rposition(|&b| b == needle)
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn rfind_byte_sse2(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    let vn = unsafe { _mm_set1_epi8(needle as i8) };
    let ptr = buf.as_ptr();
    let mut end = buf.len();
    while end >= 16 {
        let off = end - 16;
        let m =
            unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(off).cast()), vn)) }
                as u16;
        if m != 0 {
            return Some(off + 15 - (m.leading_zeros() as usize));
        }
        end = off;
    }
    if buf.len() >= 16 && end > 0 {
        debug_assert!(buf.len() >= 16);
        let m =
            unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_loadu_si128(ptr.cast()), vn)) } as u16;
        return (m != 0).then(|| 15 - (m.leading_zeros() as usize));
    }
    buf[..end].iter().rposition(|&b| b == needle)
}

#[inline(always)]
pub(crate) fn find_newline(buf: &[u8]) -> Option<usize> {
    find_byte(buf, b'\n')
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn find_byte_avx512bw(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    debug_assert!(buf.len() >= 64);
    let vn = _mm512_set1_epi8(needle as i8);
    let mut off = 0usize;
    while off + 64 <= buf.len() {
        let mask: u64 =
            _mm512_cmpeq_epi8_mask(unsafe { _mm512_loadu_si512(buf.as_ptr().add(off).cast()) }, vn);
        if mask != 0 {
            return Some(off + mask.trailing_zeros() as usize);
        }
        off += 64;
    }
    if off < buf.len() {
        debug_assert!(buf.len() >= 64);
        let tail_off = buf.len() - 64;
        let mask: u64 = _mm512_cmpeq_epi8_mask(
            unsafe { _mm512_loadu_si512(buf.as_ptr().add(tail_off).cast()) },
            vn,
        );
        return (mask != 0).then(|| tail_off + mask.trailing_zeros() as usize);
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_byte_avx2(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    debug_assert!(buf.len() >= 32);
    let vn = _mm256_set1_epi8(needle as i8);
    let mut off = 0usize;
    while off + 32 <= buf.len() {
        let chunk = unsafe { _mm256_loadu_si256(buf.as_ptr().add(off).cast()) };
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, vn)) as u32;
        if mask != 0 {
            return Some(off + mask.trailing_zeros() as usize);
        }
        off += 32;
    }
    if off < buf.len() {
        debug_assert!(buf.len() >= 32);
        let tail_off = buf.len() - 32;
        let chunk = unsafe { _mm256_loadu_si256(buf.as_ptr().add(tail_off).cast()) };
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, vn)) as u32;
        if mask != 0 {
            return Some(tail_off + mask.trailing_zeros() as usize);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn find_byte_sse2(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    let vn = unsafe { _mm_set1_epi8(needle as i8) };
    let mut off = 0usize;
    while off + 16 <= buf.len() {
        let chunk = unsafe { _mm_loadu_si128(buf.as_ptr().add(off).cast()) };
        let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
        if mask != 0 {
            return Some(off + mask.trailing_zeros() as usize);
        }
        off += 16;
    }
    if buf.len() >= 16 && off < buf.len() {
        debug_assert!(buf.len() >= 16);
        let tail_off = buf.len() - 16;
        let chunk = unsafe { _mm_loadu_si128(buf.as_ptr().add(tail_off).cast()) };
        let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
        return (mask != 0).then(|| tail_off + mask.trailing_zeros() as usize);
    }
    buf[off..].iter().position(|&b| b == needle).map(|r| off + r)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline]
unsafe fn find_byte_neon(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::aarch64::*;
    let vn = unsafe { vdupq_n_u8(needle) };
    let mut off = 0usize;
    while off + 16 <= buf.len() {
        let m = unsafe { neon_nibble_mask(vceqq_u8(vld1q_u8(buf.as_ptr().add(off)), vn)) };
        if m != 0 {
            return Some(off + ((m.trailing_zeros() >> 2) as usize));
        }
        off += 16;
    }
    if buf.len() >= 16 && off < buf.len() {
        let tail_off = buf.len() - 16;
        let m = unsafe { neon_nibble_mask(vceqq_u8(vld1q_u8(buf.as_ptr().add(tail_off)), vn)) };
        return (m != 0).then(|| tail_off + ((m.trailing_zeros() >> 2) as usize));
    }
    buf[off..].iter().position(|&b| b == needle).map(|r| off + r)
}

#[inline(always)]
pub(crate) fn first_control_byte(line: &[u8]) -> Option<usize> {
    if line.first() == Some(&0x1b) {
        return Some(0);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if line.len() >= 256 {
            return match x86_simd_level() {
                3 => unsafe { first_control_avx512bw(line) },
                2 => unsafe { first_control_avx2(line) },
                _ => unsafe { first_control_sse2(line) },
            };
        }
        unsafe { first_control_sse2(line) }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        unsafe { first_control_neon(line) }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        first_control_scalar(line)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn first_control_avx512bw(line: &[u8]) -> Option<usize> {
    use core::arch::x86_64::*;
    debug_assert!(line.len() >= 64);
    let (vesc, vcr, vbs, vbel) = (
        _mm512_set1_epi8(0x1b),
        _mm512_set1_epi8(0x0d),
        _mm512_set1_epi8(0x08),
        _mm512_set1_epi8(0x07),
    );
    let mut off = 0usize;
    while off + 64 <= line.len() {
        let v = unsafe { _mm512_loadu_si512(line.as_ptr().add(off).cast()) };
        let m = _mm512_cmpeq_epi8_mask(v, vesc)
            | _mm512_cmpeq_epi8_mask(v, vcr)
            | _mm512_cmpeq_epi8_mask(v, vbs)
            | _mm512_cmpeq_epi8_mask(v, vbel);
        if m != 0 {
            return Some(off + m.trailing_zeros() as usize);
        }
        off += 64;
    }
    if off < line.len() {
        debug_assert!(line.len() >= 64);
        let tail_off = line.len() - 64;
        let v = unsafe { _mm512_loadu_si512(line.as_ptr().add(tail_off).cast()) };
        let m = _mm512_cmpeq_epi8_mask(v, vesc)
            | _mm512_cmpeq_epi8_mask(v, vcr)
            | _mm512_cmpeq_epi8_mask(v, vbs)
            | _mm512_cmpeq_epi8_mask(v, vbel);
        if m != 0 {
            return Some(tail_off + m.trailing_zeros() as usize);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn first_control_avx2(line: &[u8]) -> Option<usize> {
    use core::arch::x86_64::*;
    debug_assert!(line.len() >= 32);
    let (vesc, vcr, vbs, vbel) = (
        _mm256_set1_epi8(0x1b),
        _mm256_set1_epi8(0x0d),
        _mm256_set1_epi8(0x08),
        _mm256_set1_epi8(0x07),
    );
    let mut off = 0usize;
    while off + 32 <= line.len() {
        let v = unsafe { _mm256_loadu_si256(line.as_ptr().add(off).cast()) };
        let m1 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vesc), _mm256_cmpeq_epi8(v, vcr));
        let m2 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vbs), _mm256_cmpeq_epi8(v, vbel));
        let mask = _mm256_movemask_epi8(_mm256_or_si256(m1, m2)) as u32;
        if mask != 0 {
            return Some(off + mask.trailing_zeros() as usize);
        }
        off += 32;
    }
    if off < line.len() {
        debug_assert!(line.len() >= 32);
        let tail_off = line.len() - 32;
        let v = unsafe { _mm256_loadu_si256(line.as_ptr().add(tail_off).cast()) };
        let m1 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vesc), _mm256_cmpeq_epi8(v, vcr));
        let m2 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vbs), _mm256_cmpeq_epi8(v, vbel));
        let mask = _mm256_movemask_epi8(_mm256_or_si256(m1, m2)) as u32;
        if mask != 0 {
            return Some(tail_off + mask.trailing_zeros() as usize);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn first_control_sse2(line: &[u8]) -> Option<usize> {
    use core::arch::x86_64::*;
    let (vesc, vcr, vbs, vbel) = unsafe {
        (_mm_set1_epi8(0x1b), _mm_set1_epi8(0x0d), _mm_set1_epi8(0x08), _mm_set1_epi8(0x07))
    };
    let mut off = 0usize;
    while off + 16 <= line.len() {
        let v = unsafe { _mm_loadu_si128(line.as_ptr().add(off).cast()) };
        let m = unsafe {
            let a = _mm_or_si128(_mm_cmpeq_epi8(v, vesc), _mm_cmpeq_epi8(v, vcr));
            let b = _mm_or_si128(_mm_cmpeq_epi8(v, vbs), _mm_cmpeq_epi8(v, vbel));
            _mm_movemask_epi8(_mm_or_si128(a, b)) as u32
        };
        if m != 0 {
            return Some(off + m.trailing_zeros() as usize);
        }
        off += 16;
    }
    if line.len() >= 16 && off < line.len() {
        debug_assert!(line.len() >= 16);
        let tail_off = line.len() - 16;
        let v = unsafe { _mm_loadu_si128(line.as_ptr().add(tail_off).cast()) };
        let m = unsafe {
            let a = _mm_or_si128(_mm_cmpeq_epi8(v, vesc), _mm_cmpeq_epi8(v, vcr));
            let b = _mm_or_si128(_mm_cmpeq_epi8(v, vbs), _mm_cmpeq_epi8(v, vbel));
            _mm_movemask_epi8(_mm_or_si128(a, b)) as u32
        };
        return (m != 0).then(|| tail_off + m.trailing_zeros() as usize);
    }
    first_control_scalar(&line[off..]).map(|r| off + r)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline]
unsafe fn first_control_neon(line: &[u8]) -> Option<usize> {
    use core::arch::aarch64::*;
    let (vesc, vcr, vbs, vbel) =
        unsafe { (vdupq_n_u8(0x1b), vdupq_n_u8(0x0d), vdupq_n_u8(0x08), vdupq_n_u8(0x07)) };
    let mut off = 0usize;
    while off + 16 <= line.len() {
        let v = unsafe { vld1q_u8(line.as_ptr().add(off)) };
        let m = unsafe {
            let a = vorrq_u8(vceqq_u8(v, vesc), vceqq_u8(v, vcr));
            let b = vorrq_u8(vceqq_u8(v, vbs), vceqq_u8(v, vbel));
            neon_nibble_mask(vorrq_u8(a, b))
        };
        if m != 0 {
            return Some(off + ((m.trailing_zeros() >> 2) as usize));
        }
        off += 16;
    }
    if line.len() >= 16 && off < line.len() {
        let tail_off = line.len() - 16;
        let v = unsafe { vld1q_u8(line.as_ptr().add(tail_off)) };
        let m = unsafe {
            let a = vorrq_u8(vceqq_u8(v, vesc), vceqq_u8(v, vcr));
            let b = vorrq_u8(vceqq_u8(v, vbs), vceqq_u8(v, vbel));
            neon_nibble_mask(vorrq_u8(a, b))
        };
        return (m != 0).then(|| tail_off + ((m.trailing_zeros() >> 2) as usize));
    }
    first_control_scalar(&line[off..]).map(|r| off + r)
}

#[inline]
fn first_control_scalar(s: &[u8]) -> Option<usize> {
    s.iter().position(|&b| matches!(b, 0x1b | 0x0d | 0x08 | 0x07))
}

/// Returns `true` iff `buf` contains an OSC/DCS/APC/PM/SOS escape introducer (`ESC ]|P|_|^|X`),
/// the ONLY ANSI sequences capable of swallowing an embedded `\r` byte.
#[inline(always)]
pub(crate) fn has_osc_dcs_introducer(buf: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::*;
        let vesc = _mm_set1_epi8(0x1b);
        let ptr = buf.as_ptr();
        let len = buf.len();
        let mut off = 0usize;
        while off + 16 <= len {
            let mut m =
                _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(off).cast()), vesc))
                    as u32;
            while m != 0 {
                let pos = off + m.trailing_zeros() as usize;
                if matches!(buf.get(pos + 1), Some(b']' | b'P' | b'_' | b'^' | b'X')) {
                    return true;
                }
                m &= m - 1;
            }
            off += 16;
        }
        while off + 1 < len {
            if *ptr.add(off) == 0x1b
                && matches!(*ptr.add(off + 1), b']' | b'P' | b'_' | b'^' | b'X')
            {
                return true;
            }
            off += 1;
        }
        false
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut s = buf;
        while let Some(pos) = find_byte(s, 0x1b) {
            if matches!(s.get(pos + 1), Some(b']' | b'P' | b'_' | b'^' | b'X')) {
                return true;
            }
            s = &s[pos + 1..];
        }
        false
    }
}

/// Inline check for visible ASCII after optional leading SGR + spaces, falling back to full scan.
#[inline(always)]
pub(crate) fn fast_has_visible_bytes(rest: &[u8]) -> bool {
    let Some(&b0) = rest.first() else { return false };
    if b0 > 0x20 && b0 < 0x7f {
        return true;
    }
    if b0 == 0x1b && rest.get(1) == Some(&b'[') {
        let mut k = 2usize;
        while k < rest.len() && (0x30..=0x3f).contains(&rest[k]) {
            k += 1;
        }
        if k < rest.len() && (0x40..=0x7e).contains(&rest[k]) {
            k += 1;
            while k < rest.len() && rest[k] == b' ' {
                k += 1;
            }
            if rest.get(k).is_some_and(|&b| b > 0x20 && b < 0x7f) {
                return true;
            }
        }
    }
    has_visible_bytes_after_escapes(rest)
}

/// Resolves the byte index immediately after the last effective `\r` on `line`:
/// uses an \(O(1)\) reverse SIMD `rfind_byte` jump whenever no OSC/DCS string introducer precedes `\r`,
/// falling back to the full forward state machine on rare OSC/DCS/trailing-`\r` lines.
#[inline]
pub(crate) fn find_effective_cr_start(line: &[u8], start_at: usize) -> Option<usize> {
    let rpos = start_at + rfind_byte(&line[start_at..], b'\r')?;
    if !has_osc_dcs_introducer(&line[start_at..rpos])
        && has_visible_bytes_after_escapes(&line[rpos + 1..])
    {
        return Some(rpos + 1);
    }
    find_effective_cr_start_forward(line, start_at)
}

#[cold]
fn find_effective_cr_start_forward(line: &[u8], start_at: usize) -> Option<usize> {
    let mut i = start_at;
    let mut pending_cr: Option<usize> = None;
    let mut effective_cr: Option<usize> = None;

    while i < line.len() {
        match line[i] {
            b'\r' => {
                pending_cr = Some(i);
                i += 1;
            }
            0x00..=0x0a | 0x0b..=0x1a | 0x1c..=0x20 | 0x7f => i += 1,
            0x1b => i = skip_ansi_escape(line, i),
            _ => {
                if let Some(cr) = pending_cr {
                    effective_cr = Some(cr + 1);
                    pending_cr = None;
                }
                if find_byte(&line[i..], b'\r').is_none() {
                    break;
                }
                if let Some(next_c) = first_control_byte(&line[i..]) {
                    i += next_c;
                } else {
                    break;
                }
            }
        }
    }
    effective_cr
}

/// Strips leading CSI erase-in-line sequences (`\x1b[K`, `\x1b[0K`, `\x1b[2K`) emitted right after `\r`.
#[inline(always)]
pub(crate) fn strip_leading_erase_line(mut s: &[u8]) -> &[u8] {
    while s.len() >= 3 && s[0] == 0x1b && s[1] == b'[' {
        if s[2] == b'K' {
            s = &s[3..];
        } else if s.len() >= 4 && (b'0'..=b'2').contains(&s[2]) && s[3] == b'K' {
            s = &s[4..];
        } else {
            break;
        }
    }
    s
}

#[inline(always)]
pub(crate) fn skip_ansi_escape(line: &[u8], esc_idx: usize) -> usize {
    let mut i = esc_idx + 1;
    if i >= line.len() {
        return line.len();
    }
    match line[i] {
        b'[' => {
            i += 1;
            while i < line.len() && (0x30..=0x3f).contains(&line[i]) {
                i += 1;
            }
            while i < line.len() && (0x20..=0x2f).contains(&line[i]) {
                i += 1;
            }
            if i < line.len() && (0x40..=0x7e).contains(&line[i]) {
                i += 1;
            }
            i
        }
        b']' | b'P' | b'_' | b'^' | b'X' => {
            let mut j = i + 1;
            while j < line.len() {
                if line[j] == 0x07 {
                    return j + 1;
                }
                if line[j] == 0x1b && line.get(j + 1) == Some(&b'\\') {
                    return j + 2;
                }
                j += 1;
            }
            line.len()
        }
        0x20..=0x2f => {
            while i < line.len() && (0x20..=0x2f).contains(&line[i]) {
                i += 1;
            }
            if i < line.len() && (0x30..=0x7e).contains(&line[i]) {
                i += 1;
            }
            i
        }
        0x30..=0x7e => i + 1,
        _ => i,
    }
}

/// Ultra-fast UTF-8 validation (`AVX-512BW` 64B / `AVX2` 32B / `SSE2` 16B / `NEON` 16B).
#[inline(always)]
pub(crate) fn fast_validate_utf8(bytes: &[u8]) -> Option<&str> {
    if is_pure_ascii_simd(bytes) {
        Some(unsafe { core::str::from_utf8_unchecked(bytes) })
    } else {
        core::str::from_utf8(bytes).ok()
    }
}

#[inline(always)]
fn is_pure_ascii_simd(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 256 {
            let lv = x86_simd_level();
            if lv >= 3 {
                return unsafe { is_pure_ascii_avx512bw(bytes) };
            }
            if lv >= 2 {
                return unsafe { is_pure_ascii_avx2(bytes) };
            }
        }
        use core::arch::x86_64::*;
        let (len, ptr) = (bytes.len(), bytes.as_ptr());
        let mut i = 0usize;
        while i + 16 <= len {
            if unsafe { _mm_movemask_epi8(_mm_loadu_si128(ptr.add(i).cast())) } != 0 {
                return false;
            }
            i += 16;
        }
        if len >= 16 && i < len {
            return unsafe { _mm_movemask_epi8(_mm_loadu_si128(ptr.add(len - 16).cast())) } == 0;
        }
        bytes[i..].iter().all(|&b| b < 0x80)
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        use core::arch::aarch64::*;
        let (len, ptr) = (bytes.len(), bytes.as_ptr());
        let mut i = 0usize;
        while i + 16 <= len {
            if unsafe { vmaxvq_u8(vld1q_u8(ptr.add(i))) } >= 0x80 {
                return false;
            }
            i += 16;
        }
        if len >= 16 && i < len {
            return unsafe { vmaxvq_u8(vld1q_u8(ptr.add(len - 16))) } < 0x80;
        }
        bytes[i..].iter().all(|&b| b < 0x80)
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        let (chunks, rem) = bytes.as_chunks::<8>();
        chunks.iter().all(|ch| (u64::from_ne_bytes(*ch) & 0x8080_8080_8080_8080) == 0)
            && rem.iter().all(|&b| b < 0x80)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn is_pure_ascii_avx512bw(bytes: &[u8]) -> bool {
    use core::arch::x86_64::*;
    debug_assert!(bytes.len() >= 64);
    let (len, ptr) = (bytes.len(), bytes.as_ptr());
    let mut i = 0usize;
    while i + 64 <= len {
        if _mm512_movepi8_mask(unsafe { _mm512_loadu_si512(ptr.add(i).cast()) }) != 0 {
            return false;
        }
        i += 64;
    }
    i >= len || _mm512_movepi8_mask(unsafe { _mm512_loadu_si512(ptr.add(len - 64).cast()) }) == 0
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_pure_ascii_avx2(bytes: &[u8]) -> bool {
    use core::arch::x86_64::*;
    debug_assert!(bytes.len() >= 32);
    let (len, ptr) = (bytes.len(), bytes.as_ptr());
    let mut i = 0usize;
    while i + 32 <= len {
        if _mm256_movemask_epi8(unsafe { _mm256_loadu_si256(ptr.add(i).cast()) }) != 0 {
            return false;
        }
        i += 32;
    }
    i >= len || _mm256_movemask_epi8(unsafe { _mm256_loadu_si256(ptr.add(len - 32).cast()) }) == 0
}

/// Copies `src` to `dst_base + *out_len` using compact overlapping word stores (`0` `Vec::len` reloads!).
#[inline(always)]
unsafe fn copy_span_raw(dst_base: *mut u8, out_len: &mut usize, src: &[u8]) {
    let len = src.len();
    if len == 0 {
        return;
    }
    let s = src.as_ptr();
    unsafe {
        let d = dst_base.add(*out_len);
        if len >= 16 {
            if len <= 32 {
                let a = core::ptr::read_unaligned(s.cast::<u128>());
                let b = core::ptr::read_unaligned(s.add(len - 16).cast::<u128>());
                core::ptr::write_unaligned(d.cast::<u128>(), a);
                core::ptr::write_unaligned(d.add(len - 16).cast::<u128>(), b);
            } else {
                core::ptr::copy_nonoverlapping(s, d, len);
            }
        } else if len >= 8 {
            let a = core::ptr::read_unaligned(s.cast::<u64>());
            let b = core::ptr::read_unaligned(s.add(len - 8).cast::<u64>());
            core::ptr::write_unaligned(d.cast::<u64>(), a);
            core::ptr::write_unaligned(d.add(len - 8).cast::<u64>(), b);
        } else if len >= 4 {
            let a = core::ptr::read_unaligned(s.cast::<u32>());
            let b = core::ptr::read_unaligned(s.add(len - 4).cast::<u32>());
            core::ptr::write_unaligned(d.cast::<u32>(), a);
            core::ptr::write_unaligned(d.add(len - 4).cast::<u32>(), b);
        } else {
            let b0 = *s;
            let bm = *s.add(len >> 1);
            let b1 = *s.add(len - 1);
            *d = b0;
            *d.add(len >> 1) = bm;
            *d.add(len - 1) = b1;
        }
    }
    *out_len += len;
}

/// Fast ANSI-only stripper when `line` has ZERO `\r | \x08 | \x07` bytes:
/// tracks `out_len` in a register and calls `scratch.set_len` once per line!
#[inline]
pub(crate) fn sanitize_ansi_only<'a>(
    line: &'a [u8],
    first_esc: usize,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let n = line.len();
    if scratch.capacity() < n {
        scratch.clear();
        scratch.reserve(n.max(8_192));
    }
    let dst = scratch.as_mut_ptr();
    let mut out_len = 0usize;
    unsafe {
        copy_span_raw(dst, &mut out_len, &line[..first_esc]);
        let mut i = first_esc;
        while i < n {
            if line[i] == 0x1b {
                if i + 2 < n && line[i + 1] == b'[' {
                    let mut k = i + 2;
                    while k < n && (0x30..=0x3f).contains(&line[k]) {
                        k += 1;
                    }
                    if k < n && (0x40..=0x7e).contains(&line[k]) {
                        i = k + 1;
                        continue;
                    }
                }
                i = skip_ansi_escape(line, i);
            } else if n - i >= 16 {
                if let Some(rel) = find_byte(&line[i..], 0x1b) {
                    copy_span_raw(dst, &mut out_len, &line[i..i + rel]);
                    i += rel;
                } else {
                    copy_span_raw(dst, &mut out_len, &line[i..]);
                    break;
                }
            } else {
                let start = i;
                i += 1;
                while i < n && line[i] != 0x1b {
                    i += 1;
                }
                copy_span_raw(dst, &mut out_len, &line[start..i]);
            }
        }
        scratch.set_len(out_len);
    }
    scratch.as_slice()
}

/// Zero-rescan line sanitizer driven directly by `LineDesc` (`first_ctl`, `has_cr`, `has_bs_bel`).
#[inline]
pub(crate) fn sanitize_line_at<'a>(
    raw_no_lf: &'a [u8],
    first_ctl: usize,
    has_cr: bool,
    has_bs_bel: bool,
    collapse_cr: bool,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    if first_ctl >= raw_no_lf.len() {
        return raw_no_lf;
    }
    if first_ctl + 1 == raw_no_lf.len() && raw_no_lf[first_ctl] == b'\r' {
        return &raw_no_lf[..first_ctl];
    }
    if !has_cr && !has_bs_bel {
        return sanitize_ansi_only(raw_no_lf, first_ctl, scratch);
    }

    let mut line = raw_no_lf.strip_suffix(b"\r").unwrap_or(raw_no_lf);
    if first_ctl >= line.len() {
        return line;
    }

    // Fast pre-slice on `\r` progress lines BEFORE touching `scratch`!
    let mut no_more_cr = !has_cr;
    let mut fc = first_ctl;
    if has_cr && collapse_cr {
        if let Some(eff_start) = find_effective_cr_start(line, first_ctl) {
            let tail = strip_leading_erase_line(&line[eff_start..]);
            if !has_bs_bel && find_byte(tail, b'\r').is_none() {
                return match find_byte(tail, 0x1b) {
                    None => tail,
                    Some(esc) => sanitize_ansi_only(tail, esc, scratch),
                };
            }
            line = tail;
            no_more_cr = true;
            let Some(next_fc) = first_control_byte(line) else {
                return line;
            };
            fc = next_fc;
        } else {
            no_more_cr = true;
            if !has_bs_bel && find_byte(&line[first_ctl..], b'\r').is_none() {
                return sanitize_ansi_only(line, first_ctl, scratch);
            }
        }
    }

    sanitize_general_controls(line, fc, collapse_cr, no_more_cr, scratch)
}

fn sanitize_general_controls<'a>(
    line: &'a [u8],
    first_ctl: usize,
    collapse_cr: bool,
    mut no_more_cr: bool,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let n = line.len();
    scratch.clear();
    if scratch.capacity() < n {
        scratch.reserve(n.max(4096));
    }
    scratch.extend_from_slice(&line[..first_ctl]);
    let mut i = first_ctl;
    while i < n {
        match line[i] {
            0x1b => i = skip_ansi_escape(line, i),
            b'\r' => {
                if collapse_cr && !no_more_cr {
                    if let Some(eff_start) = find_effective_cr_start(line, i) {
                        scratch.clear();
                        i = eff_start;
                        no_more_cr = true;
                    } else {
                        no_more_cr = true;
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            0x07 => i += 1,
            0x08 if collapse_cr => {
                i += 1;
                // Erase only spinner glyphs (ASCII, or `U+2xxx` braille/symbols and emoji by lead byte),
                // so a backspace run after `FAILED` never deletes diagnostic text.
                let tail = scratch.len().saturating_sub(4);
                let last_char = tail
                    + scratch[tail..]
                        .iter()
                        .rposition(|&b| (b & 0b1100_0000) != 0b1000_0000)
                        .unwrap_or(0);
                if matches!(
                    scratch.get(last_char),
                    Some(b'-' | b'\\' | b'|' | b'/' | b'.' | b' ' | 0xe2 | 0xf0)
                ) {
                    scratch.truncate(last_char);
                }
            }
            0x08 => i += 1,
            _ => {
                if n - i >= 32 {
                    if let Some(span) = first_control_byte(&line[i..]) {
                        scratch.extend_from_slice(&line[i..i + span]);
                        i += span;
                    } else {
                        scratch.extend_from_slice(&line[i..]);
                        break;
                    }
                } else {
                    let start = i;
                    i += 1;
                    while i < n && !matches!(line[i], 0x1b | b'\r' | 0x08 | 0x07) {
                        i += 1;
                    }
                    scratch.extend_from_slice(&line[start..i]);
                }
            }
        }
    }
    scratch.as_slice()
}

/// Convenience wrapper for partial / EOF tail lines where `LineDesc` was not precomputed.
pub(crate) fn sanitize_line<'a>(
    raw_no_lf: &'a [u8],
    collapse_cr: bool,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let line = raw_no_lf.strip_suffix(b"\r").unwrap_or(raw_no_lf);
    let Some(first_hit) = first_control_byte(line) else {
        return line;
    };
    sanitize_line_at(line, first_hit, true, true, collapse_cr, scratch)
}

pub(crate) fn has_visible_bytes_after_escapes(rest: &[u8]) -> bool {
    let mut i = 0usize;
    while i < rest.len() {
        match rest[i] {
            0x00..=0x0a | 0x0b..=0x1a | 0x1c..=0x20 | 0x7f => i += 1,
            0x1b => i = skip_ansi_escape(rest, i),
            _ => return true,
        }
    }
    false
}

/// Shared bitmask-to-`LineDesc` emitter across `AVX-512BW` (`64B`), `AVX2` (`32B`), and `SSE2` (`16B`).
#[cfg(target_arch = "x86_64")]
macro_rules! emit_bitmask_batch {
    ($mask_ty:ty, $width:expr, $full_mask:expr, $off:ident, $nl_mask:ident, $hi_mask:ident, $cr_mask:ident, $bs_mask:ident, $ctl_mask:ident, $count:ident, $line_start:ident, $line_first_ctl:ident, $line_flags:ident, $out:ident) => {{
        if $nl_mask == 0 {
            if $line_first_ctl == NO_CTL && $ctl_mask != 0 {
                $line_first_ctl = ($off + $ctl_mask.trailing_zeros() as usize) as u16;
            }
            $line_flags |= u16::from($hi_mask != 0)
                | (u16::from($cr_mask != 0) << 1)
                | (u16::from($bs_mask != 0) << 2);
        } else {
            let mut cur_bit = 0u32;
            while $nl_mask != 0 {
                let b = $nl_mask.trailing_zeros();
                let seg_mask: $mask_ty =
                    (((1 as $mask_ty) << b) - 1) & ($full_mask & (!(0 as $mask_ty) << cur_bit));
                let seg_ctl = $ctl_mask & seg_mask;
                let first_ctl_rel = if $line_first_ctl != NO_CTL {
                    $line_first_ctl - $line_start
                } else if seg_ctl != 0 {
                    ($off + seg_ctl.trailing_zeros() as usize) as u16 - $line_start
                } else {
                    NO_CTL
                };
                let flags = $line_flags
                    | u16::from(($hi_mask & seg_mask) != 0)
                    | (u16::from(($cr_mask & seg_mask) != 0) << 1)
                    | (u16::from(($bs_mask & seg_mask) != 0) << 2);
                let nl_pos = ($off + b as usize) as u16;
                $out[$count] =
                    LineDesc { start: $line_start, end: nl_pos, first_ctl: first_ctl_rel, flags };
                $count += 1;
                $line_start = nl_pos + 1;
                $line_first_ctl = NO_CTL;
                $line_flags = 0;
                if $count == LINE_BATCH_CAP {
                    return ($count, $line_start as usize);
                }
                $nl_mask &= $nl_mask - 1;
                cur_bit = b + 1;
            }
            if cur_bit < $width {
                let tail_mask: $mask_ty = $full_mask & (!(0 as $mask_ty) << cur_bit);
                let tail_ctl = $ctl_mask & tail_mask;
                if tail_ctl != 0 {
                    $line_first_ctl = ($off + tail_ctl.trailing_zeros() as usize) as u16;
                }
                $line_flags = u16::from(($hi_mask & tail_mask) != 0)
                    | (u16::from(($cr_mask & tail_mask) != 0) << 1)
                    | (u16::from(($bs_mask & tail_mask) != 0) << 2);
            }
        }
    }};
}

/// Leaf SIMD batch line scanner (`window.len() <= 32_768`).
#[inline]
pub(crate) fn scan_lines_batch(
    window: &[u8],
    out: &mut [LineDesc; LINE_BATCH_CAP],
) -> (usize, usize) {
    debug_assert!(window.len() <= SCAN_WINDOW_MAX);
    #[cfg(target_arch = "x86_64")]
    {
        if window.len() >= 64 {
            let lv = x86_simd_level();
            if lv >= 3 {
                return unsafe { scan_lines_batch_avx512bw(window, out) };
            }
            if lv >= 2 {
                return unsafe { scan_lines_batch_avx2(window, out) };
            }
        } else if window.len() >= 32 && x86_simd_level() >= 2 {
            return unsafe { scan_lines_batch_avx2(window, out) };
        }
        unsafe { scan_lines_batch_sse2(window, out) }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        unsafe { scan_lines_batch_neon(window, out) }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    {
        scan_lines_batch_scalar(window, out)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn scan_lines_batch_avx512bw(
    window: &[u8],
    out: &mut [LineDesc; LINE_BATCH_CAP],
) -> (usize, usize) {
    use core::arch::x86_64::*;
    let (vnl, vesc, vcr, vbs, vbel) = (
        _mm512_set1_epi8(b'\n' as i8),
        _mm512_set1_epi8(0x1b),
        _mm512_set1_epi8(0x0d),
        _mm512_set1_epi8(0x08),
        _mm512_set1_epi8(0x07),
    );
    let (ptr, len) = (window.as_ptr(), window.len());
    let (mut off, mut count, mut line_start, mut line_first_ctl, mut line_flags) =
        (0usize, 0usize, 0u16, NO_CTL, 0u16);

    while off + 64 <= len {
        let v = unsafe { _mm512_loadu_si512(ptr.add(off).cast()) };
        let mut nl_mask: u64 = _mm512_cmpeq_epi8_mask(v, vnl);
        let hi_mask: u64 = _mm512_movepi8_mask(v);
        let le_1b: u64 = _mm512_cmple_epu8_mask(v, vesc);
        let (cr_mask, bs_mask, ctl_mask) = if (le_1b & !nl_mask) == 0 {
            (0u64, 0u64, 0u64)
        } else {
            let cr = _mm512_cmpeq_epi8_mask(v, vcr);
            let bs = _mm512_cmpeq_epi8_mask(v, vbs) | _mm512_cmpeq_epi8_mask(v, vbel);
            (cr, bs, cr | bs | _mm512_cmpeq_epi8_mask(v, vesc))
        };
        emit_bitmask_batch!(
            u64,
            64,
            !0u64,
            off,
            nl_mask,
            hi_mask,
            cr_mask,
            bs_mask,
            ctl_mask,
            count,
            line_start,
            line_first_ctl,
            line_flags,
            out
        );
        off += 64;
    }
    finish_batch_scalar_tail(window, off, count, line_start, line_first_ctl, line_flags, out)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_lines_batch_avx2(
    window: &[u8],
    out: &mut [LineDesc; LINE_BATCH_CAP],
) -> (usize, usize) {
    use core::arch::x86_64::*;
    let (vnl, vesc, vcr, vbs, vbel) = (
        _mm256_set1_epi8(b'\n' as i8),
        _mm256_set1_epi8(0x1b),
        _mm256_set1_epi8(0x0d),
        _mm256_set1_epi8(0x08),
        _mm256_set1_epi8(0x07),
    );
    let (ptr, len) = (window.as_ptr(), window.len());
    let (mut off, mut count, mut line_start, mut line_first_ctl, mut line_flags) =
        (0usize, 0usize, 0u16, NO_CTL, 0u16);

    while off + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(off).cast()) };
        let mut nl_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vnl)) as u32;
        let hi_mask = _mm256_movemask_epi8(v) as u32;
        let le_1b = _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_max_epu8(v, vesc), vesc)) as u32;
        let (cr_mask, bs_mask, ctl_mask) = if (le_1b & !nl_mask) == 0 {
            (0u32, 0u32, 0u32)
        } else {
            let cr = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vcr)) as u32;
            let bs = _mm256_movemask_epi8(_mm256_or_si256(
                _mm256_cmpeq_epi8(v, vbs),
                _mm256_cmpeq_epi8(v, vbel),
            )) as u32;
            (cr, bs, cr | bs | (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vesc)) as u32))
        };
        emit_bitmask_batch!(
            u32,
            32,
            !0u32,
            off,
            nl_mask,
            hi_mask,
            cr_mask,
            bs_mask,
            ctl_mask,
            count,
            line_start,
            line_first_ctl,
            line_flags,
            out
        );
        off += 32;
    }
    finish_batch_scalar_tail(window, off, count, line_start, line_first_ctl, line_flags, out)
}

#[cfg(target_arch = "x86_64")]
unsafe fn scan_lines_batch_sse2(
    window: &[u8],
    out: &mut [LineDesc; LINE_BATCH_CAP],
) -> (usize, usize) {
    use core::arch::x86_64::*;
    let (vnl, vesc, vcr, vbs, vbel) = unsafe {
        (
            _mm_set1_epi8(b'\n' as i8),
            _mm_set1_epi8(0x1b),
            _mm_set1_epi8(0x0d),
            _mm_set1_epi8(0x08),
            _mm_set1_epi8(0x07),
        )
    };
    let (ptr, len) = (window.as_ptr(), window.len());
    let (mut off, mut count, mut line_start, mut line_first_ctl, mut line_flags) =
        (0usize, 0usize, 0u16, NO_CTL, 0u16);

    while off + 16 <= len {
        let v = unsafe { _mm_loadu_si128(ptr.add(off).cast()) };
        let (mut nl_mask, hi_mask, cr_mask, bs_mask, ctl_mask) = unsafe {
            let nl = _mm_movemask_epi8(_mm_cmpeq_epi8(v, vnl)) as u32;
            let hi = _mm_movemask_epi8(v) as u32;
            let le_1b = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_max_epu8(v, vesc), vesc)) as u32;
            if (le_1b & !nl) == 0 {
                (nl, hi, 0u32, 0u32, 0u32)
            } else {
                let cr = _mm_movemask_epi8(_mm_cmpeq_epi8(v, vcr)) as u32;
                let bs = _mm_movemask_epi8(_mm_or_si128(
                    _mm_cmpeq_epi8(v, vbs),
                    _mm_cmpeq_epi8(v, vbel),
                )) as u32;
                (nl, hi, cr, bs, cr | bs | (_mm_movemask_epi8(_mm_cmpeq_epi8(v, vesc)) as u32))
            }
        };
        emit_bitmask_batch!(
            u32,
            16,
            0xffffu32,
            off,
            nl_mask,
            hi_mask,
            cr_mask,
            bs_mask,
            ctl_mask,
            count,
            line_start,
            line_first_ctl,
            line_flags,
            out
        );
        off += 16;
    }
    finish_batch_scalar_tail(window, off, count, line_start, line_first_ctl, line_flags, out)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn scan_lines_batch_neon(
    window: &[u8],
    out: &mut [LineDesc; LINE_BATCH_CAP],
) -> (usize, usize) {
    use core::arch::aarch64::*;
    let (vnl, vesc, vcr, vbs, vbel) = unsafe {
        (vdupq_n_u8(b'\n'), vdupq_n_u8(0x1b), vdupq_n_u8(0x0d), vdupq_n_u8(0x08), vdupq_n_u8(0x07))
    };
    let (ptr, len) = (window.as_ptr(), window.len());
    let (mut off, mut count, mut line_start, mut line_first_ctl, mut line_flags) =
        (0usize, 0usize, 0u16, NO_CTL, 0u16);

    while off + 16 <= len {
        let v = unsafe { vld1q_u8(ptr.add(off)) };
        let (mut nl_nib, hi_nib, cr_nib, bs_nib, ctl_nib) = unsafe {
            let nl = neon_nibble_mask(vceqq_u8(v, vnl));
            let hi = neon_nibble_mask(vcltzq_s8(vreinterpretq_s8_u8(v)));
            let le_1b = neon_nibble_mask(vcleq_u8(v, vesc));
            if (le_1b & !nl) == 0 {
                (nl, hi, 0u64, 0u64, 0u64)
            } else {
                let cr = neon_nibble_mask(vceqq_u8(v, vcr));
                let bs = neon_nibble_mask(vorrq_u8(vceqq_u8(v, vbs), vceqq_u8(v, vbel)));
                (nl, hi, cr, bs, cr | bs | neon_nibble_mask(vceqq_u8(v, vesc)))
            }
        };

        if nl_nib == 0 {
            if line_first_ctl == NO_CTL && ctl_nib != 0 {
                line_first_ctl = (off + ((ctl_nib.trailing_zeros() >> 2) as usize)) as u16;
            }
            line_flags |= u16::from(hi_nib != 0)
                | (u16::from(cr_nib != 0) << 1)
                | (u16::from(bs_nib != 0) << 2);
        } else {
            let mut cur_byte = 0u32;
            while nl_nib != 0 {
                let b = nl_nib.trailing_zeros() >> 2;
                let seg_mask = ((1u64 << (4 * b)) - 1) & (!0u64 << (4 * cur_byte));
                let seg_ctl = ctl_nib & seg_mask;
                let first_ctl_rel = if line_first_ctl != NO_CTL {
                    line_first_ctl - line_start
                } else if seg_ctl != 0 {
                    (off + ((seg_ctl.trailing_zeros() >> 2) as usize)) as u16 - line_start
                } else {
                    NO_CTL
                };
                let flags = line_flags
                    | u16::from((hi_nib & seg_mask) != 0)
                    | (u16::from((cr_nib & seg_mask) != 0) << 1)
                    | (u16::from((bs_nib & seg_mask) != 0) << 2);
                let nl_pos = (off + b as usize) as u16;
                out[count] =
                    LineDesc { start: line_start, end: nl_pos, first_ctl: first_ctl_rel, flags };
                count += 1;
                line_start = nl_pos + 1;
                line_first_ctl = NO_CTL;
                line_flags = 0;
                if count == LINE_BATCH_CAP {
                    return (count, line_start as usize);
                }
                nl_nib &= !(0xFu64 << (4 * b));
                cur_byte = b + 1;
            }
            if cur_byte < 16 {
                let tail_mask = !0u64 << (4 * cur_byte);
                let tail_ctl = ctl_nib & tail_mask;
                if tail_ctl != 0 {
                    line_first_ctl = (off + ((tail_ctl.trailing_zeros() >> 2) as usize)) as u16;
                }
                line_flags = u16::from((hi_nib & tail_mask) != 0)
                    | (u16::from((cr_nib & tail_mask) != 0) << 1)
                    | (u16::from((bs_nib & tail_mask) != 0) << 2);
            }
        }
        off += 16;
    }
    finish_batch_scalar_tail(window, off, count, line_start, line_first_ctl, line_flags, out)
}

#[cfg_attr(
    any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")),
    allow(dead_code)
)]
fn scan_lines_batch_scalar(window: &[u8], out: &mut [LineDesc; LINE_BATCH_CAP]) -> (usize, usize) {
    finish_batch_scalar_tail(window, 0, 0, 0, NO_CTL, 0, out)
}

#[inline]
fn finish_batch_scalar_tail(
    window: &[u8],
    mut idx: usize,
    mut count: usize,
    mut line_start: u16,
    mut line_first_ctl: u16,
    mut line_flags: u16,
    out: &mut [LineDesc; LINE_BATCH_CAP],
) -> (usize, usize) {
    while idx < window.len() {
        let b = window[idx];
        if b == b'\n' {
            let first_ctl_rel =
                if line_first_ctl != NO_CTL { line_first_ctl - line_start } else { NO_CTL };
            let nl_pos = idx as u16;
            out[count] = LineDesc {
                start: line_start,
                end: nl_pos,
                first_ctl: first_ctl_rel,
                flags: line_flags,
            };
            count += 1;
            line_start = nl_pos + 1;
            line_first_ctl = NO_CTL;
            line_flags = 0;
            if count == LINE_BATCH_CAP {
                return (count, line_start as usize);
            }
        } else if b == 0x1b {
            if line_first_ctl == NO_CTL {
                line_first_ctl = idx as u16;
            }
        } else if b == 0x0d {
            if line_first_ctl == NO_CTL {
                line_first_ctl = idx as u16;
            }
            line_flags |= FLAG_HAS_CR;
        } else if b == 0x08 || b == 0x07 {
            if line_first_ctl == NO_CTL {
                line_first_ctl = idx as u16;
            }
            line_flags |= FLAG_HAS_BS_BEL;
        } else if b >= 0x80 {
            line_flags |= FLAG_HAS_HI;
        }
        idx += 1;
    }
    (count, if count > 0 { line_start as usize } else { 0 })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{cli::RunnerKind, distill::StreamDistillEngine};

    fn xorshift64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    #[test]
    fn fuzz_scan_lines_batch_all_simd_tiers_against_oracle() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let alphabet: &[u8] = b"ab\n\r\x1b\x08\x07[]019mKP_^\xc3\xa9\xf0\x9f\xa6\x80\xff";
        for iter in 0..8_000usize {
            let len = (xorshift64(&mut rng) as usize) % (if iter < 1_000 { 160 } else { 8_192 });
            let mut buf = Vec::with_capacity(len);
            for _ in 0..len {
                buf.push(alphabet[(xorshift64(&mut rng) as usize) % alphabet.len()]);
            }
            for &pos in &[0usize, 15, 16, 31, 32, 63, 64, 127, 128] {
                if pos < buf.len() && (iter + pos).is_multiple_of(3) {
                    buf[pos] = b'\n';
                }
            }

            let mut expected = Vec::new();
            let mut start = 0usize;
            for (i, &b) in buf.iter().enumerate() {
                if b == b'\n' {
                    let seg = &buf[start..i];
                    let fctl = seg
                        .iter()
                        .position(|&c| matches!(c, 0x1b | 0x0d | 0x08 | 0x07))
                        .map_or(NO_CTL, |p| p as u16);
                    let hi = seg.iter().any(|&c| c >= 0x80);
                    let cr = seg.contains(&0x0d);
                    let bs = seg.iter().any(|&c| matches!(c, 0x08 | 0x07));
                    let flags = u16::from(hi) | (u16::from(cr) << 1) | (u16::from(bs) << 2);
                    expected.push(LineDesc {
                        start: start as u16,
                        end: i as u16,
                        first_ctl: fctl,
                        flags,
                    });
                    start = i + 1;
                }
            }

            let mut actual = Vec::new();
            let mut off = 0usize;
            let mut batch = [LineDesc::default(); LINE_BATCH_CAP];
            while off < buf.len() {
                let (cnt, consumed) = scan_lines_batch(&buf[off..], &mut batch);
                if cnt == 0 {
                    break;
                }
                for d in &batch[..cnt] {
                    actual.push(LineDesc {
                        start: (off as u16) + d.start,
                        end: (off as u16) + d.end,
                        first_ctl: d.first_ctl,
                        flags: d.flags,
                    });
                }
                off += consumed;
            }
            assert_eq!(off, if expected.is_empty() { 0 } else { start }, "iter={iter}");
            assert_eq!(actual, expected, "iter={iter}");

            #[cfg(target_arch = "x86_64")]
            if expected.len() <= LINE_BATCH_CAP {
                let mut b_sse = [LineDesc::default(); LINE_BATCH_CAP];
                let (c_sse, u_sse) = unsafe { scan_lines_batch_sse2(&buf, &mut b_sse) };
                assert_eq!(&b_sse[..c_sse], expected.as_slice(), "sse2 iter={iter}");
                assert_eq!(u_sse, off);
                if std::arch::is_x86_feature_detected!("avx2") {
                    let mut b_avx2 = [LineDesc::default(); LINE_BATCH_CAP];
                    let (c_avx2, u_avx2) = unsafe { scan_lines_batch_avx2(&buf, &mut b_avx2) };
                    assert_eq!(&b_avx2[..c_avx2], expected.as_slice(), "avx2 iter={iter}");
                    assert_eq!(u_avx2, off);
                }
            }
        }
    }

    #[test]
    fn multi_window_lines_backspaces_and_captured_lookalikes_keep_every_signal() {
        let run = |kind, input: &str| {
            let mut eng = StreamDistillEngine::new(kind);
            eng.feed_chunk(false, input.as_bytes());
            let out = eng.finish_and_format(1, "t", Duration::ZERO, None);
            (out, eng.acc.passed, eng.acc.failed_targets)
        };

        // A line spanning several 32 KiB windows of ONE chunk stays one line, as do its neighbours.
        let long = format!("HEAD{}TAIL", "x".repeat(3 * SCAN_WINDOW_MAX));
        let (out, ..) = run(RunnerKind::Generic, &format!("before\n{long}\nafter\n"));
        assert!(out.starts_with(&format!("before\n{long}\nafter\n")));

        // Backspaces erase spinner glyphs only.
        let (out, ..) =
            run(RunnerKind::Generic, "FAILED\x08\x08\x08\x08\x08\x08 x\nspin|\x08\u{280b}\x08ok\n");
        assert!(out.starts_with("FAILED x\nspinok\n"), "{out}");

        // libtest: a captured `test ... ok` is diagnostic text, not a result.
        let (out, passed, _) = run(
            RunnerKind::CargoTest,
            "test a ... ok\ntest b ... FAILED\n\nfailures:\n\n---- b stdout ----\ntest inner ... ok\n\
             test tint ... \x1b[32mok\x1b[0m\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n",
        );
        assert!(out.contains("test inner ... ok") && out.contains("test tint ... ok"), "{out}");
        assert_eq!(passed, 1);

        // go: neither a lone separator, an unclosed race report, nor a printed `PASS` hides results.
        let (out, passed, failed) = run(
            RunnerKind::GoTest,
            "=== RUN   TestA\n==================\n--- PASS: TestA (0.00s)\n=== RUN   TestB\nPASS\nb_log\n\
             WARNING: DATA RACE\nrace_frame\n--- FAIL: TestB (0.00s)\nFAIL\tpkg\t0.1s\n",
        );
        assert!(
            ["PASS\nb_log", "race_frame", "FAIL\tpkg"].iter().all(|s| out.contains(s)),
            "{out}"
        );
        assert_eq!((passed, failed), (1, vec!["TestB".to_string()]));

        // vitest: `Time:`-style lines inside a failure are kept; the real footer still folds.
        let (out, ..) = run(
            RunnerKind::Vitest,
            "FAIL  a.test.ts\nTime: diff_a\nDuration diff_b\nStart at diff_c\nTests  1 failed (1)\nDuration  9s\n",
        );
        assert!(["diff_a", "diff_b", "diff_c"].iter().all(|s| out.contains(s)), "{out}");
        assert!(!out.contains("Duration  9s"), "{out}");

        // pytest: an inner session that died without its banner must not hide the outer results...
        let open = "=== FAILURES ===\n--- Captured stdout call ---\n=== test session starts ===\n";
        let outer = "=== short test summary info ===\nFAILED t.py::outer - boom\n=== 1 failed, 4 passed in 0.1s ===\n";
        let (_, passed, failed) = run(RunnerKind::Pytest, &format!("{open}inner died\n{outer}"));
        assert_eq!((passed, failed), (4, vec!["t.py::outer".to_string()]));
        // ...while a complete inner session's ids and counts stay out of them.
        let inner = "=== FAILURES ===\n=== short test summary info ===\nFAILED i.py::inner - x\n=== 1 failed, 9 passed in 0.1s ===\n";
        let (_, passed, failed) = run(RunnerKind::Pytest, &format!("{open}{inner}{outer}"));
        assert_eq!((passed, failed), (4, vec!["t.py::outer".to_string()]));
    }

    #[test]
    fn fuzz_chunk_split_invariance_and_adversarial_escapes() {
        let corpus = b"\x1b[32mPASS\x1b[0m [   0.01s] a::b\r\n\
            progress 10%\rprogress 50%\rtest foo ... \x1b[32mok\x1b[0m\n\
            \x1b[1;32m   Compiling\x1b[0m core v0.1\r\x1b[K\x1b[1;32m   Compiling\x1b[0m api v0.1\n\
            spin-\x08/\x08|\x08\xf0\x9f\xa6\x80\x08ok\n\
            \x1b]8;;https://example.com\x07link\x1b]8;;\x07\n\
            \x1b]0;title\rwith_cr\x07visible_after_osc\n\
            \x1bPunterminated_dcs_payload_PASS_fake\n\
            \x1b]unterminated_osc_payload_PASS_fake\n\
            warning: dup\n  --> src/lib.rs:14:5\n14 | let x = 1;\n   |\n\
            invalid_utf8_\xff_\xfe_\xc3_end\n\
            FAILED tests/test_x.py::test_p[1 - 2] - AssertionError\n";

        let mut rng = 0xd1b5_4a32_d192_ed03u64;
        for kind in [
            RunnerKind::CargoTest,
            RunnerKind::CargoNextest,
            RunnerKind::Pytest,
            RunnerKind::Vitest,
            RunnerKind::GoTest,
            RunnerKind::Generic,
        ] {
            let mut whole = StreamDistillEngine::new(kind);
            whole.feed_chunk(false, corpus);
            let whole_out =
                whole.finish_and_format(1, "fuzz", Duration::from_millis(10), Some("r1"));

            for _ in 0..100 {
                let mut split_eng = StreamDistillEngine::new(kind);
                let mut pos = 0usize;
                while pos < corpus.len() {
                    let step = 1 + ((xorshift64(&mut rng) as usize) % 29);
                    let end = (pos + step).min(corpus.len());
                    split_eng.feed_chunk(false, &corpus[pos..end]);
                    pos = end;
                }
                let split_out =
                    split_eng.finish_and_format(1, "fuzz", Duration::from_millis(10), Some("r1"));
                assert_eq!(split_out, whole_out, "split invariance broken for {kind:?}");
            }
        }
    }
}
