use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};

use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::MO_LIMIT_COLLECTION_SIZE;
use mo_heap::{Heap, ScratchGuard, Value};

use crate::{PrimError, check_value_bytes_fit};

use crate::unicode16_data::{
    GCB_CONTROL, GCB_CR, GCB_EXTEND, GCB_L, GCB_LF, GCB_LV, GCB_LVT, GCB_PREPEND,
    GCB_REGIONAL_INDICATOR, GCB_SPACINGMARK, GCB_T, GCB_V, GCB_ZWJ, UCD_CASED, UCD_DIGIT,
    UCD_EMOJI, UCD_IGNORABLE_CASE, UCD_LETTER, UCD_NONSPACING_MARK, UCD_PICTOGRAPHIC, UCD_VARIANT,
    UCD_WIDE, UCD_ZERO, UNICODE_ASCII, UNICODE_COMPOSE, UNICODE_DECOMPOSE, UNICODE_LOWER,
    UNICODE_RANGES, UNICODE_SCALARS, UNICODE_UPPER, UnicodeMapping,
};

const SCALAR_MASK: u32 = 0x1f_ffff;

fn properties(c: u32) -> u32 {
    if c < 128 {
        return UNICODE_ASCII[c as usize];
    }
    let mut lo = 0usize;
    let mut hi = UNICODE_RANGES.len();
    let mut result = 0u32;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let r = UNICODE_RANGES[mid];
        if c < r.first {
            hi = mid;
        } else if c > r.last {
            lo = mid + 1;
        } else {
            result = r.properties;
            break;
        }
    }
    if (0xac00..=0xd7a3).contains(&c) {
        let gcb = if (c - 0xac00).is_multiple_of(28) {
            GCB_LV
        } else {
            GCB_LVT
        };
        result = (result & !15) | gcb;
    }
    result
}

fn find_mapping(c: u32, table: &[UnicodeMapping]) -> Option<UnicodeMapping> {
    table
        .binary_search_by_key(&c, |m| m.scalar)
        .ok()
        .map(|idx| table[idx])
}

#[derive(Default)]
struct Boundary {
    previous: u32,
    indic: u32,
    started: bool,
    odd_ri: bool,
    pictographic_extend: bool,
    pictographic_zwj: bool,
}

impl Boundary {
    /// UAX #29 revision 45, in rule order — exact port of `src/prim/unicode.c:boundary`.
    fn next(&mut self, p: u32) -> bool {
        let a = self.previous & 15;
        let b = p & 15;
        let indic = (p >> 4) & 3;
        let control_a = a == GCB_CR || a == GCB_LF || a == GCB_CONTROL;
        let control_b = b == GCB_CR || b == GCB_LF || b == GCB_CONTROL;

        let split = if !self.started {
            true
        } else if a == GCB_CR && b == GCB_LF {
            false
        } else if control_a || control_b {
            true
        } else {
            let join = (a == GCB_L && (b == GCB_L || b == GCB_V || b == GCB_LV || b == GCB_LVT))
                || ((a == GCB_LV || a == GCB_V) && (b == GCB_V || b == GCB_T))
                || ((a == GCB_LVT || a == GCB_T) && b == GCB_T)
                || b == GCB_EXTEND
                || b == GCB_ZWJ
                || b == GCB_SPACINGMARK
                || a == GCB_PREPEND
                || (self.indic == 2 && indic == 1)
                || (a == GCB_ZWJ && self.pictographic_zwj && (p & UCD_PICTOGRAPHIC) != 0)
                || (a == GCB_REGIONAL_INDICATOR && b == GCB_REGIONAL_INDICATOR && self.odd_ri);
            !join
        };

        self.odd_ri = b == GCB_REGIONAL_INDICATOR && !self.odd_ri;
        self.pictographic_zwj = b == GCB_ZWJ && self.pictographic_extend;
        if (p & UCD_PICTOGRAPHIC) != 0 {
            self.pictographic_extend = true;
        } else if b != GCB_EXTEND {
            self.pictographic_extend = false;
        }
        if indic == 1 {
            self.indic = 1;
        } else if indic == 3 {
            self.indic = if self.indic != 0 { 2 } else { 0 };
        } else if indic != 2 {
            self.indic = 0;
        }
        self.previous = p;
        self.started = true;
        split
    }
}

fn is_keycap(c: u32) -> bool {
    c == u32::from(b'#') || c == u32::from(b'*') || (u32::from(b'0')..=u32::from(b'9')).contains(&c)
}

pub(crate) fn display_width_str(s: &str) -> u64 {
    let mut state = Boundary::default();
    let mut total = 0u64;
    let mut cluster_width = 0u32;
    let mut previous = 0u32;
    let mut before_previous = 0u32;

    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        let cp = ch as u32;
        let p = properties(cp);
        if state.next(p) {
            total += u64::from(cluster_width);
            cluster_width = 0;
            before_previous = 0;
            previous = 0;
        }
        let control = cp < 0x20 || (0x7f..=0x9f).contains(&cp);
        let mut w = if control || (p & UCD_ZERO) != 0 {
            0
        } else if (p & UCD_WIDE) != 0 {
            2
        } else {
            1
        };
        let next = chars.peek().map_or(0, |&c| c as u32);
        let emoji = (p & UCD_EMOJI) != 0
            || (next == 0xfe0f && (p & UCD_VARIANT) != 0)
            || (cp == 0x20e3
                && (is_keycap(previous) || (previous == 0xfe0f && is_keycap(before_previous))));
        if (p & 15) == GCB_REGIONAL_INDICATOR {
            w = if state.odd_ri { 1 } else { 2 };
        } else if emoji {
            w = 2;
        }
        if w > cluster_width {
            cluster_width = w;
        }
        before_previous = previous;
        previous = cp;
    }
    total + u64::from(cluster_width)
}

#[cfg(test)]
pub(crate) fn graphemes_slices(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut state = Boundary::default();
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if state.next(properties(ch as u32)) {
            if idx != 0 {
                out.push(&s[start..idx]);
            }
            start = idx;
        }
    }
    if !s.is_empty() {
        out.push(&s[start..]);
    }
    out
}

fn graphemes(heap: &Heap, s: &str) -> Result<Value, PrimError> {
    let mut list = VecDeque::new();
    let mut state = Boundary::default();
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if state.next(properties(ch as u32)) {
            if idx != 0 {
                list.push_back(heap.alloc_text(s[start..idx].to_string())?);
            }
            start = idx;
        }
    }
    if !s.is_empty() {
        list.push_back(heap.alloc_text(s[start..].to_string())?);
    }
    Ok(heap.alloc_list(list)?)
}

fn following_cased(rest: &str) -> bool {
    for ch in rest.chars() {
        let p = properties(ch as u32);
        if (p & UCD_IGNORABLE_CASE) == 0 {
            return (p & UCD_CASED) != 0;
        }
    }
    false
}

fn utf8_len(cp: u32) -> usize {
    if cp < 0x80 {
        1
    } else if cp < 0x800 {
        2
    } else if cp < 0x1_0000 {
        3
    } else {
        4
    }
}

pub(crate) fn casing_str(s: &str, lower: bool) -> Result<String, PrimError> {
    let table = if lower { UNICODE_LOWER } else { UNICODE_UPPER };
    let mut needed = 0usize;
    let mut preceding = false;
    for (idx, ch) in s.char_indices() {
        let cp = ch as u32;
        let p = properties(cp);
        let mut m = find_mapping(cp, table);
        let mut one = cp;
        if lower && cp == 0x3a3 && preceding && !following_cased(&s[idx + ch.len_utf8()..]) {
            m = None;
            one = 0x3c2;
        }
        if (p & UCD_IGNORABLE_CASE) == 0 {
            preceding = (p & UCD_CASED) != 0;
        }
        let values: &[u32] = match m {
            None => std::slice::from_ref(&one),
            Some(entry) => {
                let start = entry.offset as usize;
                &UNICODE_SCALARS[start..start + entry.count as usize]
            }
        };
        for &v in values {
            let n = utf8_len(v);
            needed = needed.checked_add(n).ok_or(PrimError::OutOfMemory(Some(
                "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
            )))?;
            check_value_bytes_fit(needed)?;
        }
    }

    let mut out = String::with_capacity(needed);
    let mut preceding = false;
    for (idx, ch) in s.char_indices() {
        let cp = ch as u32;
        let p = properties(cp);
        let mut m = find_mapping(cp, table);
        let mut one = cp;
        if lower && cp == 0x3a3 && preceding && !following_cased(&s[idx + ch.len_utf8()..]) {
            m = None;
            one = 0x3c2;
        }
        if (p & UCD_IGNORABLE_CASE) == 0 {
            preceding = (p & UCD_CASED) != 0;
        }
        let values: &[u32] = match m {
            None => std::slice::from_ref(&one),
            Some(entry) => {
                let start = entry.offset as usize;
                &UNICODE_SCALARS[start..start + entry.count as usize]
            }
        };
        for &v in values {
            if let Some(c) = char::from_u32(v) {
                out.push(c);
            }
        }
    }
    debug_assert_eq!(out.len(), needed);
    Ok(out)
}

fn decompose(cp: u32, out: &mut [u32; 4]) -> usize {
    let hangul = cp.wrapping_sub(0xac00);
    if hangul < 11_172 {
        out[0] = 0x1100 + hangul / 588;
        out[1] = 0x1161 + (hangul % 588) / 28;
        out[2] = 0x11a7 + (hangul % 28);
        return if hangul.is_multiple_of(28) { 2 } else { 3 };
    }
    match find_mapping(cp, UNICODE_DECOMPOSE) {
        None => {
            out[0] = cp;
            1
        }
        Some(m) => {
            let count = m.count as usize;
            debug_assert!(count <= 4);
            let start = m.offset as usize;
            out[..count].copy_from_slice(&UNICODE_SCALARS[start..start + count]);
            count
        }
    }
}

fn canonical_order(scratch: &mut ScratchGuard<'_>, values: &mut [u32]) -> Result<(), PrimError> {
    let count = values.len();
    let mut temporary: Vec<u32> = Vec::new();
    let mut at = 0usize;
    while at < count {
        if (values[at] >> 21) == 0 {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        let mut sorted = true;
        while at < count && (values[at] >> 21) != 0 {
            sorted = sorted && (values[at - 1] >> 21) <= (values[at] >> 21);
            at += 1;
        }
        let n = at - start;
        if sorted {
            continue;
        }
        if n <= 32 {
            for i in (start + 1)..at {
                let v = values[i];
                let mut j = i;
                while j > start && (values[j - 1] >> 21) > (v >> 21) {
                    values[j] = values[j - 1];
                    j -= 1;
                }
                values[j] = v;
            }
            continue;
        }
        if n > temporary.len() {
            let extra_bytes = (n - temporary.len()).saturating_mul(size_of::<u32>());
            scratch.charge(extra_bytes)?;
            temporary.resize(n, 0);
        }
        let mut counts = [0usize; 256];
        for &v in &values[start..at] {
            counts[(v >> 21) as usize] += 1;
        }
        let mut positions = [0usize; 256];
        let mut sum = 0usize;
        for i in 0..256 {
            positions[i] = sum;
            sum += counts[i];
        }
        for &v in &values[start..at] {
            let cls = (v >> 21) as usize;
            temporary[positions[cls]] = v;
            positions[cls] += 1;
        }
        values[start..at].copy_from_slice(&temporary[..n]);
    }
    Ok(())
}

fn compose(a: u32, b: u32) -> u32 {
    if (0x1100..0x1113).contains(&a) && (0x1161..0x1176).contains(&b) {
        return 0xac00 + (a - 0x1100) * 588 + (b - 0x1161) * 28;
    }
    if (0xac00..=0xd7a3).contains(&a)
        && (a - 0xac00).is_multiple_of(28)
        && (0x11a8..0x11c3).contains(&b)
    {
        return a + b - 0x11a7;
    }
    UNICODE_COMPOSE
        .binary_search_by(|p| (p.left, p.right).cmp(&(a, b)))
        .ok()
        .map_or(0, |idx| UNICODE_COMPOSE[idx].result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NormMode {
    Nfc,
    Nfd,
    StripMarksNfc,
}

fn normalize_to_string(
    scratch: &mut ScratchGuard<'_>,
    s: &str,
    mode: NormMode,
) -> Result<String, PrimError> {
    if s.is_ascii() {
        return Ok(s.to_string());
    }
    let mut ds = [0u32; 4];
    let mut max_count = 0usize;
    for ch in s.chars() {
        max_count += decompose(ch as u32, &mut ds);
    }
    scratch.charge(max_count.saturating_mul(size_of::<u32>()))?;
    let mut values = Vec::with_capacity(max_count);
    let strip_mn = mode == NormMode::StripMarksNfc;
    for ch in s.chars() {
        let n = decompose(ch as u32, &mut ds);
        for &cp in &ds[..n] {
            let props = properties(cp);
            if strip_mn && (props & UCD_NONSPACING_MARK) != 0 {
                continue;
            }
            let ccc = (props >> 16) & 255;
            values.push(cp | (ccc << 21));
        }
    }
    let count = values.len();
    canonical_order(scratch, &mut values)?;

    let wrote = if mode == NormMode::Nfd {
        count
    } else {
        let mut starter: Option<usize> = None;
        let mut last_class = 0u32;
        let mut out_len = 0usize;
        for i in 0..count {
            let v = values[i];
            let cp = v & SCALAR_MASK;
            let cls = v >> 21;
            let combined = match starter {
                Some(st) if last_class == 0 || last_class < cls => {
                    compose(values[st] & SCALAR_MASK, cp)
                }
                _ => 0,
            };
            if let Some(st) = starter
                && combined != 0
            {
                values[st] = combined;
            } else {
                if cls == 0 {
                    starter = Some(out_len);
                }
                values[out_len] = v;
                out_len += 1;
                last_class = cls;
            }
        }
        out_len
    };

    let mut needed = 0usize;
    for &v in &values[..wrote] {
        let n = utf8_len(v & SCALAR_MASK);
        needed = needed.checked_add(n).ok_or(PrimError::OutOfMemory(Some(
            "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
        )))?;
        check_value_bytes_fit(needed)?;
    }
    scratch.charge(needed)?;
    let mut out = String::with_capacity(needed);
    for &v in &values[..wrote] {
        if let Some(c) = char::from_u32(v & SCALAR_MASK) {
            out.push(c);
        }
    }
    debug_assert_eq!(out.len(), needed);
    Ok(out)
}

fn normalize_impl(heap: &Heap, s: &str, mode: NormMode) -> Result<Value, PrimError> {
    if s.is_ascii() {
        return Ok(heap.alloc_text(s.to_string())?);
    }
    let mut scratch = ScratchGuard::new(heap.budget());
    let out = normalize_to_string(&mut scratch, s, mode)?;
    drop(scratch);
    Ok(heap.alloc_text(out)?)
}

fn normalize_nfc(heap: &Heap, s: &str) -> Result<Value, PrimError> {
    normalize_impl(heap, s, NormMode::Nfc)
}

pub(crate) fn is_letter(c: char) -> bool {
    (properties(c as u32) & UCD_LETTER) != 0
}

pub(crate) fn is_digit(c: char) -> bool {
    (properties(c as u32) & UCD_DIGIT) != 0
}

pub(crate) fn is_nonspacing_mark(c: char) -> bool {
    (properties(c as u32) & UCD_NONSPACING_MARK) != 0
}

fn words(heap: &Heap, s: &str) -> Result<Value, PrimError> {
    let mut list = VecDeque::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        let is_word = if ch.is_ascii() {
            ch.is_ascii_alphanumeric()
        } else {
            let p = properties(ch as u32);
            (p & (UCD_LETTER | UCD_DIGIT)) != 0
                || (start.is_some() && (p & UCD_NONSPACING_MARK) != 0)
        };
        if is_word {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(st) = start.take() {
            list.push_back(heap.alloc_text(s[st..idx].to_string())?);
        }
    }
    if let Some(st) = start {
        list.push_back(heap.alloc_text(s[st..].to_string())?);
    }
    Ok(heap.alloc_list(list)?)
}

fn decode_utf8_scalar(bytes: &[u8]) -> Option<(u32, usize)> {
    let b0 = *bytes.first()?;
    if b0 < 0x80 {
        return Some((u32::from(b0), 1));
    }
    if (0xc2..=0xdf).contains(&b0) {
        let b1 = *bytes.get(1)?;
        if (b1 & 0xc0) != 0x80 {
            return None;
        }
        return Some((((u32::from(b0 & 0x1f)) << 6) | u32::from(b1 & 0x3f), 2));
    }
    if (0xe0..=0xef).contains(&b0) {
        let b1 = *bytes.get(1)?;
        let b2 = *bytes.get(2)?;
        if (b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 {
            return None;
        }
        let cp =
            ((u32::from(b0 & 0x0f)) << 12) | ((u32::from(b1 & 0x3f)) << 6) | u32::from(b2 & 0x3f);
        if cp < 0x800 || (0xd800..=0xdfff).contains(&cp) {
            return None;
        }
        return Some((cp, 3));
    }
    if (0xf0..=0xf4).contains(&b0) {
        let b1 = *bytes.get(1)?;
        let b2 = *bytes.get(2)?;
        let b3 = *bytes.get(3)?;
        if (b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 || (b3 & 0xc0) != 0x80 {
            return None;
        }
        let cp = ((u32::from(b0 & 0x07)) << 18)
            | ((u32::from(b1 & 0x3f)) << 12)
            | ((u32::from(b2 & 0x3f)) << 6)
            | u32::from(b3 & 0x3f);
        if !(0x1_0000..=0x10_ffff).contains(&cp) {
            return None;
        }
        return Some((cp, 4));
    }
    None
}

/// Public Unicode 16.0.0 grapheme-boundary and display-width helpers shared with
/// diagnostic renderers (`mo-base`, `mo-fe`).
pub mod unicode16 {
    use super::{Boundary, decode_utf8_scalar, display_width_str, properties};

    /// Byte length of the next grapheme cluster in `s` (0 if `s` is empty).
    #[must_use]
    pub fn next_grapheme(s: &str) -> usize {
        if s.is_empty() {
            return 0;
        }
        let mut state = Boundary::default();
        for (idx, ch) in s.char_indices() {
            if state.next(properties(ch as u32)) && idx != 0 {
                return idx;
            }
        }
        s.len()
    }

    /// Byte length of the next grapheme cluster in `bytes`, or `None` if `bytes`
    /// is empty or invalid UTF-8 is encountered before the cluster ends.
    /// Matches `src/prim/unicode.c:mo_unicode16_next_grapheme`.
    #[must_use]
    pub fn next_grapheme_bytes(bytes: &[u8]) -> Option<usize> {
        if bytes.is_empty() {
            return None;
        }
        let mut state = Boundary::default();
        let mut at = 0usize;
        while at < bytes.len() {
            let here = at;
            let (cp, width) = decode_utf8_scalar(&bytes[at..])?;
            at += width;
            if state.next(properties(cp)) && here != 0 {
                return Some(here);
            }
        }
        Some(bytes.len())
    }

    /// Terminal display column width of `s` under Unicode 16.0.0.
    #[must_use]
    pub fn display_width(s: &str) -> u64 {
        display_width_str(s)
    }

    /// Terminal display column width of `bytes`, or `None` if `bytes` is not valid UTF-8.
    /// Matches `src/prim/unicode.c:mo_unicode16_display_width`.
    #[must_use]
    pub fn display_width_bytes(bytes: &[u8]) -> Option<u64> {
        let s = std::str::from_utf8(bytes).ok()?;
        Some(display_width_str(s))
    }
}

pub fn call(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    prim: PrimId,
    args: &[Value],
) -> Result<Value, PrimError> {
    match prim {
        PrimId::Unicode16Letter => Ok(Value::Bool(is_letter(args[0].as_char()))),
        PrimId::Unicode16Digit => Ok(Value::Bool(is_digit(args[0].as_char()))),
        PrimId::Unicode16NonspacingMark => Ok(Value::Bool(is_nonspacing_mark(args[0].as_char()))),
        PrimId::Unicode16Graphemes => graphemes(heap, args[0].as_text()),
        PrimId::Unicode16Words => words(heap, args[0].as_text()),
        PrimId::Unicode16DisplayWidth => {
            let width = display_width_str(args[0].as_text());
            Ok(Value::Int(i64::try_from(width).unwrap_or(i64::MAX)))
        }
        PrimId::Unicode16NormalizeNfc => normalize_nfc(heap, args[0].as_text()),
        PrimId::Unicode16NormalizeNfd => normalize_impl(heap, args[0].as_text(), NormMode::Nfd),
        PrimId::Unicode16StripMarks => {
            normalize_impl(heap, args[0].as_text(), NormMode::StripMarksNfc)
        }
        PrimId::Unicode16Lowercase => {
            let mut scratch = ScratchGuard::new(heap.budget());
            let s = casing_str(args[0].as_text(), true)?;
            scratch.charge(s.len())?;
            drop(scratch);
            Ok(heap.alloc_text(s)?)
        }
        PrimId::Unicode16Uppercase => {
            let mut scratch = ScratchGuard::new(heap.budget());
            let s = casing_str(args[0].as_text(), false)?;
            scratch.charge(s.len())?;
            drop(scratch);
            Ok(heap.alloc_text(s)?)
        }
        PrimId::Unicode16FtsPackChunk => fts_pack_chunk_prim(heap, types, result_ty, args),
        _ => unreachable!("non-Unicode16 primitive dispatched to unicode::call"),
    }
}

const FTS_NUM_PARTITIONS: usize = 128;

const FTS_PART_BOUNDS_127: [&[u8]; 127] = [
    b"1",
    b"15",
    b"2",
    b"3",
    b"4",
    b"5",
    b"6",
    b"7",
    b"8",
    b"9",
    b"a",
    b"a\x01",
    b"al",
    b"an",
    b"and\x01",
    b"ar",
    b"as",
    b"at",
    b"b",
    b"be",
    b"bo",
    b"bu",
    b"c",
    b"ch",
    b"co",
    b"com",
    b"con",
    b"d",
    b"de",
    b"di",
    b"do",
    b"e",
    b"en",
    b"ex",
    b"f",
    b"fa",
    b"fi",
    b"fo",
    b"fr",
    b"g",
    b"go",
    b"god\x01",
    b"gr",
    b"h",
    b"ha",
    b"he",
    b"he\x01",
    b"hi",
    b"his\x01",
    b"ho",
    b"i",
    b"in",
    b"in\x01",
    b"is",
    b"is\x01",
    b"it",
    b"j",
    b"je",
    b"k",
    b"l",
    b"la",
    b"le",
    b"li",
    b"lo",
    b"lord\x01",
    b"m",
    b"ma",
    b"me",
    b"mi",
    b"mo",
    b"my",
    b"n",
    b"ne",
    b"no",
    b"not\x01",
    b"o",
    b"of",
    b"of\x01",
    b"on",
    b"or",
    b"ou",
    b"p",
    b"pa",
    b"pe",
    b"po",
    b"pr",
    b"ps",
    b"r",
    b"re",
    b"ri",
    b"ro",
    b"s",
    b"sa",
    b"se",
    b"sh",
    b"si",
    b"so",
    b"st",
    b"su",
    b"t",
    b"th",
    b"tha",
    b"the",
    b"the\x01",
    b"thi",
    b"tho",
    b"to",
    b"to\x01",
    b"tr",
    b"u",
    b"v",
    b"w",
    b"wa",
    b"we",
    b"wh",
    b"wi",
    b"with\x01",
    b"wo",
    b"y",
    b"\x80",
    b"\xce",
    b"\xcf",
    b"\xd0",
    b"\xd7",
    b"\xd7\x99",
    b"\xd7\xa2",
    b"\xd8",
];

fn term_partition_128(bs: &[u8]) -> usize {
    FTS_PART_BOUNDS_127.partition_point(|bound| *bound <= bs)
}

fn cap_utf8_prefix(s: &str, eff_cap: usize) -> &str {
    if s.len() <= eff_cap {
        return s;
    }
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > eff_cap {
            break;
        }
        end = next;
    }
    &s[..end]
}

fn push_uvarint_u64(out: &mut Vec<u8>, mut val: u64) {
    while val >= 128 {
        out.push(((val % 128) as u8) + 128);
        val /= 128;
    }
    out.push(val as u8);
}

#[derive(Default)]
struct FtsDocTermAcc {
    tf: u32,
    wtf: u32,
    field_mask: u16,
    positions: Vec<u64>,
}

fn add_doc_term(
    doc_terms: &mut HashMap<String, FtsDocTermAcc>,
    tok: &str,
    weight_u32: u32,
    field_bit: u16,
    pos_opt: Option<u64>,
) -> Result<(), String> {
    if tok.is_empty() {
        return Ok(());
    }
    if let Some(acc) = doc_terms.get_mut(tok) {
        acc.tf = acc
            .tf
            .checked_add(1)
            .ok_or_else(|| "term frequency overflows u32".to_string())?;
        acc.wtf = acc
            .wtf
            .checked_add(weight_u32)
            .ok_or_else(|| "weighted term frequency overflows u32".to_string())?;
        acc.field_mask |= field_bit;
        if let Some(p) = pos_opt {
            acc.positions.push(p);
        }
    } else {
        let mut positions = Vec::new();
        if let Some(p) = pos_opt {
            positions.push(p);
        }
        doc_terms.insert(
            tok.to_string(),
            FtsDocTermAcc {
                tf: 1,
                wtf: weight_u32,
                field_mask: field_bit,
                positions,
            },
        );
    }
    Ok(())
}

fn pack_err(heap: &Heap, types: &TypeTable, result_ty: u32, msg: &str) -> Result<Value, PrimError> {
    let err = heap.alloc_text(msg.to_string())?;
    Ok(heap.make_result(types, result_ty, Err(err))?)
}

fn fts_pack_chunk_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, PrimError> {
    let ok_tuple_ty = types.get(result_ty).cases[0].fields[0].ty;
    let Some(ok_layout) = types.find_tuple_layout(ok_tuple_ty) else {
        return Err(PrimError::Outside(
            "missing Ok tuple layout for Unicode16.fts_pack_chunk",
        ));
    };

    let texts = args[0].as_list();
    let field_ids = args[1].as_list();
    let weights = args[2].as_list();
    let doc_field_counts = args[3].as_list();
    let doc_scope_ids = args[4].as_list();
    let start_doc_id = args[5].as_int();
    let max_token_bytes = args[6].as_int();
    let store_positions = args[7].as_bool();

    if texts.len() != field_ids.len() || texts.len() != weights.len() {
        return pack_err(
            heap,
            types,
            result_ty,
            "texts, field_ids, and weights lists must have equal lengths",
        );
    }
    if doc_field_counts.len() != doc_scope_ids.len() {
        return pack_err(
            heap,
            types,
            result_ty,
            "doc_field_counts and doc_scope_ids lists must have equal lengths",
        );
    }
    if start_doc_id < 1 {
        return pack_err(heap, types, result_ty, "start_doc_id must be >= 1");
    }
    if (start_doc_id as u128) + (doc_field_counts.len() as u128) > u128::from(u32::MAX) + 1 {
        return pack_err(heap, types, result_ty, "doc_id range exceeds u32");
    }
    if max_token_bytes < 4 {
        return pack_err(heap, types, result_ty, "max_token_bytes must be >= 4");
    }
    let eff_cap = (max_token_bytes as usize).clamp(4, 65535);

    let mut total_expected_fields = 0usize;
    for fc_val in doc_field_counts {
        let fc = fc_val.as_int();
        if fc < 0 {
            return pack_err(
                heap,
                types,
                result_ty,
                "doc_field_counts cannot be negative",
            );
        }
        let Some(sum) = usize::try_from(fc)
            .ok()
            .and_then(|n| total_expected_fields.checked_add(n))
        else {
            return pack_err(heap, types, result_ty, "field count sum overflows");
        };
        total_expected_fields = sum;
    }
    if total_expected_fields != texts.len() {
        return pack_err(
            heap,
            types,
            result_ty,
            "sum(doc_field_counts) does not match texts.len()",
        );
    }

    let num_docs = doc_field_counts.len();
    if (num_docs as u64) > MO_LIMIT_COLLECTION_SIZE {
        return Err(PrimError::OutOfMemory(Some(
            "fts_pack_chunk document count exceeds MO_LIMIT_COLLECTION_SIZE",
        )));
    }

    let mut scratch = ScratchGuard::new(heap.budget());
    let mut part_bufs: Vec<Vec<u8>> = (0..FTS_NUM_PARTITIONS).map(|_| Vec::new()).collect();
    let mut doc_tokens_out: VecDeque<Value> = VecDeque::with_capacity(num_docs);
    let mut doc_wlens_out: VecDeque<Value> = VecDeque::with_capacity(num_docs);
    let mut docterms_out: VecDeque<Value> = VecDeque::with_capacity(num_docs);

    let mut texts_iter = texts.iter();
    let mut fids_iter = field_ids.iter();
    let mut weights_iter = weights.iter();

    let mut doc_terms: HashMap<String, FtsDocTermAcc> = HashMap::new();
    let mut term_list: Vec<(String, FtsDocTermAcc)> = Vec::new();
    let mut ascii_buf: Vec<u8> = Vec::with_capacity(eff_cap);
    let mut pos_scratch: Vec<u8> = Vec::new();

    for (d_idx, (fc_val, sid_val)) in doc_field_counts
        .iter()
        .zip(doc_scope_ids.iter())
        .enumerate()
    {
        let iid = u32::try_from(start_doc_id + i64::try_from(d_idx).unwrap_or(0))
            .map_err(|_| PrimError::Overflow("doc_id exceeds u32"))?;
        let sid_i64 = sid_val.as_int();
        if !(0..=65535).contains(&sid_i64) {
            return pack_err(heap, types, result_ty, "scope_id must be in 0..=65535");
        }
        let sid_u16 = sid_i64 as u16;
        let fc = fc_val.as_int() as usize;

        doc_terms.clear();
        let mut doc_tokens: u64 = 0;
        let mut doc_wlen: u64 = 0;
        let mut cur_pos: u64 = 0;

        for _ in 0..fc {
            let text_val = texts_iter.next().ok_or(PrimError::Outside(
                "internal field iterator mismatch in fts_pack_chunk",
            ))?;
            let fid_val = fids_iter.next().ok_or(PrimError::Outside(
                "internal field iterator mismatch in fts_pack_chunk",
            ))?;
            let w_val = weights_iter.next().ok_or(PrimError::Outside(
                "internal field iterator mismatch in fts_pack_chunk",
            ))?;

            let fid = fid_val.as_int();
            if fid < 0 {
                return pack_err(heap, types, result_ty, "field_id must be >= 0");
            }
            let w = w_val.as_int();
            if w <= 0 || w > i64::from(u32::MAX) {
                return pack_err(
                    heap,
                    types,
                    result_ty,
                    "field weight must be in 1..=4294967295",
                );
            }
            let w_u32 = w as u32;
            let field_bit = 1u16 << (fid.min(15) as u32);
            let text = text_val.as_text();

            if text.is_ascii() {
                let bytes = text.as_bytes();
                let mut i = 0usize;
                while i < bytes.len() {
                    if !bytes[i].is_ascii_alphanumeric() {
                        i += 1;
                        continue;
                    }
                    ascii_buf.clear();
                    while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                        if ascii_buf.len() < eff_cap {
                            ascii_buf.push(bytes[i].to_ascii_lowercase());
                        }
                        i += 1;
                    }
                    let tok_str = std::str::from_utf8(&ascii_buf).map_err(|_| {
                        PrimError::Outside("non-utf8 ascii token in fts_pack_chunk")
                    })?;
                    let pos_opt = store_positions.then_some(cur_pos);
                    if let Err(msg) =
                        add_doc_term(&mut doc_terms, tok_str, w_u32, field_bit, pos_opt)
                    {
                        return pack_err(heap, types, result_ty, &msg);
                    }
                    doc_tokens += 1;
                    doc_wlen += u64::from(w_u32);
                    cur_pos += 1;
                }
            } else {
                let stripped = normalize_to_string(&mut scratch, text, NormMode::StripMarksNfc)?;
                let lower = casing_str(&stripped, true)?;
                let mut word_start: Option<usize> = None;
                for (idx, ch) in lower.char_indices() {
                    let is_word = if ch.is_ascii() {
                        ch.is_ascii_alphanumeric()
                    } else {
                        let p = properties(ch as u32);
                        (p & (UCD_LETTER | UCD_DIGIT)) != 0
                            || (word_start.is_some() && (p & UCD_NONSPACING_MARK) != 0)
                    };
                    if is_word {
                        if word_start.is_none() {
                            word_start = Some(idx);
                        }
                    } else if let Some(st) = word_start.take() {
                        let raw_w = &lower[st..idx];
                        let folded: Cow<'_, str> = if raw_w.contains('\u{03c2}') {
                            Cow::Owned(raw_w.replace('\u{03c2}', "\u{03c3}"))
                        } else {
                            Cow::Borrowed(raw_w)
                        };
                        let capped = cap_utf8_prefix(&folded, eff_cap);
                        if !capped.is_empty() {
                            let pos_opt = store_positions.then_some(cur_pos);
                            if let Err(msg) =
                                add_doc_term(&mut doc_terms, capped, w_u32, field_bit, pos_opt)
                            {
                                return pack_err(heap, types, result_ty, &msg);
                            }
                            doc_tokens += 1;
                            doc_wlen += u64::from(w_u32);
                            cur_pos += 1;
                        }
                    }
                }
                if let Some(st) = word_start {
                    let raw_w = &lower[st..];
                    let folded: Cow<'_, str> = if raw_w.contains('\u{03c2}') {
                        Cow::Owned(raw_w.replace('\u{03c2}', "\u{03c3}"))
                    } else {
                        Cow::Borrowed(raw_w)
                    };
                    let capped = cap_utf8_prefix(&folded, eff_cap);
                    if !capped.is_empty() {
                        let pos_opt = store_positions.then_some(cur_pos);
                        if let Err(msg) =
                            add_doc_term(&mut doc_terms, capped, w_u32, field_bit, pos_opt)
                        {
                            return pack_err(heap, types, result_ty, &msg);
                        }
                        doc_tokens += 1;
                        doc_wlen += u64::from(w_u32);
                        cur_pos += 1;
                    }
                }
            }

            cur_pos += 1024;
        }

        let doc_tokens_i64 =
            i64::try_from(doc_tokens).map_err(|_| PrimError::Overflow("doc_tokens exceeds Int"))?;
        let doc_wlen_i64 =
            i64::try_from(doc_wlen).map_err(|_| PrimError::Overflow("doc_wlen exceeds Int"))?;
        let doc_wlen_u32 = match u32::try_from(doc_wlen) {
            Ok(v) => v,
            Err(_) => {
                return pack_err(
                    heap,
                    types,
                    result_ty,
                    "document weighted length exceeds u32",
                );
            }
        };

        doc_tokens_out.push_back(Value::Int(doc_tokens_i64));
        doc_wlens_out.push_back(Value::Int(doc_wlen_i64));

        term_list.clear();
        term_list.extend(doc_terms.drain());
        term_list.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        let n_terms_u32 = u32::try_from(term_list.len())
            .map_err(|_| PrimError::Overflow("document unique term count exceeds u32"))?;
        let mut docterms_len = 4usize;
        for (term, _) in &term_list {
            docterms_len = docterms_len.saturating_add(2 + term.len());
        }
        check_value_bytes_fit(docterms_len)?;
        let mut docterms_blob = Vec::with_capacity(docterms_len);
        docterms_blob.extend_from_slice(&n_terms_u32.to_be_bytes());

        for (term, acc) in &term_list {
            let t_bs = term.as_bytes();
            let tlen_u16 = u16::try_from(t_bs.len())
                .map_err(|_| PrimError::Outside("term byte length exceeds u16"))?;
            docterms_blob.extend_from_slice(&tlen_u16.to_be_bytes());
            docterms_blob.extend_from_slice(t_bs);

            let part = term_partition_128(t_bs);
            let pbuf = &mut part_bufs[part];
            pbuf.extend_from_slice(&tlen_u16.to_be_bytes());
            pbuf.extend_from_slice(t_bs);
            pbuf.extend_from_slice(&iid.to_be_bytes());
            pbuf.extend_from_slice(&doc_wlen_u32.to_be_bytes());
            pbuf.extend_from_slice(&acc.tf.to_be_bytes());
            pbuf.extend_from_slice(&acc.wtf.to_be_bytes());
            pbuf.extend_from_slice(&acc.field_mask.to_be_bytes());
            pbuf.extend_from_slice(&sid_u16.to_be_bytes());

            if store_positions {
                pos_scratch.clear();
                push_uvarint_u64(&mut pos_scratch, acc.positions.len() as u64);
                let mut prev = 0u64;
                for &p in &acc.positions {
                    push_uvarint_u64(&mut pos_scratch, p - prev);
                    prev = p;
                }
                let plen_u32 = u32::try_from(pos_scratch.len())
                    .map_err(|_| PrimError::Overflow("position blob length exceeds u32"))?;
                pbuf.extend_from_slice(&plen_u32.to_be_bytes());
                pbuf.extend_from_slice(&pos_scratch);
            } else {
                pbuf.extend_from_slice(&0u32.to_be_bytes());
            }
        }

        docterms_out.push_back(heap.alloc_bytes(docterms_blob)?);
    }

    drop(scratch);
    let mut part_vals: VecDeque<Value> = VecDeque::with_capacity(FTS_NUM_PARTITIONS);
    for pbuf in part_bufs {
        check_value_bytes_fit(pbuf.len())?;
        part_vals.push_back(heap.alloc_bytes(pbuf)?);
    }

    let dt_list = heap.alloc_list(doc_tokens_out)?;
    let dw_list = heap.alloc_list(doc_wlens_out)?;
    let dterms_list = heap.alloc_list(docterms_out)?;
    let parts_list = heap.alloc_list(part_vals)?;
    let tuple_val = heap.construct(
        types,
        ok_layout,
        vec![dt_list, dw_list, dterms_list, parts_list],
    )?;
    Ok(heap.make_result(types, result_ty, Ok(tuple_val))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode16_basics_and_edge_cases() {
        let heap = Heap::new(4 * 1024 * 1024);

        // Lowercase / Uppercase including German ß and Greek Final Sigma.
        assert_eq!(casing_str("Ça", true).unwrap(), "ça");
        assert_eq!(casing_str("Straße", false).unwrap(), "STRASSE");
        assert_eq!(casing_str("ΟΣ", true).unwrap(), "ος");
        assert_eq!(casing_str("ΟΣΟΣ", true).unwrap(), "οσος");
        assert_eq!(casing_str("ΟΣ'Α", true).unwrap(), "οσ'α");
        assert_eq!(casing_str("ΟΣ'", true).unwrap(), "ος'");
        assert_eq!(casing_str("Σ", true).unwrap(), "σ");
        assert_eq!(casing_str("AΣ\u{0345}", true).unwrap(), "aς\u{0345}");
        assert_eq!(casing_str("AΣ\u{0345}A", true).unwrap(), "aσ\u{0345}a");

        // Graphemes & display width (flags, keycaps, controls, combining marks).
        assert_eq!(graphemes_slices("e\u{0301}🇨🇦"), vec!["e\u{0301}", "🇨🇦"]);
        assert_eq!(display_width_str("e\u{0301}🇨🇦"), 3);
        assert_eq!(display_width_str("\x00\t\n\r\n\x1f\x7f\u{80}\u{9f}"), 0);
        assert_eq!(display_width_str("🇺"), 1);
        assert_eq!(display_width_str("🇺🇸"), 2);
        assert_eq!(display_width_str("🇺🇸🇨"), 3);
        assert_eq!(display_width_str("🇺🇸🇨🇦"), 4);
        assert_eq!(display_width_str("1\u{fe0f}\u{20e3}"), 2);
        assert_eq!(display_width_str("1\u{20e3}"), 2);
        assert_eq!(display_width_str("1\u{fe0e}\u{20e3}"), 1);
        assert_eq!(display_width_str("\u{20e3}"), 0);

        // NFC normalization including Hangul & adversarial long combining mark run (>32 marks).
        let nfc = normalize_nfc(&heap, "e\u{0301}").unwrap();
        assert_eq!(nfc.as_text(), "\u{00e9}");

        let hangul = normalize_nfc(&heap, "\u{1100}\u{1161}\u{11a8}").unwrap();
        assert_eq!(hangul.as_text(), "\u{ac01}");

        // 40 combining marks in descending CCC order exercises the counting-sort path.
        let mut marks = String::from("a");
        for _ in 0..20 {
            marks.push('\u{0301}'); // ccc 230
            marks.push('\u{0323}'); // ccc 220
        }
        let sorted = normalize_nfc(&heap, &marks).unwrap();
        // NFC should compose a + first \u{0323} -> \u{1ea1}, followed by remaining 19 \u{0323} then 20 \u{0301}.
        let mut expected = String::from("\u{1ea1}");
        for _ in 0..19 {
            expected.push('\u{0323}');
        }
        for _ in 0..20 {
            expected.push('\u{0301}');
        }
        assert_eq!(sorted.as_text(), expected);

        // letter? and digit?
        assert!(is_letter('é'));
        assert!(is_letter('ǅ'));
        assert!(is_letter('ʰ'));
        assert!(is_letter('界'));
        assert!(is_letter('\u{10400}'));
        assert!(!is_letter('١'));
        assert!(is_digit('١'));
        assert!(is_digit('\u{10d40}'));
        assert!(!is_digit('²'));
        assert!(!is_digit('Ⅳ'));
        assert!(!is_letter('\u{0345}'));
        assert!(is_nonspacing_mark('\u{0301}'));
        assert!(is_nonspacing_mark('\u{0345}'));
        assert!(is_nonspacing_mark('\u{05b0}'));
        assert!(!is_nonspacing_mark('a'));

        let nfd = normalize_impl(&heap, "é", NormMode::Nfd).expect("nfd");
        assert_eq!(nfd.as_text(), "e\u{0301}");

        // Polytonic Greek, pointed Hebrew, and French accents strip Mn cleanly.
        assert_eq!(
            normalize_impl(&heap, "ἀγάπῃ δικαιοσύνη πίστις", NormMode::StripMarksNfc)
                .expect("strip greek")
                .as_text(),
            "αγαπη δικαιοσυνη πιστις"
        );
        assert_eq!(
            normalize_impl(&heap, "יְהוָה חֶסֶד בְּרִית", NormMode::StripMarksNfc)
                .expect("strip hebrew")
                .as_text(),
            "יהוה חסד ברית"
        );
        assert_eq!(
            normalize_impl(&heap, "Café Résumé", NormMode::StripMarksNfc)
                .expect("strip french")
                .as_text(),
            "Cafe Resume"
        );

        let w_heb = words(&heap, "כָּל־הָאָרֶץ׃ ἀγάπη·πίστις Arvo_v2").expect("words");
        let w_strs: Vec<&str> = w_heb.as_list().iter().map(Value::as_text).collect();
        assert_eq!(w_strs, vec!["כָּל", "הָאָרֶץ", "ἀγάπη", "πίστις", "Arvo", "v2"]);

        // 128-partition boundary table is strictly sorted and monotonic across UTF-8 byte order.
        for pair in FTS_PART_BOUNDS_127.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        assert_eq!(term_partition_128(b"0"), 0);
        assert_eq!(term_partition_128(b"\xff"), 127);
        let boundary_samples: Vec<&[u8]> = vec![
            b"123",
            b"aa",
            b"am",
            b"t",
            b"tg",
            b"th",
            b"the",
            b"thf",
            b"ti",
            b"zz",
            "\u{0391}".as_bytes(),         // 0xCE ...
            "\u{03b1}\u{03b3}".as_bytes(), // Greek CE
            "πίστις".as_bytes(),           // Greek CF
            "יהוה".as_bytes(),             // Hebrew D7
        ];
        for pair in boundary_samples.windows(2) {
            assert!(pair[0] <= pair[1]);
            assert!(term_partition_128(pair[0]) <= term_partition_128(pair[1]));
        }
        assert_eq!(cap_utf8_prefix("αγαπη", 4), "αγ");
    }
}
