//! Architecture-tuned SIMD (`x86_64` AVX2/SSE2, `aarch64` NEON, SWAR/scalar fallback) byte
//! scanner and strictly \(O(N)\) span-copy streaming ANSI CSI/OSC + carriage-return stripper.

#[cfg(target_arch = "x86_64")]
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(target_arch = "x86_64")]
static AVX2_STATE: AtomicU8 = AtomicU8::new(0); // 0 = unknown, 1 = no, 2 = yes

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn has_avx2() -> bool {
    let s = AVX2_STATE.load(Ordering::Relaxed);
    if s != 0 {
        return s == 2;
    }
    let ok = std::arch::is_x86_feature_detected!("avx2");
    AVX2_STATE.store(if ok { 2 } else { 1 }, Ordering::Relaxed);
    ok
}

/// Finds the first occurrence of `needle` in `buf`: scans the first 128 bytes via fully inlined
/// baseline SSE2 (`16 B/inst`, zero call overhead and zero `vzeroupper` transitions on `< 128 B`
/// terminal lines!), escalating to 32-byte AVX2 only when `buf` spans past 128 bytes!
#[inline(always)]
pub(crate) fn find_byte(buf: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if buf.len() >= 256 {
            // Check the first 128 bytes inline via SSE2 (resolves >99% of `\n` / `]` searches in 3-5 instructions!).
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
            if has_avx2() {
                // SAFETY: AVX2 verified once via `has_avx2()`.
                return unsafe { find_byte_avx2(&buf[128..], needle) }.map(|r| 128 + r);
            }
            return unsafe { find_byte_sse2(&buf[128..], needle) }.map(|r| 128 + r);
        }
        // SAFETY: SSE2 is baseline on all x86_64 CPUs.
        unsafe { find_byte_sse2(buf, needle) }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is baseline on all aarch64 CPUs.
        unsafe { find_byte_neon(buf, needle) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        buf.iter().position(|&b| b == needle)
    }
}

/// Finds the next `\n` byte index in `buf`.
#[inline(always)]
pub(crate) fn find_newline(buf: &[u8]) -> Option<usize> {
    find_byte(buf, b'\n')
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_byte_avx2(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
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
        let tail_off = buf.len() - 16;
        let chunk = unsafe { _mm_loadu_si128(buf.as_ptr().add(tail_off).cast()) };
        let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
        if mask != 0 {
            return Some(tail_off + mask.trailing_zeros() as usize);
        }
        return None;
    }
    buf[off..].iter().position(|&b| b == needle).map(|r| off + r)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn find_byte_neon(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::aarch64::*;
    let vn = unsafe { vdupq_n_u8(needle) };
    let mut off = 0usize;
    while off + 16 <= buf.len() {
        let v = unsafe { vld1q_u8(buf.as_ptr().add(off)) };
        let hit = unsafe { vmaxvq_u8(vceqq_u8(v, vn)) };
        if hit != 0 {
            return buf[off..off + 16].iter().position(|&b| b == needle).map(|r| off + r);
        }
        off += 16;
    }
    buf[off..].iter().position(|&b| b == needle).map(|r| off + r)
}

/// Returns the index of the first `\x1b` (`0x1b`), `\r` (`0x0d`), `\x08` (`0x08`), or `\x07` (`0x07`) in `line`,
/// using fully inlined SSE2 (`16 B/inst`, zero call overhead!) on normal `< 256 B` lines and AVX2 (`32 B/inst`)
/// on large lines!
#[inline(always)]
pub(crate) fn first_control_byte(line: &[u8]) -> Option<usize> {
    if line.first() == Some(&0x1b) {
        return Some(0);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if line.len() >= 256 && has_avx2() {
            // SAFETY: AVX2 support verified once via `has_avx2()`.
            return unsafe { first_control_avx2(line) };
        }
        // SAFETY: SSE2 is baseline on all x86_64 targets and inlines directly with zero call overhead!
        unsafe { first_control_sse2(line) }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is baseline on all aarch64 targets.
        unsafe { first_control_neon(line) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        first_control_scalar(line)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn first_control_avx2(line: &[u8]) -> Option<usize> {
    use core::arch::x86_64::*;
    let vesc = _mm256_set1_epi8(0x1b);
    let vcr = _mm256_set1_epi8(0x0d);
    let vbs = _mm256_set1_epi8(0x08);
    let vbel = _mm256_set1_epi8(0x07);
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
        let tail_off = line.len() - 16;
        let v = unsafe { _mm_loadu_si128(line.as_ptr().add(tail_off).cast()) };
        let m = unsafe {
            let a = _mm_or_si128(_mm_cmpeq_epi8(v, vesc), _mm_cmpeq_epi8(v, vcr));
            let b = _mm_or_si128(_mm_cmpeq_epi8(v, vbs), _mm_cmpeq_epi8(v, vbel));
            _mm_movemask_epi8(_mm_or_si128(a, b)) as u32
        };
        if m != 0 {
            return Some(tail_off + m.trailing_zeros() as usize);
        }
        return None;
    }
    first_control_scalar(&line[off..]).map(|r| off + r)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn first_control_neon(line: &[u8]) -> Option<usize> {
    use core::arch::aarch64::*;
    let (vesc, vcr, vbs, vbel) =
        unsafe { (vdupq_n_u8(0x1b), vdupq_n_u8(0x0d), vdupq_n_u8(0x08), vdupq_n_u8(0x07)) };
    let mut off = 0usize;
    while off + 16 <= line.len() {
        let v = unsafe { vld1q_u8(line.as_ptr().add(off)) };
        let hit = unsafe {
            let a = vorrq_u8(vceqq_u8(v, vesc), vceqq_u8(v, vcr));
            let b = vorrq_u8(vceqq_u8(v, vbs), vceqq_u8(v, vbel));
            vmaxvq_u8(vorrq_u8(a, b))
        };
        if hit != 0 {
            return first_control_scalar(&line[off..off + 16]).map(|r| off + r);
        }
        off += 16;
    }
    first_control_scalar(&line[off..]).map(|r| off + r)
}

#[inline]
fn first_control_scalar(s: &[u8]) -> Option<usize> {
    s.iter().position(|&b| matches!(b, 0x1b | 0x0d | 0x08 | 0x07))
}

/// Single-pass \(O(N)\) forward scan returning `Some(after_last_effective_cr)` so lines or
/// partial buffers with thousands of `\r` progress-bar updates skip straight to the final visible
/// frame in strictly linear time without quadratic rescans!
pub(crate) fn find_effective_cr_start(line: &[u8], start_at: usize) -> Option<usize> {
    let mut i = start_at;
    let mut pending_cr: Option<usize> = None;
    let mut effective_cr: Option<usize> = None;
    let mut no_osc_term = false;

    while i < line.len() {
        match line[i] {
            b'\r' => {
                pending_cr = Some(i);
                i += 1;
            }
            // Control & horizontal whitespace (`\t`, ` `) alone after `\r` do NOT count as a visible overwrite!
            0x00..=0x0a | 0x0b..=0x1a | 0x1c..=0x20 | 0x7f => {
                i += 1;
            }
            0x1b => {
                i = skip_ansi_escape(line, i, &mut no_osc_term);
            }
            _ => {
                if let Some(cr) = pending_cr {
                    effective_cr = Some(cr + 1);
                    pending_cr = None;
                }
                // Fast-skip to the next control byte via SIMD!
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

#[inline]
fn skip_ansi_escape(line: &[u8], esc_idx: usize, no_osc_term: &mut bool) -> usize {
    let mut i = esc_idx + 1;
    if i >= line.len() {
        return line.len();
    }
    match line[i] {
        // CSI: ESC [ params intermediates final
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
        // OSC: ESC ] ... (BEL | ESC \). If unterminated on this line, drop only the 2-byte introducer
        // and cache `no_osc_term = true` so repeated unterminated `ESC ]` never trigger O(N^2) rescans!
        b']' => {
            let start = i + 1;
            if *no_osc_term {
                return start;
            }
            let mut j = start;
            while j < line.len() {
                if line[j] == 0x07 {
                    return j + 1;
                }
                if line[j] == 0x1b && line.get(j + 1) == Some(&b'\\') {
                    return j + 2;
                }
                j += 1;
            }
            *no_osc_term = true;
            start
        }
        // DCS / APC / PM / SOS (`ESC P`, `ESC _`, `ESC ^`, `ESC X`): if unterminated on this line,
        // drop to end-of-line so non-text control payloads cannot leak fake `PASS`/`FAIL` tokens.
        b'P' | b'_' | b'^' | b'X' => {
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
        // ISO-2022 intermediate sequence: ESC (0x20..=0x2f)+ (0x30..=0x7e)
        0x20..=0x2f => {
            while i < line.len() && (0x20..=0x2f).contains(&line[i]) {
                i += 1;
            }
            if i < line.len() && (0x30..=0x7e).contains(&line[i]) {
                i += 1;
            }
            i
        }
        // Single-byte ASCII Fe / Fp escape (never consume UTF-8 >= 0x80!)
        0x30..=0x7e => i + 1,
        _ => i,
    }
}

/// Ultra-fast UTF-8 validation: checks 32 bytes per instruction via AVX2 `_mm256_movemask_epi8`
/// (or 8 bytes per word via SWAR `0x8080...`) for pure 7-bit ASCII (`>99.9%` of build/test output),
/// falling back to `core::str::from_utf8` only when multi-byte UTF-8 bytes (`>= 0x80`) are present!
#[inline(always)]
pub(crate) fn fast_validate_utf8(bytes: &[u8]) -> Option<&str> {
    if is_pure_ascii_simd(bytes) {
        // SAFETY: Every byte in `bytes` has bit 7 == 0 (`< 0x80`), which is valid UTF-8 by definition.
        Some(unsafe { core::str::from_utf8_unchecked(bytes) })
    } else {
        core::str::from_utf8(bytes).ok()
    }
}

#[inline(always)]
fn is_pure_ascii_simd(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 256 && has_avx2() {
            // SAFETY: `has_avx2()` verified AVX2 runtime support.
            return unsafe { is_pure_ascii_avx2(bytes) };
        }
        // Fully inlined baseline SSE2 (`16 B/inst`, zero non-inlined target_feature call overhead!)
        use core::arch::x86_64::*;
        let len = bytes.len();
        let ptr = bytes.as_ptr();
        let mut i = 0usize;
        while i + 16 <= len {
            let m = unsafe { _mm_movemask_epi8(_mm_loadu_si128(ptr.add(i).cast())) };
            if m != 0 {
                return false;
            }
            i += 16;
        }
        if len >= 16 && i < len {
            let m = unsafe { _mm_movemask_epi8(_mm_loadu_si128(ptr.add(len - 16).cast())) };
            return m == 0;
        }
        while i < len {
            if unsafe { *ptr.add(i) } >= 0x80 {
                return false;
            }
            i += 1;
        }
        true
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for ch in chunks {
            if (u64::from_ne_bytes(*ch) & 0x8080_8080_8080_8080) != 0 {
                return false;
            }
        }
        rem.iter().all(|&b| b < 0x80)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_pure_ascii_avx2(bytes: &[u8]) -> bool {
    use core::arch::x86_64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;
    while i + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(i).cast()) };
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
        i += 32;
    }
    if i < len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(len - 32).cast()) };
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
    }
    true
}

/// Register-sized span append that avoids external `libc::memcpy` (`rep movsb` on static `musl`
/// targets) for the short `1..=64` byte printable spans between ANSI escape sequences.
#[inline(always)]
fn fast_extend_bytes(dst: &mut Vec<u8>, src: &[u8]) {
    let len = src.len();
    if len == 0 {
        return;
    }
    let old_len = dst.len();
    if dst.capacity() - old_len < len {
        dst.reserve(len);
    }
    let s = src.as_ptr();
    // SAFETY: `dst` has capacity >= `old_len + len`, `src` (`&[u8]`) and `dst` (`&mut Vec<u8>`)
    // never alias, and every overlapping pair of unaligned reads/writes stays strictly within `0..len`.
    unsafe {
        let d = dst.as_mut_ptr().add(old_len);
        match len {
            1..=3 => {
                let b0 = *s;
                let bm = *s.add(len >> 1);
                let b1 = *s.add(len - 1);
                *d = b0;
                *d.add(len >> 1) = bm;
                *d.add(len - 1) = b1;
            }
            4..=7 => {
                let a = core::ptr::read_unaligned(s.cast::<u32>());
                let b = core::ptr::read_unaligned(s.add(len - 4).cast::<u32>());
                core::ptr::write_unaligned(d.cast::<u32>(), a);
                core::ptr::write_unaligned(d.add(len - 4).cast::<u32>(), b);
            }
            8..=16 => {
                let a = core::ptr::read_unaligned(s.cast::<u64>());
                let b = core::ptr::read_unaligned(s.add(len - 8).cast::<u64>());
                core::ptr::write_unaligned(d.cast::<u64>(), a);
                core::ptr::write_unaligned(d.add(len - 8).cast::<u64>(), b);
            }
            17..=32 => {
                let a = core::ptr::read_unaligned(s.cast::<u128>());
                let b = core::ptr::read_unaligned(s.add(len - 16).cast::<u128>());
                core::ptr::write_unaligned(d.cast::<u128>(), a);
                core::ptr::write_unaligned(d.add(len - 16).cast::<u128>(), b);
            }
            33..=64 => {
                let a0 = core::ptr::read_unaligned(s.cast::<u128>());
                let a1 = core::ptr::read_unaligned(s.add(16).cast::<u128>());
                let b0 = core::ptr::read_unaligned(s.add(len - 32).cast::<u128>());
                let b1 = core::ptr::read_unaligned(s.add(len - 16).cast::<u128>());
                core::ptr::write_unaligned(d.cast::<u128>(), a0);
                core::ptr::write_unaligned(d.add(16).cast::<u128>(), a1);
                core::ptr::write_unaligned(d.add(len - 32).cast::<u128>(), b0);
                core::ptr::write_unaligned(d.add(len - 16).cast::<u128>(), b1);
            }
            _ => {
                core::ptr::copy_nonoverlapping(s, d, len);
            }
        }
        dst.set_len(old_len + len);
    }
}

/// Strips trailing `\r` (CRLF), ANSI CSI/OSC/charset escape sequences, and (when `collapse_cr`
/// is true) collapses bare `\r` progress-bar overwrites and `\x08` backspace spinners into `scratch`.
/// Returns a zero-copy borrow of `raw_no_lf` whenever no control bytes are present, and uses
/// register-sized span copying (`fast_extend_bytes`) between control bytes in strictly \(O(N)\) linear time.
pub(crate) fn sanitize_line<'a>(
    raw_no_lf: &'a [u8],
    collapse_cr: bool,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let line = raw_no_lf.strip_suffix(b"\r").unwrap_or(raw_no_lf);
    let Some(first_hit) = first_control_byte(line) else {
        return line;
    };

    let n = line.len();
    scratch.clear();
    scratch.reserve(n);

    // Copy clean prefix before `first_hit` immediately; `\r` is ONLY scanned if/when we actually
    // hit a `b'\r'` byte (eliminates a second SIMD pass on the >95% of lines that only have `\x1b`!).
    let mut no_more_cr = false;
    let mut i = if line[first_hit] == b'\r' {
        if collapse_cr {
            if let Some(eff_start) = find_effective_cr_start(line, first_hit) {
                eff_start
            } else {
                no_more_cr = true;
                fast_extend_bytes(scratch, &line[..first_hit]);
                first_hit + 1
            }
        } else {
            fast_extend_bytes(scratch, &line[..first_hit]);
            first_hit + 1
        }
    } else {
        fast_extend_bytes(scratch, &line[..first_hit]);
        first_hit
    };

    let mut no_osc_term = false;
    while i < n {
        match line[i] {
            0x1b => {
                i = skip_ansi_escape(line, i, &mut no_osc_term);
            }
            b'\r' => {
                if collapse_cr && !no_more_cr {
                    if let Some(eff_start) = find_effective_cr_start(line, i) {
                        scratch.clear();
                        i = eff_start;
                    } else {
                        no_more_cr = true;
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            0x07 => {
                i += 1;
            }
            0x08 if collapse_cr => {
                i += 1;
                while let Some(b) = scratch.pop() {
                    if (b & 0b1100_0000) != 0b1000_0000 {
                        break;
                    }
                }
            }
            0x08 => {
                i += 1;
            }
            _ => {
                // Inline fast scan for short `< 32B` plain runs (avoids non-inlined AVX2 call!),
                // switching to SIMD `first_control_byte` only when `>= 32` bytes remain.
                if n - i >= 32 {
                    if let Some(span) = first_control_byte(&line[i..]) {
                        fast_extend_bytes(scratch, &line[i..i + span]);
                        i += span;
                    } else {
                        fast_extend_bytes(scratch, &line[i..]);
                        break;
                    }
                } else {
                    let start = i;
                    i += 1;
                    while i < n {
                        let b = line[i];
                        if b == 0x1b || b == b'\r' || b == 0x08 || b == 0x07 {
                            break;
                        }
                        i += 1;
                    }
                    fast_extend_bytes(scratch, &line[start..i]);
                }
            }
        }
    }
    scratch.as_slice()
}

pub(crate) fn has_visible_bytes_after_escapes(rest: &[u8]) -> bool {
    let mut i = 0usize;
    let mut no_osc_term = false;
    while i < rest.len() {
        match rest[i] {
            0x00..=0x0a | 0x0b..=0x1a | 0x1c..=0x20 | 0x7f => i += 1,
            0x1b => {
                i = skip_ansi_escape(rest, i, &mut no_osc_term);
            }
            _ => return true,
        }
    }
    false
}

/// Fused single-pass streaming line splitter + control-byte + UTF-8/ASCII classifier!
/// Scans `chunk` at 32 bytes/instruction (`x86_64` AVX2) or 16 bytes/instruction (SSE2/NEON),
/// calling `on_line(raw_no_lf, has_ctl, has_non_ascii)` for every `\n`-terminated line and
/// returning the byte index where any trailing incomplete line begins (`<= chunk.len()`).
///
/// Eliminates TWO full memory passes over `chunk`:
/// - Plain ASCII lines (`!has_ctl && !has_non_ascii`) skip BOTH `sanitize_line` AND UTF-8 validation!
/// - ANSI ASCII lines (`has_ctl && !has_non_ascii`) skip UTF-8 validation after `sanitize_line`!
#[inline]
pub(crate) fn for_each_line_classified<F>(chunk: &[u8], mut on_line: F) -> usize
where
    F: FnMut(&[u8], bool, bool),
{
    #[cfg(target_arch = "x86_64")]
    {
        if chunk.len() >= 32 && has_avx2() {
            // SAFETY: `has_avx2()` verified AVX2 runtime support.
            return unsafe { for_each_line_classified_avx2(chunk, &mut on_line) };
        }
        // SAFETY: SSE2 is baseline on all x86_64 targets.
        unsafe { for_each_line_classified_sse2(chunk, &mut on_line) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for_each_line_classified_scalar(chunk, &mut on_line)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn for_each_line_classified_avx2<F>(chunk: &[u8], on_line: &mut F) -> usize
where
    F: FnMut(&[u8], bool, bool),
{
    use core::arch::x86_64::*;
    let vnl = _mm256_set1_epi8(b'\n' as i8);
    let vesc = _mm256_set1_epi8(0x1b);
    let vcr = _mm256_set1_epi8(0x0d);
    let vbs = _mm256_set1_epi8(0x08);
    let vbel = _mm256_set1_epi8(0x07);

    let ptr = chunk.as_ptr();
    let len = chunk.len();
    let mut off = 0usize;
    let mut line_start = 0usize;
    let mut line_ctl = false;
    let mut line_hi = false;

    while off + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(off).cast()) };
        let mut nl_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vnl)) as u32;
        let hi_mask = _mm256_movemask_epi8(v) as u32;
        let c1 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vesc), _mm256_cmpeq_epi8(v, vcr));
        let c2 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vbs), _mm256_cmpeq_epi8(v, vbel));
        let ctl_mask = _mm256_movemask_epi8(_mm256_or_si256(c1, c2)) as u32;

        if nl_mask == 0 {
            line_ctl |= ctl_mask != 0;
            line_hi |= hi_mask != 0;
        } else {
            let mut cur_bit = 0u32;
            while nl_mask != 0 {
                let b = nl_mask.trailing_zeros();
                let seg_mask = ((1u32 << b) - 1) & (!0u32 << cur_bit);
                let has_ctl = line_ctl || ((ctl_mask & seg_mask) != 0);
                let has_hi = line_hi || ((hi_mask & seg_mask) != 0);
                let nl_pos = off + (b as usize);
                on_line(&chunk[line_start..nl_pos], has_ctl, has_hi);

                nl_mask &= nl_mask - 1;
                cur_bit = b + 1;
                line_start = nl_pos + 1;
                line_ctl = false;
                line_hi = false;
            }
            if cur_bit < 32 {
                let tail_mask = !0u32 << cur_bit;
                line_ctl = (ctl_mask & tail_mask) != 0;
                line_hi = (hi_mask & tail_mask) != 0;
            }
        }
        off += 32;
    }

    finish_scalar_tail(chunk, off, line_start, line_ctl, line_hi, on_line)
}

#[cfg(target_arch = "x86_64")]
unsafe fn for_each_line_classified_sse2<F>(chunk: &[u8], on_line: &mut F) -> usize
where
    F: FnMut(&[u8], bool, bool),
{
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
    let ptr = chunk.as_ptr();
    let len = chunk.len();
    let mut off = 0usize;
    let mut line_start = 0usize;
    let mut line_ctl = false;
    let mut line_hi = false;

    while off + 16 <= len {
        let v = unsafe { _mm_loadu_si128(ptr.add(off).cast()) };
        let (mut nl_mask, hi_mask, ctl_mask) = unsafe {
            let nl = _mm_movemask_epi8(_mm_cmpeq_epi8(v, vnl)) as u32;
            let hi = _mm_movemask_epi8(v) as u32;
            let c1 = _mm_or_si128(_mm_cmpeq_epi8(v, vesc), _mm_cmpeq_epi8(v, vcr));
            let c2 = _mm_or_si128(_mm_cmpeq_epi8(v, vbs), _mm_cmpeq_epi8(v, vbel));
            let ctl = _mm_movemask_epi8(_mm_or_si128(c1, c2)) as u32;
            (nl, hi, ctl)
        };
        if nl_mask == 0 {
            line_ctl |= ctl_mask != 0;
            line_hi |= hi_mask != 0;
        } else {
            let mut cur_bit = 0u32;
            while nl_mask != 0 {
                let b = nl_mask.trailing_zeros();
                let seg_mask = ((1u32 << b) - 1) & (!0u32 << cur_bit);
                let has_ctl = line_ctl || ((ctl_mask & seg_mask) != 0);
                let has_hi = line_hi || ((hi_mask & seg_mask) != 0);
                let nl_pos = off + (b as usize);
                on_line(&chunk[line_start..nl_pos], has_ctl, has_hi);

                nl_mask &= nl_mask - 1;
                cur_bit = b + 1;
                line_start = nl_pos + 1;
                line_ctl = false;
                line_hi = false;
            }
            if cur_bit < 16 {
                let tail_mask = (0xffffu32) & (!0u32 << cur_bit);
                line_ctl = (ctl_mask & tail_mask) != 0;
                line_hi = (hi_mask & tail_mask) != 0;
            }
        }
        off += 16;
    }

    finish_scalar_tail(chunk, off, line_start, line_ctl, line_hi, on_line)
}

#[cfg(not(target_arch = "x86_64"))]
fn for_each_line_classified_scalar<F>(chunk: &[u8], on_line: &mut F) -> usize
where
    F: FnMut(&[u8], bool, bool),
{
    finish_scalar_tail(chunk, 0, 0, false, false, on_line)
}

#[inline]
fn finish_scalar_tail<F>(
    chunk: &[u8],
    mut idx: usize,
    mut line_start: usize,
    mut line_ctl: bool,
    mut line_hi: bool,
    on_line: &mut F,
) -> usize
where
    F: FnMut(&[u8], bool, bool),
{
    while idx < chunk.len() {
        let b = chunk[idx];
        if b == b'\n' {
            on_line(&chunk[line_start..idx], line_ctl, line_hi);
            line_start = idx + 1;
            line_ctl = false;
            line_hi = false;
        } else {
            if b == 0x1b || b == 0x0d || b == 0x08 || b == 0x07 {
                line_ctl = true;
            }
            if b >= 0x80 {
                line_hi = true;
            }
        }
        idx += 1;
    }
    line_start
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
    fn fuzz_for_each_line_classified_exact_against_oracle() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let alphabet: &[u8] = b"ab\n\r\x1b\x08\x07[]019mKP_^\xc3\xa9\xf0\x9f\xa6\x80\xff";
        for iter in 0..5_000usize {
            let len = (xorshift64(&mut rng) as usize) % (if iter < 500 { 96 } else { 1024 });
            let mut buf = Vec::with_capacity(len);
            for _ in 0..len {
                let b = alphabet[(xorshift64(&mut rng) as usize) % alphabet.len()];
                buf.push(b);
            }
            // Force tricky boundary newlines on bits 0, 15, 16, 31, 32!
            for &pos in &[0usize, 15, 16, 31, 32, 63, 64] {
                if pos < buf.len() && (iter + pos).is_multiple_of(3) {
                    buf[pos] = b'\n';
                }
            }

            let mut actual = Vec::new();
            let tail_off = for_each_line_classified(&buf, |line, ctl, hi| {
                actual.push((line.to_vec(), ctl, hi));
            });

            let mut expected = Vec::new();
            let mut start = 0usize;
            for (i, &b) in buf.iter().enumerate() {
                if b == b'\n' {
                    let seg = &buf[start..i];
                    let ctl = seg.iter().any(|&c| matches!(c, 0x1b | 0x0d | 0x08 | 0x07));
                    let hi = seg.iter().any(|&c| c >= 0x80);
                    expected.push((seg.to_vec(), ctl, hi));
                    start = i + 1;
                }
            }
            assert_eq!(tail_off, start, "iter={iter}");
            assert_eq!(actual, expected, "iter={iter}");
        }
    }

    #[test]
    fn fuzz_chunk_split_invariance_and_adversarial_escapes() {
        let corpus = b"\x1b[32mPASS\x1b[0m [   0.01s] a::b\r\n\
            progress 10%\rprogress 50%\rtest foo ... \x1b[32mok\x1b[0m\n\
            spin-\x08/\x08|\x08\xf0\x9f\xa6\x80\x08ok\n\
            \x1b]8;;https://example.com\x07link\x1b]8;;\x07\n\
            \x1bPunterminated_dcs_payload_PASS_fake\n\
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
            let whole_out = whole.finish_and_format(1, "fuzz", Duration::from_millis(10), Some("r1"));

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
