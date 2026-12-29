//! Architecture-tuned SIMD (`x86_64` AVX2/SSE2, `aarch64` NEON, SWAR fallback) byte scanner
//! and zero-copy streaming ANSI CSI/OSC + carriage-return spinner stripper.

/// Finds the next `\n` byte index in `buf`.
#[inline]
pub(crate) fn find_newline(buf: &[u8]) -> Option<usize> {
    #[cfg(unix)]
    unsafe {
        let p = libc::memchr(buf.as_ptr().cast(), i32::from(b'\n'), buf.len());
        (!p.is_null()).then(|| (p as usize) - (buf.as_ptr() as usize))
    }
    #[cfg(all(not(unix), target_arch = "x86_64"))]
    unsafe {
        find_byte_sse2(buf, b'\n')
    }
    #[cfg(all(not(unix), not(target_arch = "x86_64")))]
    {
        buf.iter().position(|&b| b == b'\n')
    }
}

#[cfg(all(not(unix), target_arch = "x86_64"))]
#[inline]
unsafe fn find_byte_sse2(buf: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    let mut off = 0usize;
    let vn = unsafe { _mm_set1_epi8(needle as i8) };
    while off + 16 <= buf.len() {
        let chunk = unsafe { _mm_loadu_si128(buf.as_ptr().add(off).cast()) };
        let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
        if mask != 0 {
            return Some(off + mask.trailing_zeros() as usize);
        }
        off += 16;
    }
    buf[off..].iter().position(|&b| b == needle).map(|r| off + r)
}

/// Returns the index of the first `\x1b` (`0x1b`), `\r` (`0x0d`), or `\x08` (`0x08`) in `line`,
/// allowing clean ASCII/UTF-8 lines (`>90%` of piped output) to borrow with zero copying.
#[inline]
pub(crate) fn first_control_byte(line: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && line.len() >= 32 {
            // SAFETY: AVX2 support verified at runtime above.
            return unsafe { first_control_avx2(line) };
        }
        // SAFETY: SSE2 is baseline on all x86_64 targets.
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
    let (vesc, vcr, vbs) = (_mm256_set1_epi8(0x1b), _mm256_set1_epi8(0x0d), _mm256_set1_epi8(0x08));
    let mut off = 0usize;
    while off + 32 <= line.len() {
        let v = unsafe { _mm256_loadu_si256(line.as_ptr().add(off).cast()) };
        let m1 = _mm256_cmpeq_epi8(v, vesc);
        let m2 = _mm256_cmpeq_epi8(v, vcr);
        let m3 = _mm256_cmpeq_epi8(v, vbs);
        let mask = _mm256_movemask_epi8(_mm256_or_si256(_mm256_or_si256(m1, m2), m3)) as u32;
        if mask != 0 {
            return Some(off + mask.trailing_zeros() as usize);
        }
        off += 32;
    }
    unsafe { first_control_sse2(&line[off..]) }.map(|r| off + r)
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn first_control_sse2(line: &[u8]) -> Option<usize> {
    use core::arch::x86_64::*;
    let (vesc, vcr, vbs) =
        unsafe { (_mm_set1_epi8(0x1b), _mm_set1_epi8(0x0d), _mm_set1_epi8(0x08)) };
    let mut off = 0usize;
    while off + 16 <= line.len() {
        let v = unsafe { _mm_loadu_si128(line.as_ptr().add(off).cast()) };
        let m = unsafe {
            let a = _mm_or_si128(_mm_cmpeq_epi8(v, vesc), _mm_cmpeq_epi8(v, vcr));
            _mm_movemask_epi8(_mm_or_si128(a, _mm_cmpeq_epi8(v, vbs))) as u32
        };
        if m != 0 {
            return Some(off + m.trailing_zeros() as usize);
        }
        off += 16;
    }
    first_control_scalar(&line[off..]).map(|r| off + r)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn first_control_neon(line: &[u8]) -> Option<usize> {
    use core::arch::aarch64::*;
    let (vesc, vcr, vbs) = unsafe { (vdupq_n_u8(0x1b), vdupq_n_u8(0x0d), vdupq_n_u8(0x08)) };
    let mut off = 0usize;
    while off + 16 <= line.len() {
        let v = unsafe { vld1q_u8(line.as_ptr().add(off)) };
        let hit = unsafe {
            let a = vorrq_u8(vceqq_u8(v, vesc), vceqq_u8(v, vcr));
            vmaxvq_u8(vorrq_u8(a, vceqq_u8(v, vbs)))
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
    s.iter().position(|&b| matches!(b, 0x1b | 0x0d | 0x08))
}

/// Strips trailing `\r` (CRLF), ANSI CSI/OSC/charset escape sequences, and (when `collapse_cr`
/// is true) collapses bare `\r` progress-bar overwrites and `\x08` backspace spinners into `scratch`.
/// Returns a zero-copy borrow of `raw_no_lf` whenever no control bytes are present.
pub(crate) fn sanitize_line<'a>(
    raw_no_lf: &'a [u8],
    collapse_cr: bool,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let line = raw_no_lf.strip_suffix(b"\r").unwrap_or(raw_no_lf);
    let Some(first_hit) = first_control_byte(line) else {
        return line;
    };

    scratch.clear();
    scratch.reserve(line.len());
    scratch.extend_from_slice(&line[..first_hit]);

    let mut i = first_hit;
    let mut cursor = scratch.len();
    while i < line.len() {
        match line[i] {
            0x1b => {
                i += 1;
                if i >= line.len() {
                    break;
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
                    }
                    // OSC / DCS / APC / PM / SOS: ESC ] ... (BEL | ESC \).
                    // If unterminated on this line, drop only the 2-byte introducer instead of eating real text.
                    b']' | b'P' | b'_' | b'^' | b'X' => {
                        let start = i + 1;
                        let mut j = start;
                        let mut end = None;
                        while j < line.len() {
                            if line[j] == 0x07 {
                                end = Some(j + 1);
                                break;
                            }
                            if line[j] == 0x1b && line.get(j + 1) == Some(&b'\\') {
                                end = Some(j + 2);
                                break;
                            }
                            j += 1;
                        }
                        i = end.unwrap_or(start);
                    }
                    // ISO-2022 intermediate sequence: ESC (0x20..=0x2f)+ (0x30..=0x7e)
                    0x20..=0x2f => {
                        while i < line.len() && (0x20..=0x2f).contains(&line[i]) {
                            i += 1;
                        }
                        if i < line.len() && (0x30..=0x7e).contains(&line[i]) {
                            i += 1;
                        }
                    }
                    // Single-byte ASCII Fe / Fp escape (never consume UTF-8 >= 0x80!)
                    0x30..=0x7e => {
                        i += 1;
                    }
                    _ => {}
                }
            }
            b'\r' if collapse_cr => {
                i += 1;
                // Only rewind cursor if visible non-escape text follows this bare CR (`spinner\rreal text`),
                // never on `error: msg\r\x1b[0m` where only trailing ANSI resets follow!
                if has_visible_bytes_after_escapes(&line[i..]) {
                    cursor = 0;
                    scratch.clear();
                }
            }
            b'\r' => {
                i += 1;
            }
            0x08 if collapse_cr => {
                i += 1;
                if cursor > 0 {
                    // Pop one UTF-8 codepoint boundary safely.
                    while cursor > 0 {
                        cursor -= 1;
                        let b = scratch[cursor];
                        scratch.pop();
                        if (b & 0b1100_0000) != 0b1000_0000 {
                            break;
                        }
                    }
                }
            }
            b => {
                if cursor == scratch.len() {
                    scratch.push(b);
                } else {
                    scratch[cursor] = b;
                }
                cursor += 1;
                i += 1;
            }
        }
    }
    scratch.as_slice()
}

pub(crate) fn has_visible_bytes_after_escapes(rest: &[u8]) -> bool {
    let mut i = 0usize;
    while i < rest.len() {
        match rest[i] {
            b'\r' | 0x00..=0x08 | 0x0b..=0x1a | 0x1c..=0x1f | 0x7f => i += 1,
            0x1b => {
                i += 1;
                if i >= rest.len() {
                    return false;
                }
                match rest[i] {
                    b'[' => {
                        i += 1;
                        while i < rest.len() && (0x30..=0x3f).contains(&rest[i]) {
                            i += 1;
                        }
                        while i < rest.len() && (0x20..=0x2f).contains(&rest[i]) {
                            i += 1;
                        }
                        if i < rest.len() && (0x40..=0x7e).contains(&rest[i]) {
                            i += 1;
                        }
                    }
                    b']' | b'P' | b'_' | b'^' | b'X' => {
                        let start = i + 1;
                        let mut j = start;
                        let mut end = None;
                        while j < rest.len() {
                            if rest[j] == 0x07 {
                                end = Some(j + 1);
                                break;
                            }
                            if rest[j] == 0x1b && rest.get(j + 1) == Some(&b'\\') {
                                end = Some(j + 2);
                                break;
                            }
                            j += 1;
                        }
                        i = end.unwrap_or(start);
                    }
                    0x20..=0x2f => {
                        while i < rest.len() && (0x20..=0x2f).contains(&rest[i]) {
                            i += 1;
                        }
                        if i < rest.len() && (0x30..=0x7e).contains(&rest[i]) {
                            i += 1;
                        }
                    }
                    0x30..=0x7e => {
                        i += 1;
                    }
                    _ => {}
                }
            }
            _ => return true,
        }
    }
    false
}
