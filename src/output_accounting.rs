//! Exact UTF-16 and compact JSON string accounting with portable fallbacks.
//!
//! No output or padding bytes are read outside the input slice. Architecture
//! dispatch is compile-time only when the relevant baseline feature is present.

pub(crate) fn utf16_units(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        counts(text.as_bytes(), false)
    }
}

pub(crate) fn json_payload_bytes(text: &str) -> u64 {
    // Bound scalar sums even on 32-bit targets.
    if text.len()<=1024*1024 {
        return text.len() as u64+counts(text.as_bytes(),true) as u64;
    }
    let extra = text.as_bytes().chunks(1024 * 1024).fold(0u64, |n, part| {
        n.saturating_add(counts(part, true) as u64)
    });
    (text.len() as u64).saturating_add(extra)
}

/// Payload bytes for one character after two compact JSON string escapes,
/// excluding both layers' surrounding quotes. Serde JSON preserves UTF-8.
#[inline]
pub(crate) fn nested_json_char_bytes(c:char)->u64{
    match c{
        '"'|'\\'=>4,
        '\x08'|'\t'|'\n'|'\x0c'|'\r'=>3,
        '\0'..='\x1f'=>7,
        _=>c.len_utf8() as u64,
    }
}

#[inline]
fn counts(bytes: &[u8], json: bool) -> usize {
    if bytes.len()<16{return scalar(bytes,json);}
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    { return neon(bytes, json); }
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    { return sse2(bytes, json); }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", target_feature = "sse2")
    )))]
    scalar(bytes, json)
}

const JSON_EXTRA:[u8;256]={
    let mut table=[0;256];
    let mut i=0;
    while i<32{table[i]=5;i+=1;}
    table[8]=1;table[9]=1;table[10]=1;table[12]=1;table[13]=1;
    table[b'"' as usize]=1;table[b'\\' as usize]=1;
    table
};
fn scalar(bytes: &[u8], json: bool) -> usize {
    if json {
        bytes.iter().map(|&b|JSON_EXTRA[b as usize] as usize).sum()
    } else {
        bytes.iter().map(|&b| usize::from(b & 0xc0 != 0x80) + usize::from(b >= 0xf0)).sum()
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
fn neon(bytes: &[u8], json: bool) -> usize {
    use std::arch::aarch64::*;
    let mut total = 0usize;
    // SAFETY: NEON is enabled for this target. Each unaligned load is
    // exactly one complete 16-byte chunk; lane sums are at most 5*32.
    unsafe {
        // The first 64 entries include every control byte and the quote.
        // TBL returns zero for larger indices (including UTF-8 bytes).
        // Backslash is the only remaining byte with nonzero escape cost.
        let table = uint8x16x4_t(
            vld1q_u8(JSON_EXTRA[..16].as_ptr()),
            vld1q_u8(JSON_EXTRA[16..32].as_ptr()),
            vld1q_u8(JSON_EXTRA[32..48].as_ptr()),
            vld1q_u8(JSON_EXTRA[48..64].as_ptr()),
        );
        let slash = vdupq_n_u8(b'\\');
        let one = vdupq_n_u8(1);
        let continuation_mask = vdupq_n_u8(0xc0);
        let continuation = vdupq_n_u8(0x80);
        let four_byte_lead = vdupq_n_u8(0xf0);
        let mut chunks = bytes.chunks_exact(16);
        loop {
            let mut accum = vdupq_n_u8(0);
            let mut count = 0;
            for part in chunks.by_ref().take(32) {
                let v = vld1q_u8(part.as_ptr());
                let lanes = if json {
                    // Subtracting the all-ones comparison mask adds one
                    // modulo 256 precisely on backslash lanes.
                    vsubq_u8(vqtbl4q_u8(table, v), vceqq_u8(v, slash))
                } else {
                    let cont = vceqq_u8(vandq_u8(v, continuation_mask), continuation);
                    let lead = vcgeq_u8(v, four_byte_lead);
                    vaddq_u8(vbicq_u8(one, cont), vandq_u8(lead, one))
                };
                accum = vaddq_u8(accum, lanes);
                count += 1;
            }
            total = total.saturating_add(vaddlvq_u8(accum) as usize);
            if count < 32 { break; }
        }
        total.saturating_add(scalar(chunks.remainder(), json))
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
fn sse2(bytes: &[u8], json: bool) -> usize {
    use std::arch::x86_64::*;
    let mut total = 0usize;
    // SAFETY: SSE2 is part of the selected target's feature set; every
    // unaligned vector load is bounded by chunks_exact. All lane values
    // are 0..5 and no lane accumulates more than 160 before widening.
    unsafe {
        let zero = _mm_setzero_si128();
        let one = _mm_set1_epi8(1);
        let mut chunks = bytes.chunks_exact(16);
        loop {
            let mut accum = zero;
            let mut count = 0;
            for part in chunks.by_ref().take(32) {
                let v = _mm_loadu_si128(part.as_ptr().cast());
                let lanes = if json {
                    let control = _mm_cmpeq_epi8(_mm_and_si128(v, _mm_set1_epi8(0xe0u8 as i8)), zero);
                    // Signed range comparisons are valid: high UTF-8
                    // bytes are negative and fail the lower bound.
                    let short = _mm_or_si128(
                        _mm_and_si128(_mm_cmpgt_epi8(v, _mm_set1_epi8(7)), _mm_cmpgt_epi8(_mm_set1_epi8(11), v)),
                        _mm_and_si128(_mm_cmpgt_epi8(v, _mm_set1_epi8(11)), _mm_cmpgt_epi8(_mm_set1_epi8(14), v)),
                    );
                    let punctuation = _mm_or_si128(_mm_cmpeq_epi8(v,_mm_set1_epi8(34)),_mm_cmpeq_epi8(v,_mm_set1_epi8(92)));
                    _mm_add_epi8(_mm_sub_epi8(_mm_and_si128(control,_mm_set1_epi8(5)),_mm_and_si128(short,_mm_set1_epi8(4))),
                        _mm_and_si128(punctuation,one))
                } else {
                    let cont = _mm_cmpeq_epi8(_mm_and_si128(v,_mm_set1_epi8(0xc0u8 as i8)),_mm_set1_epi8(0x80u8 as i8));
                    let lead = _mm_cmpeq_epi8(_mm_and_si128(v,_mm_set1_epi8(0xf0u8 as i8)),_mm_set1_epi8(0xf0u8 as i8));
                    _mm_add_epi8(_mm_andnot_si128(cont,one),_mm_and_si128(lead,one))
                };
                accum = _mm_add_epi8(accum, lanes);
                count += 1;
            }
            let sum = _mm_sad_epu8(accum,zero);
            total = total.saturating_add(_mm_cvtsi128_si64(sum) as usize)
                .saturating_add(_mm_cvtsi128_si64(_mm_srli_si128::<8>(sum)) as usize);
            if count < 32 { break; }
        }
        total.saturating_add(scalar(chunks.remainder(),json))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_character_cost_matches_compact_serializer(){
        let chars=(0..=127).filter_map(char::from_u32).chain(['é','İ','中','🦀','\u{2028}','\u{10ffff}']);
        for c in chars{
            let once=serde_json::to_string(&c.to_string()).unwrap();
            let twice=serde_json::to_string(&once).unwrap();
            assert_eq!(nested_json_char_bytes(c),twice.len() as u64-6,"{c:?}");
        }
    }

    #[test]
    fn all_byte_values_and_alignment_boundaries_match_scalar() {
        // Raw bytes are intentional: exercise every possible SIMD lane
        // value, including bytes that are invalid in a UTF-8 string.
        let bytes: Vec<u8> = (0..8192).map(|i| (i*31+i/11) as u8).collect();
        for start in 0..32 {
            for len in [0,1,15,16,17,31,32,33,511,512,513,1024,4096] {
                let part=&bytes[start..start+len];
                for json in [false,true] { assert_eq!(counts(part,json),scalar(part,json)); }
            }
        }
        for byte in 0..=255u8 {
            let part=vec![byte;1025];
            for json in [false,true] { assert_eq!(counts(&part,json),scalar(&part,json)); }
        }
        let text = "abc\u{0001}\n\"\\é中🦀".repeat(1000);
        assert_eq!(utf16_units(&text),text.encode_utf16().count());
        assert_eq!(json_payload_bytes(&text),text.len() as u64+scalar(text.as_bytes(),true) as u64);
    }

    #[test]
    fn short_and_long_source_lines_match_independent_json_serialization(){
        let fragments=["plain code", "\"quoted\"\\path", "\t\n\r\u{0001}", "é中🦀", "\u{007f}"];
        for fragment in fragments{
            for n in 0..140{
                let body=fragment.repeat(n);
                assert_eq!(json_payload_bytes(&body),serde_json::to_string(&body).unwrap().len() as u64-2);
                assert_eq!(utf16_units(&body),body.encode_utf16().count());
            }
        }
    }
}
