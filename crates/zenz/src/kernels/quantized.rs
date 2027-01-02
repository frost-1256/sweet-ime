//! Native quantized weight matrices (`IQ4_XS` and `Q8_0`) and SIMD matmul
//! kernels that operate directly on GGUF / SWZENZ02 block layouts without
//! expanding weights to F32 or re-quantizing to `Q8Matrix`.

use std::sync::Arc;

#[cfg(target_arch = "x86_64")]
use super::has_avx512vnni;
use super::{
    GROUP, Product, Q8Matrix, QuantizedRows, QuantizedRowsView, SendPtr, parallel_run, pool,
};
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
use super::{has_avx2_fma, has_avxvnni};
use crate::model::f16_to_f32;
use std::ops::Range;

/// Number of weights per GGML `IQ4_XS` super-block.
pub const IQ4_XS_BLOCK_ELEMS: usize = 256;
/// Encoded byte size of one GGML `IQ4_XS` super-block (`f16 d`, `u16 scales_h`,
/// `[u8; 4] scales_l`, `[u8; 128] qs`).
pub const IQ4_XS_BLOCK_BYTES: usize = 136;

/// Number of weights per GGML `Q8_0` block.
pub const Q8_0_BLOCK_ELEMS: usize = 32;
/// Encoded byte size of one GGML `Q8_0` block (`f16 d`, `[i8; 32] qs`).
pub const Q8_0_BLOCK_BYTES: usize = 34;

/// Non-linear 4-bit lookup table from llama.cpp (`kvalues_iq4nl`).
pub const KVALUES_IQ4NL: [i8; 16] = [
    -127, -104, -83, -65, -49, -35, -22, -10, 1, 13, 25, 38, 53, 69, 89, 113,
];

/// Backing storage for raw quantized weight bytes: either an owned shared slice
/// or a byte range inside a memory-mapped model file.
#[derive(Clone)]
pub(crate) enum RawBytes {
    Owned(Arc<[u8]>),
    Mapped {
        map: Arc<memmap2::Mmap>,
        offset: usize,
        len: usize,
    },
}

impl RawBytes {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            RawBytes::Owned(b) => b,
            RawBytes::Mapped { map, offset, len } => &map[*offset..*offset + *len],
        }
    }
}

/// Native GGML `IQ4_XS` weight matrix `[k, n]`, stored in GGUF row-major
/// `[n, k]` order (each output column `j in 0..n` is `k / 256` contiguous
/// 136-byte super-blocks).
#[derive(Clone)]
pub struct Iq4XsMatrix {
    k: usize,
    n: usize,
    row_bytes: usize,
    data: RawBytes,
}

impl Iq4XsMatrix {
    pub fn k(&self) -> usize {
        self.k
    }

    pub fn n(&self) -> usize {
        self.n
    }

    pub fn bytes(&self) -> &[u8] {
        self.data.as_slice()
    }

    pub fn expected_bytes(k: usize, n: usize) -> Option<usize> {
        if k == 0 || !k.is_multiple_of(IQ4_XS_BLOCK_ELEMS) {
            return None;
        }
        (k / IQ4_XS_BLOCK_ELEMS)
            .checked_mul(IQ4_XS_BLOCK_BYTES)?
            .checked_mul(n)
    }

    pub(crate) fn from_raw(k: usize, n: usize, data: RawBytes) -> Option<Self> {
        let need = Self::expected_bytes(k, n)?;
        if data.as_slice().len() != need {
            return None;
        }
        let row_bytes = (k / IQ4_XS_BLOCK_ELEMS) * IQ4_XS_BLOCK_BYTES;
        Some(Self {
            k,
            n,
            row_bytes,
            data,
        })
    }

    pub fn from_owned(k: usize, n: usize, bytes: Arc<[u8]>) -> Option<Self> {
        Self::from_raw(k, n, RawBytes::Owned(bytes))
    }

    pub fn from_mapped(
        k: usize,
        n: usize,
        map: &Arc<memmap2::Mmap>,
        offset: usize,
        len: usize,
    ) -> Option<Self> {
        let need = Self::expected_bytes(k, n)?;
        if len != need || offset.checked_add(len).is_none_or(|end| end > map.len()) {
            return None;
        }
        Self::from_raw(
            k,
            n,
            RawBytes::Mapped {
                map: Arc::clone(map),
                offset,
                len,
            },
        )
    }
}

/// Strip-packed `Q8_0` weights `[n_blocks, k / 4, 16, 4]` paired with
/// per-group `f16` block scales (`[n_blocks, k / 32, 16]`), precomputed
/// weight sums (`[n_blocks, k / 32, 16]`), and precomputed AVX2 pairing masks,
/// enabling `Q8Matrix`-speed outer-product AVX2 kernels with exact `Q8_0` math.
pub(crate) struct Q8_0Strips {
    n_blocks: usize,
    k_pad: usize,
    groups: usize,
    n: usize,
    data: Q8_0StripData,
}

enum Q8_0StripData {
    Owned {
        q: Vec<i8>,
        d_f16: Vec<u16>,
        w_sum: Vec<i16>,
        pair: Vec<u32>,
    },
    Mapped {
        map: Arc<memmap2::Mmap>,
        q: usize,
        d_f16: usize,
        w_sum: usize,
        pair: usize,
    },
}

/// Returns whether this process's active SIMD backend consumes `Q8_0Strips`
/// (shifted 7-bit AVX2+FMA+F16C without VNNI). Other backends read native
/// `Q8_0` blocks directly and should skip building `.q80` caches.
#[inline]
pub(crate) fn can_consume_q8_0_strips() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        super::activation_qmax() == 63 && has_avx2_fma_f16c()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

pub(crate) fn pairable_group_portable(group: &[i8; GROUP * 16]) -> bool {
    const { assert!(GROUP == 32) };
    let limit = i32::from(i16::MAX / 127);
    for pair in group.as_chunks::<128>().0 {
        for even in (0..64).step_by(2) {
            let a0 = i32::from(pair[even]);
            let a1 = i32::from(pair[even + 1]);
            let b0 = i32::from(pair[even + 64]);
            let b1 = i32::from(pair[even + 65]);
            let pos = a0.max(0) + a1.max(0) + b0.max(0) + b1.max(0);
            let neg = (-a0).max(0) + (-a1).max(0) + (-b0).max(0) + (-b1).max(0);
            if pos > limit || neg > limit {
                return false;
            }
        }
    }
    true
}

#[inline]
fn pairable_group_dispatch(group: &[i8; GROUP * 16]) -> bool {
    #[cfg(target_arch = "x86_64")]
    if super::has_avx2_fma() {
        return unsafe { super::avx2::pairable_group(group) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        pairable_group_portable(group)
    }
    #[cfg(target_arch = "x86_64")]
    {
        pairable_group_portable(group)
    }
}

impl Q8_0Strips {
    #[inline]
    pub(crate) fn q_len(&self) -> usize {
        self.n_blocks * self.k_pad * 16
    }

    #[inline]
    pub(crate) fn meta_len(&self) -> usize {
        self.n_blocks * self.groups * 16
    }

    #[inline]
    pub(crate) fn pair_len(&self) -> usize {
        self.n_blocks * self.groups.div_ceil(32)
    }

    #[inline]
    pub(crate) fn q(&self) -> &[i8] {
        match &self.data {
            Q8_0StripData::Owned { q, .. } => q,
            Q8_0StripData::Mapped { map, q, .. } => {
                let bytes = &map[*q..*q + self.q_len()];
                // SAFETY: i8 has the size and alignment of u8.
                unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const i8, bytes.len()) }
            }
        }
    }

    #[inline]
    pub(crate) fn d_f16(&self) -> &[u16] {
        match &self.data {
            Q8_0StripData::Owned { d_f16, .. } => d_f16,
            Q8_0StripData::Mapped { map, d_f16, .. } => {
                let bytes = &map[*d_f16..*d_f16 + self.meta_len() * 2];
                // SAFETY: `mapped` checked bounds and 2-byte alignment.
                unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, self.meta_len()) }
            }
        }
    }

    #[inline]
    pub(crate) fn w_sum(&self) -> &[i16] {
        match &self.data {
            Q8_0StripData::Owned { w_sum, .. } => w_sum,
            Q8_0StripData::Mapped { map, w_sum, .. } => {
                let bytes = &map[*w_sum..*w_sum + self.meta_len() * 2];
                // SAFETY: `mapped` checked bounds and 2-byte alignment.
                unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const i16, self.meta_len()) }
            }
        }
    }

    #[inline]
    pub(crate) fn pair_words(&self) -> &[u32] {
        match &self.data {
            Q8_0StripData::Owned { pair, .. } => pair,
            Q8_0StripData::Mapped { map, pair, .. } => {
                let bytes = &map[*pair..*pair + self.pair_len() * 4];
                // SAFETY: `mapped` checked bounds and 4-byte alignment.
                unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u32, self.pair_len()) }
            }
        }
    }

    pub(crate) fn packed_bytes(k: usize, n: usize) -> Option<(usize, usize, usize, usize)> {
        if k == 0 || !k.is_multiple_of(Q8_0_BLOCK_ELEMS) {
            return None;
        }
        let n_blocks = n.div_ceil(16);
        let groups = k / Q8_0_BLOCK_ELEMS;
        let words = groups.div_ceil(32);
        Some((
            n_blocks.checked_mul(k)?.checked_mul(16)?,
            n_blocks.checked_mul(groups)?.checked_mul(16 * 2)?,
            n_blocks.checked_mul(groups)?.checked_mul(16 * 2)?,
            n_blocks.checked_mul(words)?.checked_mul(4)?,
        ))
    }

    pub(crate) fn mapped(
        map: &Arc<memmap2::Mmap>,
        k: usize,
        n: usize,
        q: usize,
        d_f16: usize,
        w_sum: usize,
        pair: usize,
    ) -> Option<Self> {
        let (q_len, d_len, ws_len, pair_len) = Self::packed_bytes(k, n)?;
        let fits =
            |off: usize, len: usize| off.checked_add(len).is_some_and(|end| end <= map.len());
        (fits(q, q_len)
            && fits(d_f16, d_len)
            && fits(w_sum, ws_len)
            && fits(pair, pair_len)
            && (map.as_ptr() as usize + d_f16).is_multiple_of(std::mem::align_of::<u16>())
            && (map.as_ptr() as usize + w_sum).is_multiple_of(std::mem::align_of::<i16>())
            && (map.as_ptr() as usize + pair).is_multiple_of(std::mem::align_of::<u32>()))
        .then(|| Self {
            n_blocks: n.div_ceil(16),
            k_pad: k,
            groups: k / Q8_0_BLOCK_ELEMS,
            n,
            data: Q8_0StripData::Mapped {
                map: Arc::clone(map),
                q,
                d_f16,
                w_sum,
                pair,
            },
        })
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn pair_mask(&self, jb: usize) -> [u32; 4] {
        let words = self.groups.div_ceil(32);
        let mut mask = [0; 4];
        if words > mask.len() {
            return mask;
        }
        let base = jb * words;
        mask[..words].copy_from_slice(&self.pair_words()[base..base + words]);
        let rem = self.groups % 32;
        if rem != 0 {
            mask[words - 1] &= (1u32 << rem) - 1;
        }
        mask
    }

    pub(crate) fn from_q8_0(mat: &Q8_0Matrix) -> Self {
        Self::from_raw_bytes(mat.k, mat.n, mat.bytes())
    }

    pub(crate) fn from_raw_bytes(k: usize, n: usize, raw: &[u8]) -> Self {
        let groups = k / Q8_0_BLOCK_ELEMS;
        let n_blocks = n.div_ceil(16);
        let rb = groups * Q8_0_BLOCK_BYTES;
        let words = groups.div_ceil(32);
        assert!(raw.len() >= n.checked_mul(rb).expect("q8_0 raw len overflow"));
        let mut q = vec![0i8; n_blocks * k * 16];
        let mut d_f16 = vec![0u16; n_blocks * groups * 16];
        let mut w_sum = vec![0i16; n_blocks * groups * 16];
        let mut pair = vec![0u32; n_blocks * words];

        let pack_strip = |jb: usize,
                          q_strip: &mut [i8],
                          d_strip: &mut [u16],
                          ws_strip: &mut [i16],
                          pair_strip: &mut [u32]| {
            let j_base = jb * 16;
            let cols = (n - j_base).min(16);
            for c in 0..cols {
                let col_bytes = &raw[(j_base + c) * rb..(j_base + c + 1) * rb];
                for (g, blk) in col_bytes
                    .as_chunks::<Q8_0_BLOCK_BYTES>()
                    .0
                    .iter()
                    .enumerate()
                {
                    d_strip[g * 16 + c] = u16::from_le_bytes([blk[0], blk[1]]);
                    let ws: i16 = blk[2..34].iter().map(|&b| i16::from(b as i8)).sum();
                    ws_strip[g * 16 + c] = ws;
                    for t4 in 0..8 {
                        let dst = g * 512 + t4 * 64 + c * 4;
                        let src = &blk[2 + t4 * 4..2 + t4 * 4 + 4];
                        for b in 0..4 {
                            q_strip[dst + b] = src[b] as i8;
                        }
                    }
                }
            }
            for (word, chunk) in q_strip
                .as_chunks::<{ GROUP * 16 }>()
                .0
                .chunks(32)
                .enumerate()
            {
                let mut bits = 0u32;
                for (g, group) in chunk.iter().enumerate() {
                    if pairable_group_dispatch(group) {
                        bits |= 1 << g;
                    }
                }
                pair_strip[word] = bits;
            }
        };

        if n_blocks >= 8 && k * n >= 65_536 {
            use rayon::prelude::*;
            pool().install(|| {
                q.par_chunks_exact_mut(k * 16)
                    .zip(d_f16.par_chunks_exact_mut(groups * 16))
                    .zip(w_sum.par_chunks_exact_mut(groups * 16))
                    .zip(pair.par_chunks_exact_mut(words))
                    .enumerate()
                    .for_each(|(jb, (((qs, ds), ws), ps))| pack_strip(jb, qs, ds, ws, ps));
            });
        } else {
            for jb in 0..n_blocks {
                pack_strip(
                    jb,
                    &mut q[jb * k * 16..(jb + 1) * k * 16],
                    &mut d_f16[jb * groups * 16..(jb + 1) * groups * 16],
                    &mut w_sum[jb * groups * 16..(jb + 1) * groups * 16],
                    &mut pair[jb * words..(jb + 1) * words],
                );
            }
        }

        Self {
            n_blocks,
            k_pad: k,
            groups,
            n,
            data: Q8_0StripData::Owned {
                q,
                d_f16,
                w_sum,
                pair,
            },
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn n(&self) -> usize {
        self.n
    }
}

/// Native GGML `Q8_0` weight matrix `[k, n]`, stored in GGUF row-major `[n, k]`
/// order (each output column `j in 0..n` is `k / 32` contiguous 34-byte
/// blocks). Can also be used directly as a token embedding table `[V, E]`
/// where `k = E`, `n = V`.
#[derive(Clone)]
pub struct Q8_0Matrix {
    k: usize,
    n: usize,
    row_bytes: usize,
    data: RawBytes,
    strips: Arc<std::sync::OnceLock<Q8_0Strips>>,
}

impl Q8_0Matrix {
    #[inline]
    pub(crate) fn n_blocks(&self) -> usize {
        self.n.div_ceil(16)
    }

    #[inline]
    pub(crate) fn strips(&self) -> &Q8_0Strips {
        self.strips.get_or_init(|| Q8_0Strips::from_q8_0(self))
    }

    pub(crate) fn set_strips(&self, s: Q8_0Strips) {
        let _ = self.strips.set(s);
    }

    pub(crate) fn mapped_range(&self) -> Option<(usize, usize)> {
        match &self.data {
            RawBytes::Mapped { offset, len, .. } => Some((*offset, *len)),
            RawBytes::Owned(_) => None,
        }
    }

    pub fn k(&self) -> usize {
        self.k
    }

    pub fn n(&self) -> usize {
        self.n
    }

    pub fn bytes(&self) -> &[u8] {
        self.data.as_slice()
    }

    pub fn expected_bytes(k: usize, n: usize) -> Option<usize> {
        if k == 0 || !k.is_multiple_of(Q8_0_BLOCK_ELEMS) {
            return None;
        }
        (k / Q8_0_BLOCK_ELEMS)
            .checked_mul(Q8_0_BLOCK_BYTES)?
            .checked_mul(n)
    }

    pub(crate) fn from_raw(k: usize, n: usize, data: RawBytes) -> Option<Self> {
        let need = Self::expected_bytes(k, n)?;
        if data.as_slice().len() != need {
            return None;
        }
        let row_bytes = (k / Q8_0_BLOCK_ELEMS) * Q8_0_BLOCK_BYTES;
        Some(Self {
            k,
            n,
            row_bytes,
            data,
            strips: Arc::new(std::sync::OnceLock::new()),
        })
    }

    pub fn from_owned(k: usize, n: usize, bytes: Arc<[u8]>) -> Option<Self> {
        Self::from_raw(k, n, RawBytes::Owned(bytes))
    }

    pub fn from_mapped(
        k: usize,
        n: usize,
        map: &Arc<memmap2::Mmap>,
        offset: usize,
        len: usize,
    ) -> Option<Self> {
        let need = Self::expected_bytes(k, n)?;
        if len != need || offset.checked_add(len).is_none_or(|end| end > map.len()) {
            return None;
        }
        Self::from_raw(
            k,
            n,
            RawBytes::Mapped {
                map: Arc::clone(map),
                offset,
                len,
            },
        )
    }

    /// Quantizes a `[k, n]` row-major `f32` matrix into GGUF `Q8_0` format
    /// (`n` contiguous columns of `k / 32` blocks). Returns `None` if `k` is
    /// not a positive multiple of 32.
    pub fn from_f32_row_major(w: &[f32], k: usize, n: usize) -> Option<Self> {
        let total = Self::expected_bytes(k, n)?;
        if w.len() < k.checked_mul(n)? {
            return None;
        }
        let groups = k / Q8_0_BLOCK_ELEMS;
        let row_bytes = groups * Q8_0_BLOCK_BYTES;
        let mut raw = vec![0u8; total];
        for j in 0..n {
            for g in 0..groups {
                let mut amax = 0.0f32;
                let mut vals = [0.0f32; 32];
                for t in 0..32 {
                    let v = w[(g * 32 + t) * n + j];
                    vals[t] = v;
                    amax = amax.max(v.abs());
                }
                let off = j * row_bytes + g * Q8_0_BLOCK_BYTES;
                if amax > 0.0 && amax.is_finite() {
                    let d = amax / 127.0;
                    let d_f16 = f32_to_f16(d);
                    let d_dec = f16_to_f32(d_f16);
                    let inv = if d_dec > 0.0 { 1.0 / d_dec } else { 0.0 };
                    raw[off..off + 2].copy_from_slice(&d_f16.to_le_bytes());
                    for t in 0..32 {
                        raw[off + 2 + t] = (vals[t] * inv).round().clamp(-127.0, 127.0) as i8 as u8;
                    }
                }
            }
        }
        Self::from_owned(k, n, Arc::from(raw))
    }

    /// Quantizes a `[n, k]` row-major `f32` embedding table (`n` rows of length
    /// `k`) directly into GGUF `Q8_0` format.
    pub fn from_f32_rows(w: &[f32], k: usize, n: usize) -> Option<Self> {
        let total = Self::expected_bytes(k, n)?;
        if w.len() < k.checked_mul(n)? {
            return None;
        }
        let groups = k / Q8_0_BLOCK_ELEMS;
        let row_bytes = groups * Q8_0_BLOCK_BYTES;
        let mut raw = vec![0u8; total];
        for j in 0..n {
            let src = &w[j * k..(j + 1) * k];
            for g in 0..groups {
                let slice = &src[g * 32..(g + 1) * 32];
                let mut amax = 0.0f32;
                for &v in slice {
                    amax = amax.max(v.abs());
                }
                let off = j * row_bytes + g * Q8_0_BLOCK_BYTES;
                if amax > 0.0 && amax.is_finite() {
                    let d = amax / 127.0;
                    let d_f16 = f32_to_f16(d);
                    let d_dec = f16_to_f32(d_f16);
                    let inv = if d_dec > 0.0 { 1.0 / d_dec } else { 0.0 };
                    raw[off..off + 2].copy_from_slice(&d_f16.to_le_bytes());
                    for t in 0..32 {
                        raw[off + 2 + t] =
                            (slice[t] * inv).round().clamp(-127.0, 127.0) as i8 as u8;
                    }
                }
            }
        }
        Self::from_owned(k, n, Arc::from(raw))
    }

    /// Dequantizes row `row` (of length `k`) into `dst`.
    pub fn dequantize_row(&self, row: usize, dst: &mut [f32]) {
        assert!(row < self.n && dst.len() >= self.k);
        let raw = &self.bytes()[row * self.row_bytes..(row + 1) * self.row_bytes];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if has_avx2_fma_f16c() {
            // SAFETY: AVX2+FMA+F16C detected and lengths were checked above.
            unsafe { x86_simd::dequantize_q8_0_row_avx2(raw, None, dst) };
            return;
        }
        for (b, block) in raw.as_chunks::<Q8_0_BLOCK_BYTES>().0.iter().enumerate() {
            let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
            let out = &mut dst[b * 32..(b + 1) * 32];
            for (o, &q) in out.iter_mut().zip(&block[2..34]) {
                *o = d * f32::from(q as i8);
            }
        }
    }

    /// Dequantizes row `row` and adds `add[..k]` into `dst[..k]` (used for
    /// fused `wte[tok] + wpe[pos]` lookup).
    pub fn dequantize_row_add(&self, row: usize, add: &[f32], dst: &mut [f32]) {
        assert!(row < self.n && add.len() >= self.k && dst.len() >= self.k);
        let raw = &self.bytes()[row * self.row_bytes..(row + 1) * self.row_bytes];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if has_avx2_fma_f16c() {
            // SAFETY: AVX2+FMA+F16C detected and lengths were checked above.
            unsafe { x86_simd::dequantize_q8_0_row_avx2(raw, Some(add), dst) };
            return;
        }
        for (b, block) in raw.as_chunks::<Q8_0_BLOCK_BYTES>().0.iter().enumerate() {
            let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
            let out = &mut dst[b * 32..(b + 1) * 32];
            let pe = &add[b * 32..(b + 1) * 32];
            for ((o, &p), &q) in out.iter_mut().zip(pe).zip(&block[2..34]) {
                *o = d * f32::from(q as i8) + p;
            }
        }
    }
}

/// IEEE 754 binary32 -> binary16 round-to-nearest-even encoder.
pub(crate) fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if mant != 0 { 0x0200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = (mant | 0x0080_0000) >> (1 - e);
        let round = (m >> 12) & 1;
        return sign | ((m >> 13) + round) as u16;
    }
    let half_mant = mant >> 13;
    let rem = mant & 0x1fff;
    let mut res = sign | ((e as u16) << 10) | (half_mant as u16);
    if rem > 0x1000 || (rem == 0x1000 && (half_mant & 1) != 0) {
        res = res.wrapping_add(1);
    }
    res
}

/// A quantized weight matrix used during inference: either the pre-packed
/// INT8 `Q8Matrix`, native GGML `IQ4_XS`, or native GGML `Q8_0`.
pub enum WeightMatrix {
    Q8(Q8Matrix),
    Iq4Xs(Iq4XsMatrix),
    Q8_0(Q8_0Matrix),
}

impl WeightMatrix {
    pub fn k(&self) -> usize {
        match self {
            WeightMatrix::Q8(m) => m.k(),
            WeightMatrix::Iq4Xs(m) => m.k(),
            WeightMatrix::Q8_0(m) => m.k(),
        }
    }

    pub fn n(&self) -> usize {
        match self {
            WeightMatrix::Q8(m) => m.n(),
            WeightMatrix::Iq4Xs(m) => m.n(),
            WeightMatrix::Q8_0(m) => m.n(),
        }
    }
}

/// `y[m,n] (+)= act[m,k] @ w[k,n] (+ bias[n])` for any [`WeightMatrix`].
pub fn matmul_weight_prequantized(
    act: &QuantizedRows,
    w: &WeightMatrix,
    bias: Option<&[f32]>,
    y: &mut [f32],
    m: usize,
    accumulate: bool,
) {
    let p = Product {
        act: act.view(),
        w,
        bias,
        rows: m,
        accumulate,
    };
    match w {
        WeightMatrix::Q8(q8) => super::matmul_q8_prequantized_blocks(p.with(q8), y, 0..q8.n_blocks),
        WeightMatrix::Iq4Xs(iq4) => matmul_iq4xs_cols(p.with(iq4), y, 0..iq4.n),
        WeightMatrix::Q8_0(q80) => matmul_q8_0_cols(p.with(q80), y, 0..q80.n),
    }
}

/// Like [`matmul_weight_prequantized`], participating inside an active
/// [`super::run_team`] worker team without spawning a new fork-join barrier.
pub(crate) unsafe fn matmul_weight_team_blocks(
    p: Product<WeightMatrix>,
    y: *mut f32,
    blocks: Range<usize>,
    threads: usize,
    next_counter: &std::sync::atomic::AtomicUsize,
) {
    unsafe {
        matmul_weight_team_blocks_with_scales_t(p, y, blocks, threads, next_counter, None);
    }
}

/// Like [`matmul_weight_team_blocks`], reusing a team-transposed `scales_t`
/// matrix for `IQ4_XS` projections when supplied.
pub(crate) unsafe fn matmul_weight_team_blocks_with_scales_t(
    p: Product<WeightMatrix>,
    y: *mut f32,
    blocks: Range<usize>,
    threads: usize,
    next_counter: &std::sync::atomic::AtomicUsize,
    pretransposed: Option<(&[f32], usize)>,
) {
    let Product {
        act, w, rows: m, ..
    } = p;
    let Range {
        start: b_start,
        end: b_end,
    } = blocks;
    match w {
        WeightMatrix::Q8(q8) => unsafe {
            super::matmul_q8_team_blocks(p.with(q8), y, blocks, threads, next_counter);
        },
        WeightMatrix::Iq4Xs(iq4) => {
            let c_start = (b_start * 16).min(iq4.n);
            let c_end = (b_end * 16).min(iq4.n);
            if c_start >= c_end || m == 0 {
                return;
            }
            let active_cols = c_end - c_start;
            let step = if threads <= 1 {
                active_cols
            } else {
                ((active_cols / (threads * 3)).clamp(16, 128) + 7) & !7
            };
            let run = |scales_t: &[f32], m_pad: usize| loop {
                let off = next_counter.fetch_add(step, std::sync::atomic::Ordering::Relaxed);
                let c0 = c_start + off;
                if c0 >= c_end {
                    break;
                }
                let c1 = (c0 + step).min(c_end);
                unsafe {
                    matmul_iq4xs_dispatch(&p.with(iq4), scales_t, m_pad, y, c0..c1);
                }
            };
            if let Some((scales_t, m_pad)) = pretransposed
                && m >= 3
                && m_pad >= m
                && scales_t.len() >= act.groups * m_pad
            {
                run(scales_t, m_pad);
            } else {
                with_scales_t(&act, m, run);
            }
        }
        WeightMatrix::Q8_0(q80) => {
            #[cfg(target_arch = "x86_64")]
            if act.shifted && act.qmax <= 63 && has_avx2_fma_f16c() {
                let b_end = b_end.min(q80.n_blocks());
                if b_start >= b_end || m == 0 {
                    return;
                }
                let strips = q80.strips();
                let prod = p.with(q80);
                let active_blocks = b_end - b_start;
                if threads <= 1 {
                    unsafe { super::matmul_q8_0_strips_avx2(&prod, strips, y, b_start..b_end) };
                    return;
                }
                let step = if m == 1 || active_blocks > threads * 12 {
                    2
                } else {
                    1
                };
                loop {
                    let off = next_counter.fetch_add(step, std::sync::atomic::Ordering::Relaxed);
                    let b0 = b_start + off;
                    if b0 >= b_end {
                        break;
                    }
                    let b1 = (b0 + step).min(b_end);
                    unsafe { super::matmul_q8_0_strips_avx2(&prod, strips, y, b0..b1) };
                }
                return;
            }
            let c_start = (b_start * 16).min(q80.n);
            let c_end = (b_end * 16).min(q80.n);
            if c_start >= c_end || m == 0 {
                return;
            }
            let active_cols = c_end - c_start;
            let max_step = if q80.k >= 2048 { 32 } else { 64 };
            let step = if threads <= 1 {
                active_cols
            } else {
                ((active_cols / (threads * 4)).clamp(16, max_step) + 7) & !7
            };
            loop {
                let off = next_counter.fetch_add(step, std::sync::atomic::Ordering::Relaxed);
                let c0 = c_start + off;
                if c0 >= c_end {
                    break;
                }
                let c1 = (c0 + step).min(c_end);
                unsafe {
                    matmul_q8_0_dispatch(&p.with(q80), y, c0..c1);
                }
            }
        }
    }
}

/// Transposes `act.scales` `[m, groups]` into `[groups, m_pad]` (padded to a
/// multiple of 8 rows) so 8-row / 4-row SIMD tiles load all row scales for a
/// group in one contiguous vector load. Uses a stack buffer when small to avoid
/// per-matmul heap allocations.
const SCALES_T_STACK: usize = 4096;

fn fill_scales_t(act: &QuantizedRowsView<'_>, m: usize, out: &mut [f32], m_pad: usize) {
    let groups = act.groups;
    for i in 0..m {
        let (_, xs) = act.row(i);
        for g in 0..groups {
            out[g * m_pad + i] = xs[g];
        }
    }
}

#[inline]
pub(crate) fn scales_t_padded_rows(m: usize) -> usize {
    if m < 3 {
        0
    } else if m <= 4 {
        4
    } else {
        m.div_ceil(8) * 8
    }
}

/// Cooperatively transposes `act.scales[r0..r1, 0..groups]` into row-padded
/// group-major `out[0..groups, 0..m_pad]`. Caller must synchronize workers
/// before reading `out`; pass `zero_tail = true` on exactly one worker.
pub(crate) unsafe fn fill_scales_t_rows(
    act: &QuantizedRowsView<'_>,
    m: usize,
    r0: usize,
    r1: usize,
    out: *mut f32,
    m_pad: usize,
    zero_tail: bool,
) {
    let groups = act.groups;
    for i in r0..r1.min(m) {
        let (_, xs) = act.row(i);
        for (g, &x) in xs.iter().enumerate() {
            unsafe { *out.add(g * m_pad + i) = x };
        }
    }
    if zero_tail && m < m_pad {
        for g in 0..groups {
            for i in m..m_pad {
                unsafe { *out.add(g * m_pad + i) = 0.0 };
            }
        }
    }
}

/// Transposes owned output group columns `group_range` across all rows
/// `0..m` from row-major `scales[m, groups]` into `out[groups, m_pad]`.
pub(crate) unsafe fn fill_scales_t_groups(
    scales: *const f32,
    m: usize,
    groups: usize,
    group_range: Range<usize>,
    out: *mut f32,
    m_pad: usize,
) {
    if m < 3 || m_pad < m {
        return;
    }
    for g in group_range {
        let base = g * m_pad;
        for i in 0..m {
            unsafe { *out.add(base + i) = *scales.add(i * groups + g) };
        }
        for i in m..m_pad {
            unsafe { *out.add(base + i) = 0.0 };
        }
    }
}

pub(super) fn with_scales_t<R>(
    act: &QuantizedRowsView<'_>,
    m: usize,
    f: impl FnOnce(&[f32], usize) -> R,
) -> R {
    if m < 3 {
        return f(&[], 0);
    }
    let m_pad = if m <= 4 { 4 } else { m.div_ceil(8) * 8 };
    let groups = act.groups;
    let len = groups * m_pad;
    if len <= SCALES_T_STACK {
        let mut stack = [std::mem::MaybeUninit::<f32>::uninit(); SCALES_T_STACK];
        for g in 0..groups {
            let base = g * m_pad;
            for i in 0..m {
                stack[base + i].write(act.scales[i * groups + g]);
            }
            for i in m..m_pad {
                stack[base + i].write(0.0);
            }
        }
        // SAFETY: every element in `0..len` was initialized above.
        let slice = unsafe { std::slice::from_raw_parts(stack.as_ptr().cast::<f32>(), len) };
        f(slice, m_pad)
    } else {
        let mut heap = vec![0.0f32; len];
        fill_scales_t(act, m, &mut heap, m_pad);
        f(&heap, m_pad)
    }
}

pub(super) unsafe fn matmul_iq4xs_cols_single(
    p: &Product<Iq4XsMatrix>,
    scales_t: &[f32],
    m_pad: usize,
    y: *mut f32,
    cols: Range<usize>,
) {
    unsafe { matmul_iq4xs_dispatch(p, scales_t, m_pad, y, cols) };
}

pub(super) unsafe fn matmul_q8_0_cols_single(
    p: &Product<Q8_0Matrix>,
    y: *mut f32,
    cols: Range<usize>,
) {
    unsafe { matmul_q8_0_dispatch(p, y, cols) };
}

/// Runs `run_chunk` over the columns `cols` of `p`'s output (`k` x `n`
/// weights), split across threads when the product is large enough.
fn dispatch_cols<W>(
    p: &Product<W>,
    (k, n): (usize, usize),
    cols: Range<usize>,
    y: &mut [f32],
    run_chunk: &(impl Fn(usize, usize, SendPtr) + Sync),
) {
    let (m, bias) = (p.rows, p.bias);
    let Range {
        start: c_start,
        end: c_end,
    } = cols;
    let c_end = c_end.min(n);
    if c_start >= c_end || m == 0 {
        return;
    }
    assert!(m.checked_mul(n).is_some_and(|len| y.len() >= len));
    if let Some(b) = bias {
        assert!(b.len() >= n);
    }
    let active_cols = c_end - c_start;
    let load = sweet_engine::system_load::state();
    let work = m.saturating_mul(k).saturating_mul(active_cols);
    let mut threads = if work < 1 << 18 {
        1
    } else {
        let max_t = if m == 1 {
            pool().current_num_threads().min(4)
        } else if m <= 8 {
            pool().current_num_threads().min(6)
        } else {
            pool().current_num_threads()
        };
        max_t
            .min((active_cols / 32).max(1))
            .min(work.div_ceil(1 << 17))
    };
    if load.high_memory {
        threads = 1;
    } else if load.high_cpu {
        threads = threads.min(2);
    }
    let yp = SendPtr(y.as_mut_ptr());
    if threads == 1 {
        run_chunk(c_start, c_end, yp);
    } else {
        // Align chunk step to 8 columns so 8-column SIMD tiles stay aligned.
        let step = ((active_cols / (threads * 4)).clamp(16, 128) + 7) & !7;
        let next = std::sync::atomic::AtomicUsize::new(c_start);
        let worker = || {
            loop {
                let c0 = next.fetch_add(step, std::sync::atomic::Ordering::Relaxed);
                if c0 >= c_end {
                    break;
                }
                run_chunk(c0, (c0 + step).min(c_end), yp);
            }
        };
        if pool().current_thread_index().is_some() {
            parallel_run(threads, &worker);
        } else {
            pool().install(|| parallel_run(threads, &worker));
        }
    }
}

pub(crate) fn matmul_iq4xs_cols(p: Product<Iq4XsMatrix>, y: &mut [f32], cols: Range<usize>) {
    let Product {
        act, w, rows: m, ..
    } = p;
    assert_eq!(
        act.k_pad, w.k,
        "activation width does not match IQ4_XS weights"
    );
    assert!(
        m <= act.rows,
        "{m} rows requested from {} quantized rows",
        act.rows
    );
    with_scales_t(&act, m, |scales_t, m_pad| {
        dispatch_cols(&p, (w.k, w.n), cols, y, &|c0, c1, yp| {
            // SAFETY: each task writes a disjoint column range [c0, c1) of y.
            unsafe { matmul_iq4xs_dispatch(&p, scales_t, m_pad, yp.0, c0..c1) };
        });
    });
}

pub(crate) fn matmul_q8_0_cols(p: Product<Q8_0Matrix>, y: &mut [f32], cols: Range<usize>) {
    let Product {
        act, w, rows: m, ..
    } = p;
    assert_eq!(
        act.k_pad, w.k,
        "activation width does not match Q8_0 weights"
    );
    assert!(
        m <= act.rows,
        "{m} rows requested from {} quantized rows",
        act.rows
    );
    dispatch_cols(&p, (w.k, w.n), cols, y, &|c0, c1, yp| {
        // SAFETY: each task writes a disjoint column range [c0, c1) of y.
        unsafe { matmul_q8_0_dispatch(&p, yp.0, c0..c1) };
    });
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx512vnni_f16c() -> bool {
    has_avx512vnni() && std::arch::is_x86_feature_detected!("f16c")
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn has_avxvnni_f16c() -> bool {
    has_avxvnni() && std::arch::is_x86_feature_detected!("f16c")
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn has_avx2_fma_f16c() -> bool {
    has_avx2_fma() && std::arch::is_x86_feature_detected!("f16c")
}

unsafe fn matmul_iq4xs_dispatch(
    p: &Product<Iq4XsMatrix>,
    scales_t: &[f32],
    m_pad: usize,
    y: *mut f32,
    cols: Range<usize>,
) {
    let _ = (scales_t, m_pad);
    #[cfg(target_arch = "x86_64")]
    if has_avx512vnni_f16c() {
        unsafe { matmul_iq4xs_avx512vnni(p, scales_t, m_pad, y, cols) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avxvnni_f16c() {
        unsafe { matmul_iq4xs_avxvnni(p, scales_t, m_pad, y, cols) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avx2_fma_f16c() {
        if p.act.qmax <= 63 {
            unsafe { matmul_iq4xs_avx2::<true>(p, scales_t, m_pad, y, cols) };
        } else {
            unsafe { matmul_iq4xs_avx2::<false>(p, scales_t, m_pad, y, cols) };
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("dotprod") {
            unsafe { matmul_iq4xs_dotprod(p, y, cols) };
            return;
        }
    }
    #[allow(unreachable_code)]
    unsafe {
        matmul_iq4xs_generic(p, y, cols);
    }
}

unsafe fn matmul_q8_0_dispatch(p: &Product<Q8_0Matrix>, y: *mut f32, cols: Range<usize>) {
    #[cfg(target_arch = "x86_64")]
    if p.act.shifted
        && p.act.qmax <= 63
        && has_avx2_fma_f16c()
        && cols.start.is_multiple_of(16)
        && (cols.end >= p.w.n || cols.end.is_multiple_of(16))
    {
        let b0 = cols.start / 16;
        let b1 = cols.end.min(p.w.n).div_ceil(16);
        unsafe { super::matmul_q8_0_strips_avx2(p, p.w.strips(), y, b0..b1) };
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if has_avx512vnni_f16c() {
        unsafe { matmul_q8_0_avx512vnni(p, y, cols) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avxvnni_f16c() {
        unsafe { matmul_q8_0_avxvnni(p, y, cols) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avx2_fma_f16c() {
        if p.act.qmax <= 63 {
            unsafe { matmul_q8_0_avx2::<true>(p, y, cols) };
        } else if !p.act.shifted {
            unsafe { matmul_q8_0_avx2::<false>(p, y, cols) };
        } else {
            unsafe { matmul_q8_0_generic(p, y, cols) };
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("dotprod") {
            unsafe { matmul_q8_0_dotprod(p, y, cols) };
            return;
        }
    }
    #[allow(unreachable_code)]
    unsafe {
        matmul_q8_0_generic(p, y, cols);
    }
}

#[inline(always)]
unsafe fn write_out(y: *mut f32, idx: usize, val: f32, b: f32, accumulate: bool) {
    unsafe {
        let p = y.add(idx);
        if accumulate {
            *p += val + b;
        } else {
            *p = val + b;
        }
    }
}

/// Portable scalar IQ4_XS matmul with exact `GROUP = 32` integer dot products.
unsafe fn matmul_iq4xs_generic(p: &Product<Iq4XsMatrix>, y: *mut f32, cols: Range<usize>) {
    let (a, w, bp, m, accumulate) = p.parts();
    let Range { start: c0, end: c1 } = cols;
    const _: () = assert!(GROUP == 32);
    let raw = w.bytes();
    let row_bytes = w.row_bytes;
    let n = w.n;
    for j in c0..c1 {
        let col_raw = &raw[j * row_bytes..(j + 1) * row_bytes];
        let bval = if bp.is_null() {
            0.0
        } else {
            unsafe { *bp.add(j) }
        };
        for i in 0..m {
            let (xq, xs) = a.row(i);
            let mut sum = 0.0f32;
            for (b, block) in col_raw
                .as_chunks::<IQ4_XS_BLOCK_BYTES>()
                .0
                .iter()
                .enumerate()
            {
                let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let scales_h = u16::from_le_bytes([block[2], block[3]]);
                let scales_l = &block[4..8];
                let qs = &block[8..136];
                for ib in 0..8 {
                    let ls = i32::from((scales_l[ib / 2] >> (4 * (ib % 2))) & 0x0f)
                        | (i32::from((scales_h >> (2 * ib)) & 3) << 4);
                    let g = b * 8 + ib;
                    let dl = d * (ls - 32) as f32 * xs[g];
                    let x_sub = &xq[g * 32..g * 32 + 32];
                    let q_sub = &qs[ib * 16..ib * 16 + 16];
                    let mut acc = 0i32;
                    for t in 0..16 {
                        let q = q_sub[t];
                        acc +=
                            i32::from(x_sub[t]) * i32::from(KVALUES_IQ4NL[usize::from(q & 0x0f)]);
                        acc += i32::from(x_sub[t + 16])
                            * i32::from(KVALUES_IQ4NL[usize::from(q >> 4)]);
                    }
                    sum += (acc as f32) * dl;
                }
            }
            unsafe { write_out(y, i * n + j, sum, bval, accumulate) };
        }
    }
}

/// Portable scalar Q8_0 matmul with exact `GROUP = 32` integer dot products.
unsafe fn matmul_q8_0_generic(p: &Product<Q8_0Matrix>, y: *mut f32, cols: Range<usize>) {
    let (a, w, bp, m, accumulate) = p.parts();
    let Range { start: c0, end: c1 } = cols;
    const _: () = assert!(GROUP == 32);
    let raw = w.bytes();
    let row_bytes = w.row_bytes;
    let n = w.n;
    let bias = if a.shifted { 64 } else { 0 };
    for j in c0..c1 {
        let col_raw = &raw[j * row_bytes..(j + 1) * row_bytes];
        let bval = if bp.is_null() {
            0.0
        } else {
            unsafe { *bp.add(j) }
        };
        for i in 0..m {
            let (xq, xs) = a.row(i);
            let mut sum = 0.0f32;
            for (g, block) in col_raw.as_chunks::<Q8_0_BLOCK_BYTES>().0.iter().enumerate() {
                let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let x_sub = &xq[g * 32..g * 32 + 32];
                let w_sub = &block[2..34];
                let mut acc = 0i32;
                for t in 0..32 {
                    acc += (i32::from(x_sub[t]) - bias) * i32::from(w_sub[t] as i8);
                }
                sum += (acc as f32) * (d * xs[g]);
            }
            unsafe { write_out(y, i * n + j, sum, bval, accumulate) };
        }
    }
}

// ============================================================================
// x86 / x86_64 SIMD kernels (AVX2+FMA+F16C, AVX-VNNI, AVX-512 VNNI)
// ============================================================================

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[allow(unsafe_op_in_unsafe_fn)]
mod x86_simd {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    use super::super::hsum256_ps;
    use super::{
        GROUP, IQ4_XS_BLOCK_BYTES, IQ4_XS_BLOCK_ELEMS, Iq4XsMatrix, KVALUES_IQ4NL, Product,
        Q8_0_BLOCK_BYTES, Q8_0_BLOCK_ELEMS, Q8_0Matrix, Range, write_out,
    };

    #[target_feature(enable = "avx2,fma,f16c")]
    pub(super) unsafe fn dequantize_q8_0_row_avx2(
        raw: &[u8],
        add: Option<&[f32]>,
        dst: &mut [f32],
    ) {
        let mut out_ptr = dst.as_mut_ptr();
        let mut add_ptr = add.map_or(std::ptr::null(), <[f32]>::as_ptr);
        for block in raw.as_chunks::<Q8_0_BLOCK_BYTES>().0 {
            let d = _mm256_set1_ps(f16_scalar(block.as_ptr()));
            let qp = block.as_ptr().add(2);
            for c in 0..4 {
                let q8 = _mm_loadl_epi64(qp.add(c * 8) as *const __m128i);
                let qf = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(q8));
                let mut v = _mm256_mul_ps(d, qf);
                if !add_ptr.is_null() {
                    v = _mm256_add_ps(v, _mm256_loadu_ps(add_ptr.add(c * 8)));
                }
                _mm256_storeu_ps(out_ptr.add(c * 8), v);
            }
            out_ptr = out_ptr.add(32);
            if !add_ptr.is_null() {
                add_ptr = add_ptr.add(32);
            }
        }
    }

    #[target_feature(enable = "avx2,f16c")]
    #[inline]
    unsafe fn f16_scalar(ptr: *const u8) -> f32 {
        let h = unsafe { (ptr as *const u16).read_unaligned() };
        _mm_cvtss_f32(_mm_cvtph_ps(_mm_cvtsi32_si128(i32::from(h))))
    }

    #[target_feature(enable = "avx2,f16c")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    unsafe fn f16_x8(
        p0: *const u8,
        p1: *const u8,
        p2: *const u8,
        p3: *const u8,
        p4: *const u8,
        p5: *const u8,
        p6: *const u8,
        p7: *const u8,
    ) -> __m256 {
        #[cfg(target_arch = "x86_64")]
        {
            let lo = u64::from((p0 as *const u16).read_unaligned())
                | (u64::from((p1 as *const u16).read_unaligned()) << 16)
                | (u64::from((p2 as *const u16).read_unaligned()) << 32)
                | (u64::from((p3 as *const u16).read_unaligned()) << 48);
            let hi = u64::from((p4 as *const u16).read_unaligned())
                | (u64::from((p5 as *const u16).read_unaligned()) << 16)
                | (u64::from((p6 as *const u16).read_unaligned()) << 32)
                | (u64::from((p7 as *const u16).read_unaligned()) << 48);
            _mm256_cvtph_ps(_mm_set_epi64x(hi as i64, lo as i64))
        }
        #[cfg(target_arch = "x86")]
        {
            let w0 = u32::from((p0 as *const u16).read_unaligned())
                | (u32::from((p1 as *const u16).read_unaligned()) << 16);
            let w1 = u32::from((p2 as *const u16).read_unaligned())
                | (u32::from((p3 as *const u16).read_unaligned()) << 16);
            let w2 = u32::from((p4 as *const u16).read_unaligned())
                | (u32::from((p5 as *const u16).read_unaligned()) << 16);
            let w3 = u32::from((p6 as *const u16).read_unaligned())
                | (u32::from((p7 as *const u16).read_unaligned()) << 16);
            _mm256_cvtph_ps(_mm_set_epi32(w3 as i32, w2 as i32, w1 as i32, w0 as i32))
        }
    }

    #[target_feature(enable = "avx2,f16c")]
    #[inline]
    unsafe fn f16_x8_pair(lo_4: u64, hi_4: u64) -> __m256 {
        #[cfg(target_arch = "x86_64")]
        {
            _mm256_cvtph_ps(_mm_set_epi64x(hi_4 as i64, lo_4 as i64))
        }
        #[cfg(target_arch = "x86")]
        {
            _mm256_cvtph_ps(_mm_set_epi32(
                (hi_4 >> 32) as i32,
                hi_4 as i32,
                (lo_4 >> 32) as i32,
                lo_4 as i32,
            ))
        }
    }

    #[inline(always)]
    unsafe fn pack_f16_x4(p0: *const u8, p1: *const u8, p2: *const u8, p3: *const u8) -> u64 {
        u64::from((p0 as *const u16).read_unaligned())
            | (u64::from((p1 as *const u16).read_unaligned()) << 16)
            | (u64::from((p2 as *const u16).read_unaligned()) << 32)
            | (u64::from((p3 as *const u16).read_unaligned()) << 48)
    }

    #[target_feature(enable = "avx2,f16c")]
    #[inline]
    unsafe fn f16_x4(p0: *const u8, p1: *const u8, p2: *const u8, p3: *const u8) -> __m128 {
        #[cfg(target_arch = "x86_64")]
        {
            _mm_cvtph_ps(_mm_cvtsi64_si128(pack_f16_x4(p0, p1, p2, p3) as i64))
        }
        #[cfg(target_arch = "x86")]
        {
            let w0 = u32::from((p0 as *const u16).read_unaligned())
                | (u32::from((p1 as *const u16).read_unaligned()) << 16);
            let w1 = u32::from((p2 as *const u16).read_unaligned())
                | (u32::from((p3 as *const u16).read_unaligned()) << 16);
            _mm_cvtph_ps(_mm_set_epi32(0, 0, w1 as i32, w0 as i32))
        }
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn hsum_i32_256(v: __m256i) -> i32 {
        let sum128 = _mm_add_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256(v, 1));
        let hi64 = _mm_unpackhi_epi64(sum128, sum128);
        let sum64 = _mm_add_epi32(sum128, hi64);
        let hi32 = _mm_shuffle_epi32::<0x55>(sum64);
        _mm_cvtsi128_si32(_mm_add_epi32(sum64, hi32))
    }

    /// Reduces four `16 × i16` vectors into `[r0_lo, r1_lo, r2_lo, r3_lo |
    /// r0_hi, r1_hi, r2_hi, r3_hi]` (`8 × i32` whose 128-bit halves sum to the
    /// four scalar dot products).
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce4_p16_half<const QMAX63: bool>(
        p0: __m256i,
        p1: __m256i,
        p2: __m256i,
        p3: __m256i,
        ones16: __m256i,
    ) -> __m256i {
        if QMAX63 {
            let s01 =
                _mm256_add_epi16(_mm256_unpacklo_epi32(p0, p1), _mm256_unpackhi_epi32(p0, p1));
            let s23 =
                _mm256_add_epi16(_mm256_unpacklo_epi32(p2, p3), _mm256_unpackhi_epi32(p2, p3));
            let q01 = _mm256_madd_epi16(s01, ones16);
            let q23 = _mm256_madd_epi16(s23, ones16);
            _mm256_add_epi32(
                _mm256_unpacklo_epi64(q01, q23),
                _mm256_unpackhi_epi64(q01, q23),
            )
        } else {
            let q0 = _mm256_madd_epi16(p0, ones16);
            let q1 = _mm256_madd_epi16(p1, ones16);
            let q2 = _mm256_madd_epi16(p2, ones16);
            let q3 = _mm256_madd_epi16(p3, ones16);
            reduce4_i32_half(q0, q1, q2, q3)
        }
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce4_p16<const QMAX63: bool>(
        p0: __m256i,
        p1: __m256i,
        p2: __m256i,
        p3: __m256i,
        ones16: __m256i,
    ) -> __m128i {
        let sum256 = reduce4_p16_half::<QMAX63>(p0, p1, p2, p3, ones16);
        _mm_add_epi32(
            _mm256_castsi256_si128(sum256),
            _mm256_extracti128_si256(sum256, 1),
        )
    }

    /// Combines two `reduce4_*_half` results into one `8 × i32` vector
    /// `[dot0..dot7]` with `vperm2i128` + `vpaddd`.
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn combine8_halves(a: __m256i, b: __m256i) -> __m256i {
        let lo = _mm256_permute2x128_si256::<0x20>(a, b);
        let hi = _mm256_permute2x128_si256::<0x31>(a, b);
        _mm256_add_epi32(lo, hi)
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce4_i32_half(q0: __m256i, q1: __m256i, q2: __m256i, q3: __m256i) -> __m256i {
        let s01 = _mm256_add_epi32(_mm256_unpacklo_epi32(q0, q1), _mm256_unpackhi_epi32(q0, q1));
        let s23 = _mm256_add_epi32(_mm256_unpacklo_epi32(q2, q3), _mm256_unpackhi_epi32(q2, q3));
        _mm256_add_epi32(
            _mm256_unpacklo_epi64(s01, s23),
            _mm256_unpackhi_epi64(s01, s23),
        )
    }

    /// Reduces four `8 × i32` vectors (`q0..q3`) to `[sum(q0), sum(q1),
    /// sum(q2), sum(q3)]` using single-uop unpack + add instructions (no
    /// microcoded `vphaddd`).
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce4_i32(q0: __m256i, q1: __m256i, q2: __m256i, q3: __m256i) -> __m128i {
        let sum256 = reduce4_i32_half(q0, q1, q2, q3);
        _mm_add_epi32(
            _mm256_castsi256_si128(sum256),
            _mm256_extracti128_si256(sum256, 1),
        )
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn unpack_iq4xs_subblock(qs_ptr: *const u8, lut: __m128i, mask_0f: __m128i) -> __m256i {
        let q_raw = unsafe { _mm_loadu_si128(qs_ptr as *const __m128i) };
        let w_lo = _mm_shuffle_epi8(lut, _mm_and_si128(q_raw, mask_0f));
        let w_hi = _mm_shuffle_epi8(lut, _mm_and_si128(_mm_srli_epi16(q_raw, 4), mask_0f));
        _mm256_set_m128i(w_hi, w_lo)
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn unpack_iq4xs_subblock_256(
        qs_ptr: *const u8,
        lut256: __m256i,
        mask_0f_256: __m256i,
    ) -> __m256i {
        let q_raw = unsafe { _mm_loadu_si128(qs_ptr as *const __m128i) };
        let q_hi = _mm_srli_epi16(q_raw, 4);
        let q_both = _mm256_and_si256(_mm256_set_m128i(q_hi, q_raw), mask_0f_256);
        _mm256_shuffle_epi8(lut256, q_both)
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn store_rows_8(
        acc: __m256,
        y: *mut f32,
        i: usize,
        count: usize,
        j: usize,
        n: usize,
        bval: f32,
        accumulate: bool,
    ) {
        let mut tmp = [0.0f32; 8];
        unsafe {
            _mm256_storeu_ps(tmp.as_mut_ptr(), acc);
            for (r, &val) in tmp[..count].iter().enumerate() {
                write_out(y, (i + r) * n + j, val, bval, accumulate);
            }
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn store_rows_4(
        acc: __m128,
        y: *mut f32,
        i: usize,
        count: usize,
        j: usize,
        n: usize,
        bval: f32,
        accumulate: bool,
    ) {
        let mut tmp = [0.0f32; 4];
        unsafe {
            _mm_storeu_ps(tmp.as_mut_ptr(), acc);
            for (r, &val) in tmp[..count].iter().enumerate() {
                write_out(y, (i + r) * n + j, val, bval, accumulate);
            }
        }
    }

    #[inline(always)]
    unsafe fn store_8_rows(
        acc: __m256,
        y: *mut f32,
        i: usize,
        j: usize,
        n: usize,
        bval: f32,
        accumulate: bool,
    ) {
        unsafe { store_rows_8(acc, y, i, 8, j, n, bval, accumulate) };
    }

    #[inline(always)]
    unsafe fn store_4_rows(
        acc: __m128,
        y: *mut f32,
        i: usize,
        j: usize,
        n: usize,
        bval: f32,
        accumulate: bool,
    ) {
        unsafe { store_rows_4(acc, y, i, 4, j, n, bval, accumulate) };
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn store_8_cols(
        mut acc: __m256,
        bp: *const f32,
        y: *mut f32,
        i: usize,
        j: usize,
        n: usize,
        accumulate: bool,
    ) {
        unsafe {
            if !bp.is_null() {
                acc = _mm256_add_ps(acc, _mm256_loadu_ps(bp.add(j)));
            }
            let yp = y.add(i * n + j);
            if accumulate {
                acc = _mm256_add_ps(_mm256_loadu_ps(yp), acc);
            }
            _mm256_storeu_ps(yp, acc);
        }
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn store_4_cols(
        mut acc: __m128,
        bp: *const f32,
        y: *mut f32,
        i: usize,
        j: usize,
        n: usize,
        accumulate: bool,
    ) {
        unsafe {
            if !bp.is_null() {
                acc = _mm_add_ps(acc, _mm_loadu_ps(bp.add(j)));
            }
            let yp = y.add(i * n + j);
            if accumulate {
                acc = _mm_add_ps(_mm_loadu_ps(yp), acc);
            }
            _mm_storeu_ps(yp, acc);
        }
    }

    /// Exact `N`-row (`5 <= N <= 8`) dot-product update with compile-time
    /// constant row strides, zero dummy row loads, and zero stack offset tables.
    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    unsafe fn dot_exact_8<const QMAX63: bool, const N: usize>(
        xq_base: *const i8,
        stride: usize,
        base_row: usize,
        off: usize,
        w_abs: __m256i,
        wv: __m256i,
        ones16: __m256i,
        st_ptr: *const f32,
        d: __m256,
        acc: __m256,
    ) -> __m256 {
        macro_rules! rp {
            ($r:expr) => {
                if $r < N {
                    _mm256_maddubs_epi16(
                        w_abs,
                        _mm256_sign_epi8(
                            _mm256_loadu_si256(
                                xq_base.add((base_row + $r) * stride + off) as *const __m256i
                            ),
                            wv,
                        ),
                    )
                } else {
                    _mm256_setzero_si256()
                }
            };
        }
        let h03 = reduce4_p16_half::<QMAX63>(rp!(0), rp!(1), rp!(2), rp!(3), ones16);
        let h47 = reduce4_p16_half::<QMAX63>(rp!(4), rp!(5), rp!(6), rp!(7), ones16);
        let dots = _mm256_cvtepi32_ps(combine8_halves(h03, h47));
        let xs = _mm256_loadu_ps(st_ptr);
        _mm256_fmadd_ps(dots, _mm256_mul_ps(xs, d), acc)
    }

    /// Exact `N`-row (`1 <= N <= 4`) dot-product update with compile-time
    /// constant row strides and zero dummy row loads.
    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    unsafe fn dot_exact_4<const QMAX63: bool, const N: usize>(
        xq_base: *const i8,
        stride: usize,
        base_row: usize,
        off: usize,
        w_abs: __m256i,
        wv: __m256i,
        ones16: __m256i,
        st_ptr: *const f32,
        d128: __m128,
        acc: __m128,
    ) -> __m128 {
        macro_rules! rp {
            ($r:expr) => {
                if $r < N {
                    _mm256_maddubs_epi16(
                        w_abs,
                        _mm256_sign_epi8(
                            _mm256_loadu_si256(
                                xq_base.add((base_row + $r) * stride + off) as *const __m256i
                            ),
                            wv,
                        ),
                    )
                } else {
                    _mm256_setzero_si256()
                }
            };
        }
        let s03 = reduce4_p16::<QMAX63>(rp!(0), rp!(1), rp!(2), rp!(3), ones16);
        let xs = _mm_loadu_ps(st_ptr);
        _mm_fmadd_ps(_mm_cvtepi32_ps(s03), _mm_mul_ps(xs, d128), acc)
    }

    /// Single-pass `IQ4_XS` tile over `c0..c1` for `FULL8 * 8 + TAIL` exact rows
    /// (`1 <= TAIL <= 8`), zero dummy loads and zero stack offset indirection.
    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn iq4xs_tile_avx2<const QMAX63: bool, const FULL8: usize, const TAIL: usize>(
        p: &Product<Iq4XsMatrix>,
        st_ptr: *const f32,
        m_pad: usize,
        y: *mut f32,
        c0: usize,
        c1: usize,
        i: usize,
    ) {
        let (a, w, bp, _, accumulate) = p.parts();
        let raw = w.bytes();
        let row_bytes = w.row_bytes;
        let n = w.n;
        let k_blocks = w.k / IQ4_XS_BLOCK_ELEMS;
        let stride = a.k_pad;
        let xq_base = a.q.as_ptr().add(i * stride);
        let lut128 = _mm_loadu_si128(KVALUES_IQ4NL.as_ptr() as *const __m128i);
        let lut256 = _mm256_broadcastsi128_si256(lut128);
        let mask_0f_256 = _mm256_set1_epi8(0x0f);
        let ones16 = _mm256_set1_epi16(1);
        let tail_base = FULL8 * 8;

        for j in c0..c1 {
            let col_ptr = raw.as_ptr().add(j * row_bytes);
            let bval = if bp.is_null() { 0.0 } else { *bp.add(j) };
            let mut acc0 = _mm256_setzero_ps();
            let mut acc_t8 = _mm256_setzero_ps();
            let mut acc_t4 = _mm_setzero_ps();

            for b in 0..k_blocks {
                let blk = col_ptr.add(b * IQ4_XS_BLOCK_BYTES);
                let d = f16_scalar(blk);
                let sh = (blk.add(2) as *const u16).read_unaligned();
                let sl = (blk.add(4) as *const u32).read_unaligned();
                for ib in 0..8 {
                    let ls =
                        (((sl >> (4 * ib)) & 0x0f) as i32) | (i32::from((sh >> (2 * ib)) & 3) << 4);
                    let dl = _mm256_set1_ps(d * (ls - 32) as f32);
                    let g = b * 8 + ib;
                    let off = g * 32;
                    let wv = unpack_iq4xs_subblock_256(blk.add(8 + ib * 16), lut256, mask_0f_256);
                    let w_abs = _mm256_abs_epi8(wv);
                    let st_g = st_ptr.add(g * m_pad + i);

                    if FULL8 >= 1 {
                        acc0 = dot_exact_8::<QMAX63, 8>(
                            xq_base, stride, 0, off, w_abs, wv, ones16, st_g, dl, acc0,
                        );
                    }
                    if TAIL > 4 {
                        acc_t8 = dot_exact_8::<QMAX63, TAIL>(
                            xq_base,
                            stride,
                            tail_base,
                            off,
                            w_abs,
                            wv,
                            ones16,
                            st_g.add(tail_base),
                            dl,
                            acc_t8,
                        );
                    } else {
                        acc_t4 = dot_exact_4::<QMAX63, TAIL>(
                            xq_base,
                            stride,
                            tail_base,
                            off,
                            w_abs,
                            wv,
                            ones16,
                            st_g.add(tail_base),
                            _mm256_castps256_ps128(dl),
                            acc_t4,
                        );
                    }
                }
            }
            if FULL8 >= 1 {
                store_8_rows(acc0, y, i, j, n, bval, accumulate);
            }
            if TAIL > 4 {
                store_rows_8(acc_t8, y, i + tail_base, TAIL, j, n, bval, accumulate);
            } else {
                store_rows_4(acc_t4, y, i + tail_base, TAIL, j, n, bval, accumulate);
            }
        }
    }

    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline(never)]
    unsafe fn iq4xs_m12_avx2<const QMAX63: bool>(
        p: &Product<Iq4XsMatrix>,
        y: *mut f32,
        c0: usize,
        c1: usize,
    ) {
        let (a, w, bp, m, accumulate) = p.parts();
        let raw = w.bytes();
        let rb = w.row_bytes;
        let rb2 = rb * 2;
        let rb3 = rb * 3;
        let n = w.n;
        let k_blocks = w.k / IQ4_XS_BLOCK_ELEMS;
        let lut128 = _mm_loadu_si128(KVALUES_IQ4NL.as_ptr() as *const __m128i);
        let lut256 = _mm256_broadcastsi128_si256(lut128);
        let mask_0f_256 = _mm256_set1_epi8(0x0f);
        let ones16 = _mm256_set1_epi16(1);
        let (xq0, xs0) = a.row(0);
        let (xq1, xs1) = if m == 2 { a.row(1) } else { (xq0, xs0) };

        let mut j = c0;
        while j + 8 <= c1 {
            let cp0 = raw.as_ptr().add(j * rb);
            let cp4 = cp0.add(rb * 4);
            let mut acc0 = _mm256_setzero_ps();
            let mut acc1 = _mm256_setzero_ps();

            for b in 0..k_blocks {
                let boff = b * IQ4_XS_BLOCK_BYTES;
                let a0 = cp0.add(boff);
                let a1 = a0.add(rb);
                let a2 = a0.add(rb2);
                let a3 = a0.add(rb3);
                let d_lo = pack_f16_x4(a0, a1, a2, a3);
                let sh0 = (a0.add(2) as *const u16).read_unaligned();
                let sh1 = (a1.add(2) as *const u16).read_unaligned();
                let sh2 = (a2.add(2) as *const u16).read_unaligned();
                let sh3 = (a3.add(2) as *const u16).read_unaligned();
                let sl0 = (a0.add(4) as *const u32).read_unaligned();
                let sl1 = (a1.add(4) as *const u32).read_unaligned();
                let sl2 = (a2.add(4) as *const u32).read_unaligned();
                let sl3 = (a3.add(4) as *const u32).read_unaligned();

                let c0p = cp4.add(boff);
                let c1p = c0p.add(rb);
                let c2p = c0p.add(rb2);
                let c3p = c0p.add(rb3);
                let d_hi = pack_f16_x4(c0p, c1p, c2p, c3p);
                let sh4 = (c0p.add(2) as *const u16).read_unaligned();
                let sh5 = (c1p.add(2) as *const u16).read_unaligned();
                let sh6 = (c2p.add(2) as *const u16).read_unaligned();
                let sh7 = (c3p.add(2) as *const u16).read_unaligned();
                let sl4 = (c0p.add(4) as *const u32).read_unaligned();
                let sl5 = (c1p.add(4) as *const u32).read_unaligned();
                let sl6 = (c2p.add(4) as *const u32).read_unaligned();
                let sl7 = (c3p.add(4) as *const u32).read_unaligned();
                let d8 = f16_x8_pair(d_lo, d_hi);

                for ib in 0..8 {
                    let g = b * 8 + ib;
                    let sl_sh = 4 * ib;
                    let sh_sh = 2 * ib;
                    let qoff = boff + 8 + ib * 16;

                    macro_rules! ls_val {
                        ($sl:expr, $sh:expr) => {
                            ((($sl >> sl_sh) & 0x0f) as i32 | (i32::from(($sh >> sh_sh) & 3) << 4))
                                - 32
                        };
                    }
                    let ls8 = _mm256_setr_epi32(
                        ls_val!(sl0, sh0),
                        ls_val!(sl1, sh1),
                        ls_val!(sl2, sh2),
                        ls_val!(sl3, sh3),
                        ls_val!(sl4, sh4),
                        ls_val!(sl5, sh5),
                        ls_val!(sl6, sh6),
                        ls_val!(sl7, sh7),
                    );

                    if m == 1 {
                        let xv = _mm256_loadu_si256(xq0.as_ptr().add(g * 32) as *const __m256i);
                        // KVALUES_IQ4NL is in [-127, 113] (never -128), so |x| * sign(w, x) is exact.
                        let xa = _mm256_abs_epi8(xv);
                        macro_rules! half4_m1 {
                            ($base:expr) => {{
                                let q0 = $base.add(qoff);
                                let p0 = _mm256_maddubs_epi16(
                                    xa,
                                    _mm256_sign_epi8(
                                        unpack_iq4xs_subblock_256(q0, lut256, mask_0f_256),
                                        xv,
                                    ),
                                );
                                let p1 = _mm256_maddubs_epi16(
                                    xa,
                                    _mm256_sign_epi8(
                                        unpack_iq4xs_subblock_256(q0.add(rb), lut256, mask_0f_256),
                                        xv,
                                    ),
                                );
                                let p2 = _mm256_maddubs_epi16(
                                    xa,
                                    _mm256_sign_epi8(
                                        unpack_iq4xs_subblock_256(q0.add(rb2), lut256, mask_0f_256),
                                        xv,
                                    ),
                                );
                                let p3 = _mm256_maddubs_epi16(
                                    xa,
                                    _mm256_sign_epi8(
                                        unpack_iq4xs_subblock_256(q0.add(rb3), lut256, mask_0f_256),
                                        xv,
                                    ),
                                );
                                reduce4_p16_half::<QMAX63>(p0, p1, p2, p3, ones16)
                            }};
                        }
                        let h03 = half4_m1!(cp0);
                        let h47 = half4_m1!(cp4);
                        let dots =
                            _mm256_cvtepi32_ps(_mm256_mullo_epi32(combine8_halves(h03, h47), ls8));
                        acc0 =
                            _mm256_fmadd_ps(dots, _mm256_mul_ps(d8, _mm256_set1_ps(xs0[g])), acc0);
                    } else {
                        let xv0 = _mm256_loadu_si256(xq0.as_ptr().add(g * 32) as *const __m256i);
                        let xv1 = _mm256_loadu_si256(xq1.as_ptr().add(g * 32) as *const __m256i);
                        macro_rules! half4_m2 {
                            ($base:expr) => {{
                                let q0 = $base.add(qoff);
                                let w0 = unpack_iq4xs_subblock_256(q0, lut256, mask_0f_256);
                                let wa0 = _mm256_abs_epi8(w0);
                                let p00 = _mm256_maddubs_epi16(wa0, _mm256_sign_epi8(xv0, w0));
                                let p10 = _mm256_maddubs_epi16(wa0, _mm256_sign_epi8(xv1, w0));
                                let w1 = unpack_iq4xs_subblock_256(q0.add(rb), lut256, mask_0f_256);
                                let wa1 = _mm256_abs_epi8(w1);
                                let p01 = _mm256_maddubs_epi16(wa1, _mm256_sign_epi8(xv0, w1));
                                let p11 = _mm256_maddubs_epi16(wa1, _mm256_sign_epi8(xv1, w1));
                                let w2 =
                                    unpack_iq4xs_subblock_256(q0.add(rb2), lut256, mask_0f_256);
                                let wa2 = _mm256_abs_epi8(w2);
                                let p02 = _mm256_maddubs_epi16(wa2, _mm256_sign_epi8(xv0, w2));
                                let p12 = _mm256_maddubs_epi16(wa2, _mm256_sign_epi8(xv1, w2));
                                let w3 =
                                    unpack_iq4xs_subblock_256(q0.add(rb3), lut256, mask_0f_256);
                                let wa3 = _mm256_abs_epi8(w3);
                                let p03 = _mm256_maddubs_epi16(wa3, _mm256_sign_epi8(xv0, w3));
                                let p13 = _mm256_maddubs_epi16(wa3, _mm256_sign_epi8(xv1, w3));
                                (
                                    reduce4_p16_half::<QMAX63>(p00, p01, p02, p03, ones16),
                                    reduce4_p16_half::<QMAX63>(p10, p11, p12, p13, ones16),
                                )
                            }};
                        }
                        let (h03_0, h03_1) = half4_m2!(cp0);
                        let (h47_0, h47_1) = half4_m2!(cp4);
                        let dots0 = _mm256_cvtepi32_ps(_mm256_mullo_epi32(
                            combine8_halves(h03_0, h47_0),
                            ls8,
                        ));
                        let dots1 = _mm256_cvtepi32_ps(_mm256_mullo_epi32(
                            combine8_halves(h03_1, h47_1),
                            ls8,
                        ));
                        acc0 =
                            _mm256_fmadd_ps(dots0, _mm256_mul_ps(d8, _mm256_set1_ps(xs0[g])), acc0);
                        acc1 =
                            _mm256_fmadd_ps(dots1, _mm256_mul_ps(d8, _mm256_set1_ps(xs1[g])), acc1);
                    }
                }
            }
            store_8_cols(acc0, bp, y, 0, j, n, accumulate);
            if m == 2 {
                store_8_cols(acc1, bp, y, 1, j, n, accumulate);
            }
            j += 8;
        }
        while j < c1 {
            let col_ptr = raw.as_ptr().add(j * rb);
            let bval = if bp.is_null() { 0.0 } else { *bp.add(j) };
            let mut acc0 = _mm256_setzero_ps();
            let mut acc1 = _mm256_setzero_ps();
            for b in 0..k_blocks {
                let blk = col_ptr.add(b * IQ4_XS_BLOCK_BYTES);
                let d = f16_scalar(blk);
                let sh = (blk.add(2) as *const u16).read_unaligned();
                let sl = (blk.add(4) as *const u32).read_unaligned();
                for ib in 0..8 {
                    let ls =
                        (((sl >> (4 * ib)) & 0x0f) as i32) | (i32::from((sh >> (2 * ib)) & 3) << 4);
                    let dl = d * (ls - 32) as f32;
                    let g = b * 8 + ib;
                    let wv = unpack_iq4xs_subblock_256(blk.add(8 + ib * 16), lut256, mask_0f_256);
                    let wa = _mm256_abs_epi8(wv);
                    let xv0 = _mm256_loadu_si256(xq0.as_ptr().add(g * 32) as *const __m256i);
                    let p0 = _mm256_madd_epi16(
                        _mm256_maddubs_epi16(wa, _mm256_sign_epi8(xv0, wv)),
                        ones16,
                    );
                    acc0 =
                        _mm256_fmadd_ps(_mm256_cvtepi32_ps(p0), _mm256_set1_ps(dl * xs0[g]), acc0);
                    if m == 2 {
                        let xv1 = _mm256_loadu_si256(xq1.as_ptr().add(g * 32) as *const __m256i);
                        let p1 = _mm256_madd_epi16(
                            _mm256_maddubs_epi16(wa, _mm256_sign_epi8(xv1, wv)),
                            ones16,
                        );
                        acc1 = _mm256_fmadd_ps(
                            _mm256_cvtepi32_ps(p1),
                            _mm256_set1_ps(dl * xs1[g]),
                            acc1,
                        );
                    }
                }
            }
            write_out(y, j, hsum256_ps(acc0), bval, accumulate);
            if m == 2 {
                write_out(y, n + j, hsum256_ps(acc1), bval, accumulate);
            }
            j += 1;
        }
    }

    /// AVX2 + FMA + F16C `IQ4_XS` matmul kernel.
    #[target_feature(enable = "avx2,fma,f16c")]
    pub(super) unsafe fn matmul_iq4xs_avx2<const QMAX63: bool>(
        p: &Product<Iq4XsMatrix>,
        scales_t: &[f32],
        m_pad: usize,
        y: *mut f32,
        cols: Range<usize>,
    ) {
        const _: () = assert!(GROUP == 32);
        let m = p.rows;
        let Range { start: c0, end: c1 } = cols;
        if m <= 2 {
            iq4xs_m12_avx2::<QMAX63>(p, y, c0, c1);
            return;
        }
        let st_ptr = scales_t.as_ptr();
        #[cfg(target_arch = "x86_64")]
        let max_chunk = if QMAX63 { 16 } else { 8 };
        #[cfg(target_arch = "x86")]
        let max_chunk = 8;
        let mut i = 0;
        while i < m {
            let rows = (m - i).min(max_chunk);
            match rows {
                1 => iq4xs_tile_avx2::<QMAX63, 0, 1>(p, st_ptr, m_pad, y, c0, c1, i),
                2 => iq4xs_tile_avx2::<QMAX63, 0, 2>(p, st_ptr, m_pad, y, c0, c1, i),
                3 => iq4xs_tile_avx2::<QMAX63, 0, 3>(p, st_ptr, m_pad, y, c0, c1, i),
                4 => iq4xs_tile_avx2::<QMAX63, 0, 4>(p, st_ptr, m_pad, y, c0, c1, i),
                5 => iq4xs_tile_avx2::<QMAX63, 0, 5>(p, st_ptr, m_pad, y, c0, c1, i),
                6 => iq4xs_tile_avx2::<QMAX63, 0, 6>(p, st_ptr, m_pad, y, c0, c1, i),
                7 => iq4xs_tile_avx2::<QMAX63, 0, 7>(p, st_ptr, m_pad, y, c0, c1, i),
                8 => iq4xs_tile_avx2::<QMAX63, 0, 8>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                9 => iq4xs_tile_avx2::<true, 1, 1>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                10 => iq4xs_tile_avx2::<true, 1, 2>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                11 => iq4xs_tile_avx2::<true, 1, 3>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                12 => iq4xs_tile_avx2::<true, 1, 4>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                13 => iq4xs_tile_avx2::<true, 1, 5>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                14 => iq4xs_tile_avx2::<true, 1, 6>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                15 => iq4xs_tile_avx2::<true, 1, 7>(p, st_ptr, m_pad, y, c0, c1, i),
                #[cfg(target_arch = "x86_64")]
                16 => iq4xs_tile_avx2::<true, 1, 8>(p, st_ptr, m_pad, y, c0, c1, i),
                _ => unreachable!(),
            }
            i += rows;
        }
    }

    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline(never)]
    unsafe fn q8_0_m12_avx2<const QMAX63: bool>(
        p: &Product<Q8_0Matrix>,
        y: *mut f32,
        c0: usize,
        c1: usize,
    ) {
        let (a, w, bp, m, accumulate) = p.parts();
        let raw = w.bytes();
        let rb = w.row_bytes;
        let rb2 = rb * 2;
        let rb3 = rb * 3;
        let n = w.n;
        let k_groups = w.k / Q8_0_BLOCK_ELEMS;
        let ones16 = _mm256_set1_epi16(1);
        let (xq0, xs0) = a.row(0);
        let (xq1, xs1) = if m == 2 { a.row(1) } else { (xq0, xs0) };

        let mut j = c0;
        while j + 8 <= c1 {
            let cp0 = raw.as_ptr().add(j * rb);
            let cp4 = cp0.add(rb * 4);
            let mut acc0 = _mm256_setzero_ps();
            let mut acc1 = _mm256_setzero_ps();

            for g in 0..k_groups {
                let boff = g * Q8_0_BLOCK_BYTES;
                if m == 1 {
                    let xv = _mm256_loadu_si256(xq0.as_ptr().add(g * 32) as *const __m256i);
                    macro_rules! half4_m1 {
                        ($base:expr) => {{
                            let b0 = $base.add(boff);
                            let b1 = b0.add(rb);
                            let b2 = b0.add(rb2);
                            let b3 = b0.add(rb3);
                            let d4 = pack_f16_x4(b0, b1, b2, b3);
                            let w0 = _mm256_loadu_si256(b0.add(2) as *const __m256i);
                            let p0 =
                                _mm256_maddubs_epi16(_mm256_abs_epi8(w0), _mm256_sign_epi8(xv, w0));
                            let w1 = _mm256_loadu_si256(b1.add(2) as *const __m256i);
                            let p1 =
                                _mm256_maddubs_epi16(_mm256_abs_epi8(w1), _mm256_sign_epi8(xv, w1));
                            let w2 = _mm256_loadu_si256(b2.add(2) as *const __m256i);
                            let p2 =
                                _mm256_maddubs_epi16(_mm256_abs_epi8(w2), _mm256_sign_epi8(xv, w2));
                            let w3 = _mm256_loadu_si256(b3.add(2) as *const __m256i);
                            let p3 =
                                _mm256_maddubs_epi16(_mm256_abs_epi8(w3), _mm256_sign_epi8(xv, w3));
                            (d4, reduce4_p16_half::<QMAX63>(p0, p1, p2, p3, ones16))
                        }};
                    }
                    let (d_lo, h03) = half4_m1!(cp0);
                    let (d_hi, h47) = half4_m1!(cp4);
                    let d8 = f16_x8_pair(d_lo, d_hi);
                    let dots = _mm256_cvtepi32_ps(combine8_halves(h03, h47));
                    acc0 = _mm256_fmadd_ps(dots, _mm256_mul_ps(d8, _mm256_set1_ps(xs0[g])), acc0);
                } else {
                    let xv0 = _mm256_loadu_si256(xq0.as_ptr().add(g * 32) as *const __m256i);
                    let xv1 = _mm256_loadu_si256(xq1.as_ptr().add(g * 32) as *const __m256i);
                    macro_rules! half4_m2 {
                        ($base:expr) => {{
                            let b0 = $base.add(boff);
                            let b1 = b0.add(rb);
                            let b2 = b0.add(rb2);
                            let b3 = b0.add(rb3);
                            let d4 = pack_f16_x4(b0, b1, b2, b3);
                            let w0 = _mm256_loadu_si256(b0.add(2) as *const __m256i);
                            let wa0 = _mm256_abs_epi8(w0);
                            let p00 = _mm256_maddubs_epi16(wa0, _mm256_sign_epi8(xv0, w0));
                            let p10 = _mm256_maddubs_epi16(wa0, _mm256_sign_epi8(xv1, w0));
                            let w1 = _mm256_loadu_si256(b1.add(2) as *const __m256i);
                            let wa1 = _mm256_abs_epi8(w1);
                            let p01 = _mm256_maddubs_epi16(wa1, _mm256_sign_epi8(xv0, w1));
                            let p11 = _mm256_maddubs_epi16(wa1, _mm256_sign_epi8(xv1, w1));
                            let w2 = _mm256_loadu_si256(b2.add(2) as *const __m256i);
                            let wa2 = _mm256_abs_epi8(w2);
                            let p02 = _mm256_maddubs_epi16(wa2, _mm256_sign_epi8(xv0, w2));
                            let p12 = _mm256_maddubs_epi16(wa2, _mm256_sign_epi8(xv1, w2));
                            let w3 = _mm256_loadu_si256(b3.add(2) as *const __m256i);
                            let wa3 = _mm256_abs_epi8(w3);
                            let p03 = _mm256_maddubs_epi16(wa3, _mm256_sign_epi8(xv0, w3));
                            let p13 = _mm256_maddubs_epi16(wa3, _mm256_sign_epi8(xv1, w3));
                            (
                                d4,
                                reduce4_p16_half::<QMAX63>(p00, p01, p02, p03, ones16),
                                reduce4_p16_half::<QMAX63>(p10, p11, p12, p13, ones16),
                            )
                        }};
                    }
                    let (d_lo, h03_0, h03_1) = half4_m2!(cp0);
                    let (d_hi, h47_0, h47_1) = half4_m2!(cp4);
                    let d8 = f16_x8_pair(d_lo, d_hi);
                    let dots0 = _mm256_cvtepi32_ps(combine8_halves(h03_0, h47_0));
                    let dots1 = _mm256_cvtepi32_ps(combine8_halves(h03_1, h47_1));
                    acc0 = _mm256_fmadd_ps(dots0, _mm256_mul_ps(d8, _mm256_set1_ps(xs0[g])), acc0);
                    acc1 = _mm256_fmadd_ps(dots1, _mm256_mul_ps(d8, _mm256_set1_ps(xs1[g])), acc1);
                }
            }
            store_8_cols(acc0, bp, y, 0, j, n, accumulate);
            if m == 2 {
                store_8_cols(acc1, bp, y, 1, j, n, accumulate);
            }
            j += 8;
        }
        while j < c1 {
            let col_ptr = raw.as_ptr().add(j * rb);
            let bval = if bp.is_null() { 0.0 } else { *bp.add(j) };
            let mut acc0 = _mm256_setzero_ps();
            let mut acc1 = _mm256_setzero_ps();
            for g in 0..k_groups {
                let blk = col_ptr.add(g * Q8_0_BLOCK_BYTES);
                let d = f16_scalar(blk);
                let wv = _mm256_loadu_si256(blk.add(2) as *const __m256i);
                let wa = _mm256_abs_epi8(wv);
                let xv0 = _mm256_loadu_si256(xq0.as_ptr().add(g * 32) as *const __m256i);
                let p0 =
                    _mm256_madd_epi16(_mm256_maddubs_epi16(wa, _mm256_sign_epi8(xv0, wv)), ones16);
                acc0 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(p0), _mm256_set1_ps(d * xs0[g]), acc0);
                if m == 2 {
                    let xv1 = _mm256_loadu_si256(xq1.as_ptr().add(g * 32) as *const __m256i);
                    let p1 = _mm256_madd_epi16(
                        _mm256_maddubs_epi16(wa, _mm256_sign_epi8(xv1, wv)),
                        ones16,
                    );
                    acc1 =
                        _mm256_fmadd_ps(_mm256_cvtepi32_ps(p1), _mm256_set1_ps(d * xs1[g]), acc1);
                }
            }
            write_out(y, j, hsum256_ps(acc0), bval, accumulate);
            if m == 2 {
                write_out(y, n + j, hsum256_ps(acc1), bval, accumulate);
            }
            j += 1;
        }
    }

    /// 8-column L1d-panel AVX2 kernel for shifted `Q8_0` activations (`x_tilde =
    /// x_q + 64 in [1..=127]`, `QMAX63 == true`). Zero `vpabsb`/`vpsignb` in the
    /// inner loop: `_mm256_maddubs_epi16(x_tilde, w)` never saturates `i16`
    /// (`127 * 128 * 2 = 32,512 <= 32,768`).
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline(never)]
    unsafe fn q8_0_panel8_shifted_avx2(p: &Product<Q8_0Matrix>, y: *mut f32, c0: usize, c1: usize) {
        const CHUNK_ROWS: usize = 64;
        #[repr(align(32))]
        struct Carry8([[f32; 8]; CHUNK_ROWS]);
        #[repr(align(32))]
        struct Carry1([f32; CHUNK_ROWS]);

        let (a, w, bp, m, accumulate) = p.parts();
        let raw = w.bytes();
        let rb = w.row_bytes;
        let n = w.n;
        let k_groups = w.k / Q8_0_BLOCK_ELEMS;
        let stride = a.k_pad;
        let groups = a.groups;
        let xq_base = a.q.as_ptr();
        let xs_base = a.scales.as_ptr();
        let ones16 = _mm256_set1_epi16(1);
        let v1 = _mm256_set1_epi8(1);

        let mut j = c0;
        if m == 1 {
            while j + 8 <= c1 {
                let cp0 = raw.as_ptr().add(j * rb);
                let mut acc = _mm256_setzero_ps();
                for g in 0..k_groups {
                    let boff = g * Q8_0_BLOCK_BYTES;
                    let b0 = cp0.add(boff);
                    let b1 = b0.add(rb);
                    let b2 = b1.add(rb);
                    let b3 = b2.add(rb);
                    let b4 = b3.add(rb);
                    let b5 = b4.add(rb);
                    let b6 = b5.add(rb);
                    let b7 = b6.add(rb);
                    let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                    let xv = _mm256_loadu_si256(xq_base.add(g * 32) as *const __m256i);
                    macro_rules! col_pair {
                        ($blk:expr) => {{
                            let wv = _mm256_loadu_si256($blk.add(2) as *const __m256i);
                            (
                                _mm256_madd_epi16(_mm256_maddubs_epi16(xv, wv), ones16),
                                _mm256_madd_epi16(_mm256_maddubs_epi16(v1, wv), ones16),
                            )
                        }};
                    }
                    let (q0, wb0) = col_pair!(b0);
                    let (q1, wb1) = col_pair!(b1);
                    let (q2, wb2) = col_pair!(b2);
                    let (q3, wb3) = col_pair!(b3);
                    let (q4, wb4) = col_pair!(b4);
                    let (q5, wb5) = col_pair!(b5);
                    let (q6, wb6) = col_pair!(b6);
                    let (q7, wb7) = col_pair!(b7);
                    let dots = combine8_halves(
                        reduce4_i32_half(q0, q1, q2, q3),
                        reduce4_i32_half(q4, q5, q6, q7),
                    );
                    let wbias = _mm256_slli_epi32::<6>(combine8_halves(
                        reduce4_i32_half(wb0, wb1, wb2, wb3),
                        reduce4_i32_half(wb4, wb5, wb6, wb7),
                    ));
                    let xs = _mm256_set1_ps(*xs_base.add(g));
                    acc = _mm256_fmadd_ps(
                        _mm256_cvtepi32_ps(_mm256_sub_epi32(dots, wbias)),
                        _mm256_mul_ps(d8, xs),
                        acc,
                    );
                }
                store_8_cols(acc, bp, y, 0, j, n, accumulate);
                j += 8;
            }
        } else if m == 2 {
            while j + 8 <= c1 {
                let cp0 = raw.as_ptr().add(j * rb);
                let mut acc0 = _mm256_setzero_ps();
                let mut acc1 = _mm256_setzero_ps();
                for g in 0..k_groups {
                    let boff = g * Q8_0_BLOCK_BYTES;
                    let b0 = cp0.add(boff);
                    let b1 = b0.add(rb);
                    let b2 = b1.add(rb);
                    let b3 = b2.add(rb);
                    let b4 = b3.add(rb);
                    let b5 = b4.add(rb);
                    let b6 = b5.add(rb);
                    let b7 = b6.add(rb);
                    let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                    let xv0 = _mm256_loadu_si256(xq_base.add(g * 32) as *const __m256i);
                    let xv1 = _mm256_loadu_si256(xq_base.add(stride + g * 32) as *const __m256i);
                    macro_rules! col_tri {
                        ($blk:expr) => {{
                            let wv = _mm256_loadu_si256($blk.add(2) as *const __m256i);
                            (
                                _mm256_madd_epi16(_mm256_maddubs_epi16(xv0, wv), ones16),
                                _mm256_madd_epi16(_mm256_maddubs_epi16(xv1, wv), ones16),
                                _mm256_madd_epi16(_mm256_maddubs_epi16(v1, wv), ones16),
                            )
                        }};
                    }
                    let (q00, q10, wb0) = col_tri!(b0);
                    let (q01, q11, wb1) = col_tri!(b1);
                    let (q02, q12, wb2) = col_tri!(b2);
                    let (q03, q13, wb3) = col_tri!(b3);
                    let (q04, q14, wb4) = col_tri!(b4);
                    let (q05, q15, wb5) = col_tri!(b5);
                    let (q06, q16, wb6) = col_tri!(b6);
                    let (q07, q17, wb7) = col_tri!(b7);
                    let wbias = _mm256_slli_epi32::<6>(combine8_halves(
                        reduce4_i32_half(wb0, wb1, wb2, wb3),
                        reduce4_i32_half(wb4, wb5, wb6, wb7),
                    ));
                    let dots0 = combine8_halves(
                        reduce4_i32_half(q00, q01, q02, q03),
                        reduce4_i32_half(q04, q05, q06, q07),
                    );
                    let dots1 = combine8_halves(
                        reduce4_i32_half(q10, q11, q12, q13),
                        reduce4_i32_half(q14, q15, q16, q17),
                    );
                    let xs0 = _mm256_set1_ps(*xs_base.add(g));
                    let xs1 = _mm256_set1_ps(*xs_base.add(groups + g));
                    acc0 = _mm256_fmadd_ps(
                        _mm256_cvtepi32_ps(_mm256_sub_epi32(dots0, wbias)),
                        _mm256_mul_ps(d8, xs0),
                        acc0,
                    );
                    acc1 = _mm256_fmadd_ps(
                        _mm256_cvtepi32_ps(_mm256_sub_epi32(dots1, wbias)),
                        _mm256_mul_ps(d8, xs1),
                        acc1,
                    );
                }
                store_8_cols(acc0, bp, y, 0, j, n, accumulate);
                store_8_cols(acc1, bp, y, 1, j, n, accumulate);
                j += 8;
            }
        } else {
            let mut carry = Carry8([[0.0f32; 8]; CHUNK_ROWS]);
            while j + 8 <= c1 {
                let cp0 = raw.as_ptr().add(j * rb);
                let mut row0 = 0;
                while row0 < m {
                    let chunk_rows = (m - row0).min(CHUNK_ROWS);
                    if row0 > 0 || j > c0 {
                        carry.0[..chunk_rows].fill([0.0; 8]);
                    }
                    for g in 0..k_groups {
                        let boff = g * Q8_0_BLOCK_BYTES;
                        let b0 = cp0.add(boff);
                        let b1 = b0.add(rb);
                        let b2 = b1.add(rb);
                        let b3 = b2.add(rb);
                        let b4 = b3.add(rb);
                        let b5 = b4.add(rb);
                        let b6 = b5.add(rb);
                        let b7 = b6.add(rb);
                        let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                        let w0 = _mm256_loadu_si256(b0.add(2) as *const __m256i);
                        let w1 = _mm256_loadu_si256(b1.add(2) as *const __m256i);
                        let w2 = _mm256_loadu_si256(b2.add(2) as *const __m256i);
                        let w3 = _mm256_loadu_si256(b3.add(2) as *const __m256i);
                        let w4 = _mm256_loadu_si256(b4.add(2) as *const __m256i);
                        let w5 = _mm256_loadu_si256(b5.add(2) as *const __m256i);
                        let w6 = _mm256_loadu_si256(b6.add(2) as *const __m256i);
                        let w7 = _mm256_loadu_si256(b7.add(2) as *const __m256i);
                        let wb01 = {
                            let a = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w0), ones16);
                            let b = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w1), ones16);
                            _mm256_add_epi32(
                                _mm256_unpacklo_epi32(a, b),
                                _mm256_unpackhi_epi32(a, b),
                            )
                        };
                        let wb23 = {
                            let a = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w2), ones16);
                            let b = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w3), ones16);
                            _mm256_add_epi32(
                                _mm256_unpacklo_epi32(a, b),
                                _mm256_unpackhi_epi32(a, b),
                            )
                        };
                        let wb03 = _mm256_add_epi32(
                            _mm256_unpacklo_epi64(wb01, wb23),
                            _mm256_unpackhi_epi64(wb01, wb23),
                        );
                        let wb45 = {
                            let a = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w4), ones16);
                            let b = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w5), ones16);
                            _mm256_add_epi32(
                                _mm256_unpacklo_epi32(a, b),
                                _mm256_unpackhi_epi32(a, b),
                            )
                        };
                        let wb67 = {
                            let a = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w6), ones16);
                            let b = _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w7), ones16);
                            _mm256_add_epi32(
                                _mm256_unpacklo_epi32(a, b),
                                _mm256_unpackhi_epi32(a, b),
                            )
                        };
                        let wb47 = _mm256_add_epi32(
                            _mm256_unpacklo_epi64(wb45, wb67),
                            _mm256_unpackhi_epi64(wb45, wb67),
                        );
                        let wbias = _mm256_slli_epi32::<6>(combine8_halves(wb03, wb47));

                        let xq_g = xq_base.add(row0 * stride + g * 32);
                        let xs_g = xs_base.add(row0 * groups + g);
                        for r in 0..chunk_rows {
                            let xv = _mm256_loadu_si256(xq_g.add(r * stride) as *const __m256i);
                            let q0 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w0), ones16);
                            let q1 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w1), ones16);
                            let s01 = _mm256_add_epi32(
                                _mm256_unpacklo_epi32(q0, q1),
                                _mm256_unpackhi_epi32(q0, q1),
                            );
                            let q2 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w2), ones16);
                            let q3 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w3), ones16);
                            let s23 = _mm256_add_epi32(
                                _mm256_unpacklo_epi32(q2, q3),
                                _mm256_unpackhi_epi32(q2, q3),
                            );
                            let h03 = _mm256_add_epi32(
                                _mm256_unpacklo_epi64(s01, s23),
                                _mm256_unpackhi_epi64(s01, s23),
                            );
                            let q4 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w4), ones16);
                            let q5 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w5), ones16);
                            let s45 = _mm256_add_epi32(
                                _mm256_unpacklo_epi32(q4, q5),
                                _mm256_unpackhi_epi32(q4, q5),
                            );
                            let q6 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w6), ones16);
                            let q7 = _mm256_madd_epi16(_mm256_maddubs_epi16(xv, w7), ones16);
                            let s67 = _mm256_add_epi32(
                                _mm256_unpacklo_epi32(q6, q7),
                                _mm256_unpackhi_epi32(q6, q7),
                            );
                            let h47 = _mm256_add_epi32(
                                _mm256_unpacklo_epi64(s45, s67),
                                _mm256_unpackhi_epi64(s45, s67),
                            );
                            let dots = _mm256_sub_epi32(combine8_halves(h03, h47), wbias);
                            let xs = _mm256_set1_ps(*xs_g.add(r * groups));
                            let cp = carry.0.as_mut_ptr().add(r) as *mut f32;
                            _mm256_store_ps(
                                cp,
                                _mm256_fmadd_ps(
                                    _mm256_cvtepi32_ps(dots),
                                    _mm256_mul_ps(d8, xs),
                                    _mm256_load_ps(cp),
                                ),
                            );
                        }
                    }
                    for r in 0..chunk_rows {
                        store_8_cols(
                            _mm256_load_ps(carry.0.as_ptr().add(r) as *const f32),
                            bp,
                            y,
                            row0 + r,
                            j,
                            n,
                            accumulate,
                        );
                    }
                    row0 += chunk_rows;
                }
                j += 8;
            }
        }
        if j < c1 {
            let mut carry1 = Carry1([0.0f32; CHUNK_ROWS]);
            while j < c1 {
                let col_ptr = raw.as_ptr().add(j * rb);
                let bval = if bp.is_null() { 0.0 } else { *bp.add(j) };
                let mut row0 = 0;
                while row0 < m {
                    let chunk_rows = (m - row0).min(CHUNK_ROWS);
                    carry1.0[..chunk_rows].fill(0.0);
                    for g in 0..k_groups {
                        let blk = col_ptr.add(g * Q8_0_BLOCK_BYTES);
                        let d = f16_scalar(blk);
                        let wv = _mm256_loadu_si256(blk.add(2) as *const __m256i);
                        let wbias =
                            hsum_i32_256(_mm256_madd_epi16(_mm256_maddubs_epi16(v1, wv), ones16))
                                << 6;
                        let xq_g = xq_base.add(row0 * stride + g * 32);
                        let xs_g = xs_base.add(row0 * groups + g);
                        for (r, slot) in carry1.0.iter_mut().enumerate().take(chunk_rows) {
                            let xv = _mm256_loadu_si256(xq_g.add(r * stride) as *const __m256i);
                            let dot = hsum_i32_256(_mm256_madd_epi16(
                                _mm256_maddubs_epi16(xv, wv),
                                ones16,
                            )) - wbias;
                            *slot += (dot as f32) * (d * *xs_g.add(r * groups));
                        }
                    }
                    for (r, &val) in carry1.0.iter().enumerate().take(chunk_rows) {
                        write_out(y, (row0 + r) * n + j, val, bval, accumulate);
                    }
                    row0 += chunk_rows;
                }
                j += 1;
            }
        }
    }

    /// 4-column L1d-panel AVX2 kernel for unshifted `Q8_0` activations (`m >= 3`).
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline(never)]
    unsafe fn q8_0_panel4_unshifted_avx2<const QMAX63: bool>(
        p: &Product<Q8_0Matrix>,
        y: *mut f32,
        c0: usize,
        c1: usize,
    ) {
        const CHUNK_ROWS: usize = 64;
        #[repr(align(16))]
        struct Carry4([[f32; 4]; CHUNK_ROWS]);
        #[repr(align(16))]
        struct Carry1([f32; CHUNK_ROWS]);

        let (a, w, bp, m, accumulate) = p.parts();
        let raw = w.bytes();
        let rb = w.row_bytes;
        let n = w.n;
        let k_groups = w.k / Q8_0_BLOCK_ELEMS;
        let stride = a.k_pad;
        let groups = a.groups;
        let xq_base = a.q.as_ptr();
        let xs_base = a.scales.as_ptr();
        let ones16 = _mm256_set1_epi16(1);

        let mut j = c0;
        if j + 4 <= c1 {
            let mut carry = Carry4([[0.0f32; 4]; CHUNK_ROWS]);
            while j + 4 <= c1 {
                let cp0 = raw.as_ptr().add(j * rb);
                let mut row0 = 0;
                while row0 < m {
                    let chunk_rows = (m - row0).min(CHUNK_ROWS);
                    if row0 > 0 || j > c0 {
                        carry.0[..chunk_rows].fill([0.0; 4]);
                    }
                    for g in 0..k_groups {
                        let boff = g * Q8_0_BLOCK_BYTES;
                        let b0 = cp0.add(boff);
                        let b1 = b0.add(rb);
                        let b2 = b1.add(rb);
                        let b3 = b2.add(rb);
                        let d4 = f16_x4(b0, b1, b2, b3);
                        let w0 = _mm256_loadu_si256(b0.add(2) as *const __m256i);
                        let w1 = _mm256_loadu_si256(b1.add(2) as *const __m256i);
                        let w2 = _mm256_loadu_si256(b2.add(2) as *const __m256i);
                        let w3 = _mm256_loadu_si256(b3.add(2) as *const __m256i);
                        let wa0 = _mm256_abs_epi8(w0);
                        let wa1 = _mm256_abs_epi8(w1);
                        let wa2 = _mm256_abs_epi8(w2);
                        let wa3 = _mm256_abs_epi8(w3);
                        let xq_g = xq_base.add(row0 * stride + g * 32);
                        let xs_g = xs_base.add(row0 * groups + g);
                        for r in 0..chunk_rows {
                            let xv = _mm256_loadu_si256(xq_g.add(r * stride) as *const __m256i);
                            let p0 = _mm256_maddubs_epi16(wa0, _mm256_sign_epi8(xv, w0));
                            let p1 = _mm256_maddubs_epi16(wa1, _mm256_sign_epi8(xv, w1));
                            let p2 = _mm256_maddubs_epi16(wa2, _mm256_sign_epi8(xv, w2));
                            let p3 = _mm256_maddubs_epi16(wa3, _mm256_sign_epi8(xv, w3));
                            let dots4 = reduce4_p16::<QMAX63>(p0, p1, p2, p3, ones16);
                            let xs = _mm_set1_ps(*xs_g.add(r * groups));
                            let cp = carry.0.as_mut_ptr().add(r) as *mut f32;
                            _mm_store_ps(
                                cp,
                                _mm_fmadd_ps(
                                    _mm_cvtepi32_ps(dots4),
                                    _mm_mul_ps(d4, xs),
                                    _mm_load_ps(cp),
                                ),
                            );
                        }
                    }
                    for r in 0..chunk_rows {
                        store_4_cols(
                            _mm_load_ps(carry.0.as_ptr().add(r) as *const f32),
                            bp,
                            y,
                            row0 + r,
                            j,
                            n,
                            accumulate,
                        );
                    }
                    row0 += chunk_rows;
                }
                j += 4;
            }
        }
        if j < c1 {
            let mut carry1 = Carry1([0.0f32; CHUNK_ROWS]);
            while j < c1 {
                let col_ptr = raw.as_ptr().add(j * rb);
                let bval = if bp.is_null() { 0.0 } else { *bp.add(j) };
                let mut row0 = 0;
                while row0 < m {
                    let chunk_rows = (m - row0).min(CHUNK_ROWS);
                    carry1.0[..chunk_rows].fill(0.0);
                    for g in 0..k_groups {
                        let blk = col_ptr.add(g * Q8_0_BLOCK_BYTES);
                        let d = f16_scalar(blk);
                        let wv = _mm256_loadu_si256(blk.add(2) as *const __m256i);
                        let wa = _mm256_abs_epi8(wv);
                        let xq_g = xq_base.add(row0 * stride + g * 32);
                        let xs_g = xs_base.add(row0 * groups + g);
                        for (r, slot) in carry1.0.iter_mut().enumerate().take(chunk_rows) {
                            let xv = _mm256_loadu_si256(xq_g.add(r * stride) as *const __m256i);
                            let dot = hsum_i32_256(_mm256_madd_epi16(
                                _mm256_maddubs_epi16(wa, _mm256_sign_epi8(xv, wv)),
                                ones16,
                            ));
                            *slot += (dot as f32) * (d * *xs_g.add(r * groups));
                        }
                    }
                    for (r, &val) in carry1.0.iter().enumerate().take(chunk_rows) {
                        write_out(y, (row0 + r) * n + j, val, bval, accumulate);
                    }
                    row0 += chunk_rows;
                }
                j += 1;
            }
        }
    }

    #[cfg(target_arch = "x86")]
    #[target_feature(enable = "avx2,fma,f16c")]
    #[inline(never)]
    unsafe fn q8_0_col1_x86_avx2(p: &Product<Q8_0Matrix>, y: *mut f32, c0: usize, c1: usize) {
        let (a, w, bp, m, accumulate) = p.parts();
        let raw = w.bytes();
        let rb = w.row_bytes;
        let n = w.n;
        let k_groups = w.k / Q8_0_BLOCK_ELEMS;
        let ones16 = _mm256_set1_epi16(1);
        let v1 = _mm256_set1_epi8(1);
        for j in c0..c1 {
            let col_ptr = raw.as_ptr().add(j * rb);
            let bval = if bp.is_null() { 0.0 } else { *bp.add(j) };
            for i in 0..m {
                let (xq, xs) = a.row(i);
                let mut sum = 0.0f32;
                for g in 0..k_groups {
                    let blk = col_ptr.add(g * Q8_0_BLOCK_BYTES);
                    let d = f16_scalar(blk);
                    let wv = _mm256_loadu_si256(blk.add(2) as *const __m256i);
                    let xv = _mm256_loadu_si256(xq.as_ptr().add(g * 32) as *const __m256i);
                    let dot = if a.shifted {
                        let wbias =
                            hsum_i32_256(_mm256_madd_epi16(_mm256_maddubs_epi16(v1, wv), ones16))
                                << 6;
                        hsum_i32_256(_mm256_madd_epi16(_mm256_maddubs_epi16(xv, wv), ones16))
                            - wbias
                    } else {
                        let wa = _mm256_abs_epi8(wv);
                        hsum_i32_256(_mm256_madd_epi16(
                            _mm256_maddubs_epi16(wa, _mm256_sign_epi8(xv, wv)),
                            ones16,
                        ))
                    };
                    sum += (dot as f32) * (d * xs[g]);
                }
                write_out(y, i * n + j, sum, bval, accumulate);
            }
        }
    }

    /// AVX2 + FMA + F16C `Q8_0` matmul kernel.
    ///
    /// Exact for all `w in [-128, 127]` and `x in [-127, 127]` (or `[-63, 63]`
    /// when `QMAX63` is true; when `act.shifted` is true with `QMAX63`, `x` is
    /// pre-shifted by `+64` into `[1, 127]`, eliminating `vpabsb` and `vpsignb`).
    #[target_feature(enable = "avx2,fma,f16c")]
    pub(super) unsafe fn matmul_q8_0_avx2<const QMAX63: bool>(
        p: &Product<Q8_0Matrix>,
        y: *mut f32,
        cols: Range<usize>,
    ) {
        const _: () = assert!(GROUP == 32);
        let m = p.rows;
        let Range { start: c0, end: c1 } = cols;
        if p.act.shifted {
            #[cfg(target_arch = "x86_64")]
            {
                if QMAX63 {
                    q8_0_panel8_shifted_avx2(p, y, c0, c1);
                } else {
                    super::matmul_q8_0_generic(p, y, cols);
                }
                return;
            }
            #[cfg(target_arch = "x86")]
            {
                q8_0_col1_x86_avx2(p, y, c0, c1);
                return;
            }
        }
        if m <= 2 {
            q8_0_m12_avx2::<QMAX63>(p, y, c0, c1);
            return;
        }
        #[cfg(target_arch = "x86_64")]
        {
            q8_0_panel4_unshifted_avx2::<QMAX63>(p, y, c0, c1);
        }
        #[cfg(target_arch = "x86")]
        {
            q8_0_col1_x86_avx2(p, y, c0, c1);
        }
    }

    /// Generates AVX-VNNI and AVX-512 VNNI kernels (using `vpdpbusd` to fuse
    /// `vpmaddubsw + vpmaddwd` into one instruction at full `qmax = 127`).
    /// `$dpbusd` must be `_mm256_dpbusd_avx_epi32` (VEX) for AVX-VNNI and
    /// `_mm256_dpbusd_epi32` (EVEX) for AVX-512 VNNI; using the EVEX intrinsic
    /// in an AVX-VNNI-only function emits an AVX-512 instruction that faults
    /// with `STATUS_ILLEGAL_INSTRUCTION` on CPUs without AVX-512 (e.g. Intel
    /// 12th–14th gen).
    macro_rules! define_vnni_kernels {
        ($iq4_fn:ident, $q8_fn:ident, $dpbusd:ident, $features:literal) => {
            #[target_feature(enable = $features)]
            pub(super) unsafe fn $iq4_fn(
                p: &Product<Iq4XsMatrix>,
                scales_t: &[f32],
                m_pad: usize,
                y: *mut f32,
                cols: Range<usize>,
            ) {
                let (a, w, bp, m, accumulate) = p.parts();
                let Range { start: c0, end: c1 } = cols;
                const _: () = assert!(GROUP == 32);
                let raw = w.bytes();
                let row_bytes = w.row_bytes;
                let n = w.n;
                let k_blocks = w.k / IQ4_XS_BLOCK_ELEMS;
                let lut = unsafe { _mm_loadu_si128(KVALUES_IQ4NL.as_ptr() as *const __m128i) };
                let mask_0f = _mm_set1_epi8(0x0f);
                let zero = _mm256_setzero_si256();
                let st_ptr = scales_t.as_ptr();

                let bulk_rows = m & !3;
                if bulk_rows > 0 {
                    for j in c0..c1 {
                        let col_ptr = unsafe { raw.as_ptr().add(j * row_bytes) };
                        let bval = if bp.is_null() {
                            0.0
                        } else {
                            unsafe { *bp.add(j) }
                        };
                        let mut i = 0;
                        while i + 8 <= bulk_rows {
                            let xq0 = a.row(i).0.as_ptr();
                            let xq1 = a.row(i + 1).0.as_ptr();
                            let xq2 = a.row(i + 2).0.as_ptr();
                            let xq3 = a.row(i + 3).0.as_ptr();
                            let xq4 = a.row(i + 4).0.as_ptr();
                            let xq5 = a.row(i + 5).0.as_ptr();
                            let xq6 = a.row(i + 6).0.as_ptr();
                            let xq7 = a.row(i + 7).0.as_ptr();
                            let mut acc = _mm256_setzero_ps();

                            for b in 0..k_blocks {
                                let blk = unsafe { col_ptr.add(b * IQ4_XS_BLOCK_BYTES) };
                                let d = f16_scalar(blk);
                                let sh = unsafe { (blk.add(2) as *const u16).read_unaligned() };
                                for ib in 0..8 {
                                    let sl_byte = unsafe { *blk.add(4 + ib / 2) };
                                    let ls = i32::from((sl_byte >> (4 * (ib % 2))) & 0x0f)
                                        | (i32::from((sh >> (2 * ib)) & 3) << 4);
                                    let dl = _mm256_set1_ps(d * (ls - 32) as f32);
                                    let g = b * 8 + ib;
                                    let wv = unpack_iq4xs_subblock(
                                        unsafe { blk.add(8 + ib * 16) },
                                        lut,
                                        mask_0f,
                                    );
                                    let w_abs = _mm256_abs_epi8(wv);
                                    let off = g * 32;

                                    macro_rules! dp {
                                        ($xq:expr) => {
                                            $dpbusd(
                                                zero,
                                                w_abs,
                                                _mm256_sign_epi8(
                                                    unsafe {
                                                        _mm256_loadu_si256(
                                                            $xq.add(off) as *const __m256i
                                                        )
                                                    },
                                                    wv,
                                                ),
                                            )
                                        };
                                    }
                                    let s03 = reduce4_i32(dp!(xq0), dp!(xq1), dp!(xq2), dp!(xq3));
                                    let s47 = reduce4_i32(dp!(xq4), dp!(xq5), dp!(xq6), dp!(xq7));
                                    let dots = _mm256_cvtepi32_ps(_mm256_set_m128i(s47, s03));
                                    let xs8 = unsafe { _mm256_loadu_ps(st_ptr.add(g * m_pad + i)) };
                                    acc = _mm256_fmadd_ps(dots, _mm256_mul_ps(xs8, dl), acc);
                                }
                            }
                            unsafe { store_8_rows(acc, y, i, j, n, bval, accumulate) };
                            i += 8;
                        }
                        if i + 4 <= bulk_rows {
                            let xq0 = a.row(i).0.as_ptr();
                            let xq1 = a.row(i + 1).0.as_ptr();
                            let xq2 = a.row(i + 2).0.as_ptr();
                            let xq3 = a.row(i + 3).0.as_ptr();
                            let mut acc = _mm_setzero_ps();
                            for b in 0..k_blocks {
                                let blk = unsafe { col_ptr.add(b * IQ4_XS_BLOCK_BYTES) };
                                let d = f16_scalar(blk);
                                let sh = unsafe { (blk.add(2) as *const u16).read_unaligned() };
                                for ib in 0..8 {
                                    let sl_byte = unsafe { *blk.add(4 + ib / 2) };
                                    let ls = i32::from((sl_byte >> (4 * (ib % 2))) & 0x0f)
                                        | (i32::from((sh >> (2 * ib)) & 3) << 4);
                                    let dl = _mm_set1_ps(d * (ls - 32) as f32);
                                    let g = b * 8 + ib;
                                    let wv = unpack_iq4xs_subblock(
                                        unsafe { blk.add(8 + ib * 16) },
                                        lut,
                                        mask_0f,
                                    );
                                    let w_abs = _mm256_abs_epi8(wv);
                                    let off = g * 32;
                                    macro_rules! dp {
                                        ($xq:expr) => {
                                            $dpbusd(
                                                zero,
                                                w_abs,
                                                _mm256_sign_epi8(
                                                    unsafe {
                                                        _mm256_loadu_si256(
                                                            $xq.add(off) as *const __m256i
                                                        )
                                                    },
                                                    wv,
                                                ),
                                            )
                                        };
                                    }
                                    let s03 = reduce4_i32(dp!(xq0), dp!(xq1), dp!(xq2), dp!(xq3));
                                    let xs4 = unsafe { _mm_loadu_ps(st_ptr.add(g * m_pad + i)) };
                                    acc = _mm_fmadd_ps(
                                        _mm_cvtepi32_ps(s03),
                                        _mm_mul_ps(xs4, dl),
                                        acc,
                                    );
                                }
                            }
                            unsafe { store_4_rows(acc, y, i, j, n, bval, accumulate) };
                        }
                    }
                }

                let rem = m - bulk_rows;
                if rem > 0 {
                    let mut j = c0;
                    while j + 8 <= c1 {
                        let cp0 = unsafe { raw.as_ptr().add(j * row_bytes) };
                        let cp1 = unsafe { cp0.add(row_bytes) };
                        let cp2 = unsafe { cp1.add(row_bytes) };
                        let cp3 = unsafe { cp2.add(row_bytes) };
                        let cp4 = unsafe { cp3.add(row_bytes) };
                        let cp5 = unsafe { cp4.add(row_bytes) };
                        let cp6 = unsafe { cp5.add(row_bytes) };
                        let cp7 = unsafe { cp6.add(row_bytes) };
                        let mut acc0 = _mm256_setzero_ps();
                        let mut acc1 = _mm256_setzero_ps();
                        let mut acc2 = _mm256_setzero_ps();
                        let (xq0, xs0) = a.row(bulk_rows);
                        let (xq1, xs1) = if rem >= 2 {
                            a.row(bulk_rows + 1)
                        } else {
                            (xq0, xs0)
                        };
                        let (xq2, xs2) = if rem >= 3 {
                            a.row(bulk_rows + 2)
                        } else {
                            (xq0, xs0)
                        };
                        for b in 0..k_blocks {
                            let boff = b * IQ4_XS_BLOCK_BYTES;
                            let b0 = unsafe { cp0.add(boff) };
                            let b1 = unsafe { cp1.add(boff) };
                            let b2 = unsafe { cp2.add(boff) };
                            let b3 = unsafe { cp3.add(boff) };
                            let b4 = unsafe { cp4.add(boff) };
                            let b5 = unsafe { cp5.add(boff) };
                            let b6 = unsafe { cp6.add(boff) };
                            let b7 = unsafe { cp7.add(boff) };
                            let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                            let sh0 = unsafe { (b0.add(2) as *const u16).read_unaligned() };
                            let sh1 = unsafe { (b1.add(2) as *const u16).read_unaligned() };
                            let sh2 = unsafe { (b2.add(2) as *const u16).read_unaligned() };
                            let sh3 = unsafe { (b3.add(2) as *const u16).read_unaligned() };
                            let sh4 = unsafe { (b4.add(2) as *const u16).read_unaligned() };
                            let sh5 = unsafe { (b5.add(2) as *const u16).read_unaligned() };
                            let sh6 = unsafe { (b6.add(2) as *const u16).read_unaligned() };
                            let sh7 = unsafe { (b7.add(2) as *const u16).read_unaligned() };
                            for ib in 0..8 {
                                let g = b * 8 + ib;
                                let sl_off = 4 + ib / 2;
                                let sl_sh = 4 * (ib % 2);
                                let sh_sh = 2 * ib;
                                let qoff = 8 + ib * 16;
                                macro_rules! col_ls {
                                    ($blk:expr, $sh:expr) => {
                                        (i32::from((unsafe { *$blk.add(sl_off) } >> sl_sh) & 0x0f)
                                            | (i32::from(($sh >> sh_sh) & 3) << 4))
                                            - 32
                                    };
                                }
                                let ls8 = _mm256_setr_epi32(
                                    col_ls!(b0, sh0),
                                    col_ls!(b1, sh1),
                                    col_ls!(b2, sh2),
                                    col_ls!(b3, sh3),
                                    col_ls!(b4, sh4),
                                    col_ls!(b5, sh5),
                                    col_ls!(b6, sh6),
                                    col_ls!(b7, sh7),
                                );
                                macro_rules! accum_row {
                                    ($acc:expr, $xq:expr, $xs:expr) => {{
                                        let xv = unsafe {
                                            _mm256_loadu_si256(
                                                $xq.as_ptr().add(g * 32) as *const __m256i
                                            )
                                        };
                                        macro_rules! col_dp {
                                            ($blk:expr) => {{
                                                let wv = unpack_iq4xs_subblock(
                                                    unsafe { $blk.add(qoff) },
                                                    lut,
                                                    mask_0f,
                                                );
                                                $dpbusd(
                                                    zero,
                                                    _mm256_abs_epi8(wv),
                                                    _mm256_sign_epi8(xv, wv),
                                                )
                                            }};
                                        }
                                        let s03 = reduce4_i32(
                                            col_dp!(b0),
                                            col_dp!(b1),
                                            col_dp!(b2),
                                            col_dp!(b3),
                                        );
                                        let s47 = reduce4_i32(
                                            col_dp!(b4),
                                            col_dp!(b5),
                                            col_dp!(b6),
                                            col_dp!(b7),
                                        );
                                        let dots = _mm256_cvtepi32_ps(_mm256_mullo_epi32(
                                            _mm256_set_m128i(s47, s03),
                                            ls8,
                                        ));
                                        $acc = _mm256_fmadd_ps(
                                            dots,
                                            _mm256_mul_ps(d8, _mm256_set1_ps($xs[g])),
                                            $acc,
                                        );
                                    }};
                                }
                                if rem == 1 {
                                    accum_row!(acc0, xq0, xs0);
                                } else if rem == 2 {
                                    accum_row!(acc0, xq0, xs0);
                                    accum_row!(acc1, xq1, xs1);
                                } else {
                                    accum_row!(acc0, xq0, xs0);
                                    accum_row!(acc1, xq1, xs1);
                                    accum_row!(acc2, xq2, xs2);
                                }
                            }
                        }
                        store_8_cols(acc0, bp, y, bulk_rows, j, n, accumulate);
                        if rem >= 2 {
                            store_8_cols(acc1, bp, y, bulk_rows + 1, j, n, accumulate);
                        }
                        if rem >= 3 {
                            store_8_cols(acc2, bp, y, bulk_rows + 2, j, n, accumulate);
                        }
                        j += 8;
                    }
                    while j < c1 {
                        let col_ptr = unsafe { raw.as_ptr().add(j * row_bytes) };
                        let bval = if bp.is_null() {
                            0.0
                        } else {
                            unsafe { *bp.add(j) }
                        };
                        let (xq0, xs0) = a.row(bulk_rows);
                        let (xq1, xs1) = if rem >= 2 {
                            a.row(bulk_rows + 1)
                        } else {
                            (xq0, xs0)
                        };
                        let (xq2, xs2) = if rem >= 3 {
                            a.row(bulk_rows + 2)
                        } else {
                            (xq0, xs0)
                        };
                        let mut acc0 = _mm256_setzero_ps();
                        let mut acc1 = _mm256_setzero_ps();
                        let mut acc2 = _mm256_setzero_ps();
                        for b in 0..k_blocks {
                            let blk = unsafe { col_ptr.add(b * IQ4_XS_BLOCK_BYTES) };
                            let d = f16_scalar(blk);
                            let sh = unsafe { (blk.add(2) as *const u16).read_unaligned() };
                            for ib in 0..8 {
                                let sl_byte = unsafe { *blk.add(4 + ib / 2) };
                                let ls = i32::from((sl_byte >> (4 * (ib % 2))) & 0x0f)
                                    | (i32::from((sh >> (2 * ib)) & 3) << 4);
                                let dl = d * (ls - 32) as f32;
                                let g = b * 8 + ib;
                                let wv = unpack_iq4xs_subblock(
                                    unsafe { blk.add(8 + ib * 16) },
                                    lut,
                                    mask_0f,
                                );
                                let wa = _mm256_abs_epi8(wv);
                                macro_rules! accum_s {
                                    ($acc:expr, $xq:expr, $xs:expr) => {{
                                        let xv = unsafe {
                                            _mm256_loadu_si256(
                                                $xq.as_ptr().add(g * 32) as *const __m256i
                                            )
                                        };
                                        let p = $dpbusd(zero, wa, _mm256_sign_epi8(xv, wv));
                                        $acc = _mm256_fmadd_ps(
                                            _mm256_cvtepi32_ps(p),
                                            _mm256_set1_ps(dl * $xs[g]),
                                            $acc,
                                        );
                                    }};
                                }
                                accum_s!(acc0, xq0, xs0);
                                if rem >= 2 {
                                    accum_s!(acc1, xq1, xs1);
                                }
                                if rem >= 3 {
                                    accum_s!(acc2, xq2, xs2);
                                }
                            }
                        }
                        unsafe {
                            write_out(y, bulk_rows * n + j, hsum256_ps(acc0), bval, accumulate);
                            if rem >= 2 {
                                write_out(
                                    y,
                                    (bulk_rows + 1) * n + j,
                                    hsum256_ps(acc1),
                                    bval,
                                    accumulate,
                                );
                            }
                            if rem >= 3 {
                                write_out(
                                    y,
                                    (bulk_rows + 2) * n + j,
                                    hsum256_ps(acc2),
                                    bval,
                                    accumulate,
                                );
                            }
                        }
                        j += 1;
                    }
                }
            }

            #[target_feature(enable = $features)]
            pub(super) unsafe fn $q8_fn(p: &Product<Q8_0Matrix>, y: *mut f32, cols: Range<usize>) {
                const CHUNK_ROWS: usize = 64;
                #[repr(align(32))]
                struct Carry8([[f32; 8]; CHUNK_ROWS]);
                #[repr(align(32))]
                struct Carry1([f32; CHUNK_ROWS]);

                let (a, w, bp, m, accumulate) = p.parts();
                let Range { start: c0, end: c1 } = cols;
                const _: () = assert!(GROUP == 32);
                let raw = w.bytes();
                let rb = w.row_bytes;
                let n = w.n;
                let k_groups = w.k / Q8_0_BLOCK_ELEMS;
                let stride = a.k_pad;
                let groups = a.groups;
                let xq_base = a.q.as_ptr();
                let xs_base = a.scales.as_ptr();
                let zero = _mm256_setzero_si256();
                let ones16 = _mm256_set1_epi16(1);
                let v1 = _mm256_set1_epi8(1);
                let shifted = a.shifted;
                let sign_flip = if shifted {
                    zero
                } else {
                    _mm256_set1_epi8(-128i8)
                };

                let mut j = c0;
                if m == 1 {
                    while j + 8 <= c1 {
                        let cp0 = unsafe { raw.as_ptr().add(j * rb) };
                        let mut acc = _mm256_setzero_ps();
                        for g in 0..k_groups {
                            let boff = g * Q8_0_BLOCK_BYTES;
                            let b0 = unsafe { cp0.add(boff) };
                            let b1 = unsafe { b0.add(rb) };
                            let b2 = unsafe { b1.add(rb) };
                            let b3 = unsafe { b2.add(rb) };
                            let b4 = unsafe { b3.add(rb) };
                            let b5 = unsafe { b4.add(rb) };
                            let b6 = unsafe { b5.add(rb) };
                            let b7 = unsafe { b6.add(rb) };
                            let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                            let xv = _mm256_xor_si256(
                                unsafe {
                                    _mm256_loadu_si256(xq_base.add(g * 32) as *const __m256i)
                                },
                                sign_flip,
                            );
                            macro_rules! col_pair {
                                ($blk:expr) => {{
                                    let wv = unsafe {
                                        _mm256_loadu_si256($blk.add(2) as *const __m256i)
                                    };
                                    (
                                        $dpbusd(zero, xv, wv),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, wv), ones16),
                                    )
                                }};
                            }
                            let (q0, wb0) = col_pair!(b0);
                            let (q1, wb1) = col_pair!(b1);
                            let (q2, wb2) = col_pair!(b2);
                            let (q3, wb3) = col_pair!(b3);
                            let (q4, wb4) = col_pair!(b4);
                            let (q5, wb5) = col_pair!(b5);
                            let (q6, wb6) = col_pair!(b6);
                            let (q7, wb7) = col_pair!(b7);
                            let dots = combine8_halves(
                                reduce4_i32_half(q0, q1, q2, q3),
                                reduce4_i32_half(q4, q5, q6, q7),
                            );
                            let wsum = combine8_halves(
                                reduce4_i32_half(wb0, wb1, wb2, wb3),
                                reduce4_i32_half(wb4, wb5, wb6, wb7),
                            );
                            let wbias = if shifted {
                                _mm256_slli_epi32::<6>(wsum)
                            } else {
                                _mm256_slli_epi32::<7>(wsum)
                            };
                            let xs = _mm256_set1_ps(unsafe { *xs_base.add(g) });
                            acc = _mm256_fmadd_ps(
                                _mm256_cvtepi32_ps(_mm256_sub_epi32(dots, wbias)),
                                _mm256_mul_ps(d8, xs),
                                acc,
                            );
                        }
                        store_8_cols(acc, bp, y, 0, j, n, accumulate);
                        j += 8;
                    }
                } else if m == 2 {
                    while j + 8 <= c1 {
                        let cp0 = unsafe { raw.as_ptr().add(j * rb) };
                        let mut acc0 = _mm256_setzero_ps();
                        let mut acc1 = _mm256_setzero_ps();
                        for g in 0..k_groups {
                            let boff = g * Q8_0_BLOCK_BYTES;
                            let b0 = unsafe { cp0.add(boff) };
                            let b1 = unsafe { b0.add(rb) };
                            let b2 = unsafe { b1.add(rb) };
                            let b3 = unsafe { b2.add(rb) };
                            let b4 = unsafe { b3.add(rb) };
                            let b5 = unsafe { b4.add(rb) };
                            let b6 = unsafe { b5.add(rb) };
                            let b7 = unsafe { b6.add(rb) };
                            let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                            let xv0 = _mm256_xor_si256(
                                unsafe {
                                    _mm256_loadu_si256(xq_base.add(g * 32) as *const __m256i)
                                },
                                sign_flip,
                            );
                            let xv1 = _mm256_xor_si256(
                                unsafe {
                                    _mm256_loadu_si256(
                                        xq_base.add(stride + g * 32) as *const __m256i
                                    )
                                },
                                sign_flip,
                            );
                            macro_rules! col_tri {
                                ($blk:expr) => {{
                                    let wv = unsafe {
                                        _mm256_loadu_si256($blk.add(2) as *const __m256i)
                                    };
                                    (
                                        $dpbusd(zero, xv0, wv),
                                        $dpbusd(zero, xv1, wv),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, wv), ones16),
                                    )
                                }};
                            }
                            let (q00, q10, wb0) = col_tri!(b0);
                            let (q01, q11, wb1) = col_tri!(b1);
                            let (q02, q12, wb2) = col_tri!(b2);
                            let (q03, q13, wb3) = col_tri!(b3);
                            let (q04, q14, wb4) = col_tri!(b4);
                            let (q05, q15, wb5) = col_tri!(b5);
                            let (q06, q16, wb6) = col_tri!(b6);
                            let (q07, q17, wb7) = col_tri!(b7);
                            let wsum = combine8_halves(
                                reduce4_i32_half(wb0, wb1, wb2, wb3),
                                reduce4_i32_half(wb4, wb5, wb6, wb7),
                            );
                            let wbias = if shifted {
                                _mm256_slli_epi32::<6>(wsum)
                            } else {
                                _mm256_slli_epi32::<7>(wsum)
                            };
                            let dots0 = combine8_halves(
                                reduce4_i32_half(q00, q01, q02, q03),
                                reduce4_i32_half(q04, q05, q06, q07),
                            );
                            let dots1 = combine8_halves(
                                reduce4_i32_half(q10, q11, q12, q13),
                                reduce4_i32_half(q14, q15, q16, q17),
                            );
                            let xs0 = _mm256_set1_ps(unsafe { *xs_base.add(g) });
                            let xs1 = _mm256_set1_ps(unsafe { *xs_base.add(groups + g) });
                            acc0 = _mm256_fmadd_ps(
                                _mm256_cvtepi32_ps(_mm256_sub_epi32(dots0, wbias)),
                                _mm256_mul_ps(d8, xs0),
                                acc0,
                            );
                            acc1 = _mm256_fmadd_ps(
                                _mm256_cvtepi32_ps(_mm256_sub_epi32(dots1, wbias)),
                                _mm256_mul_ps(d8, xs1),
                                acc1,
                            );
                        }
                        store_8_cols(acc0, bp, y, 0, j, n, accumulate);
                        store_8_cols(acc1, bp, y, 1, j, n, accumulate);
                        j += 8;
                    }
                } else {
                    let mut carry = Carry8([[0.0f32; 8]; CHUNK_ROWS]);
                    while j + 8 <= c1 {
                        let cp0 = unsafe { raw.as_ptr().add(j * rb) };
                        let mut row0 = 0;
                        while row0 < m {
                            let chunk_rows = (m - row0).min(CHUNK_ROWS);
                            if row0 > 0 || j > c0 {
                                carry.0[..chunk_rows].fill([0.0; 8]);
                            }
                            for g in 0..k_groups {
                                let boff = g * Q8_0_BLOCK_BYTES;
                                let b0 = unsafe { cp0.add(boff) };
                                let b1 = unsafe { b0.add(rb) };
                                let b2 = unsafe { b1.add(rb) };
                                let b3 = unsafe { b2.add(rb) };
                                let b4 = unsafe { b3.add(rb) };
                                let b5 = unsafe { b4.add(rb) };
                                let b6 = unsafe { b5.add(rb) };
                                let b7 = unsafe { b6.add(rb) };
                                let d8 = f16_x8(b0, b1, b2, b3, b4, b5, b6, b7);
                                let w0 = unsafe { _mm256_loadu_si256(b0.add(2) as *const __m256i) };
                                let w1 = unsafe { _mm256_loadu_si256(b1.add(2) as *const __m256i) };
                                let w2 = unsafe { _mm256_loadu_si256(b2.add(2) as *const __m256i) };
                                let w3 = unsafe { _mm256_loadu_si256(b3.add(2) as *const __m256i) };
                                let w4 = unsafe { _mm256_loadu_si256(b4.add(2) as *const __m256i) };
                                let w5 = unsafe { _mm256_loadu_si256(b5.add(2) as *const __m256i) };
                                let w6 = unsafe { _mm256_loadu_si256(b6.add(2) as *const __m256i) };
                                let w7 = unsafe { _mm256_loadu_si256(b7.add(2) as *const __m256i) };
                                let wsum = combine8_halves(
                                    reduce4_i32_half(
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w0), ones16),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w1), ones16),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w2), ones16),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w3), ones16),
                                    ),
                                    reduce4_i32_half(
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w4), ones16),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w5), ones16),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w6), ones16),
                                        _mm256_madd_epi16(_mm256_maddubs_epi16(v1, w7), ones16),
                                    ),
                                );
                                let wbias = if shifted {
                                    _mm256_slli_epi32::<6>(wsum)
                                } else {
                                    _mm256_slli_epi32::<7>(wsum)
                                };
                                let xq_g = unsafe { xq_base.add(row0 * stride + g * 32) };
                                let xs_g = unsafe { xs_base.add(row0 * groups + g) };
                                for r in 0..chunk_rows {
                                    let xv = _mm256_xor_si256(
                                        unsafe {
                                            _mm256_loadu_si256(
                                                xq_g.add(r * stride) as *const __m256i
                                            )
                                        },
                                        sign_flip,
                                    );
                                    let q0 = $dpbusd(zero, xv, w0);
                                    let q1 = $dpbusd(zero, xv, w1);
                                    let q2 = $dpbusd(zero, xv, w2);
                                    let q3 = $dpbusd(zero, xv, w3);
                                    let q4 = $dpbusd(zero, xv, w4);
                                    let q5 = $dpbusd(zero, xv, w5);
                                    let q6 = $dpbusd(zero, xv, w6);
                                    let q7 = $dpbusd(zero, xv, w7);
                                    let dots = _mm256_sub_epi32(
                                        combine8_halves(
                                            reduce4_i32_half(q0, q1, q2, q3),
                                            reduce4_i32_half(q4, q5, q6, q7),
                                        ),
                                        wbias,
                                    );
                                    let xs = _mm256_set1_ps(unsafe { *xs_g.add(r * groups) });
                                    let cp = unsafe { carry.0.as_mut_ptr().add(r) as *mut f32 };
                                    unsafe {
                                        _mm256_store_ps(
                                            cp,
                                            _mm256_fmadd_ps(
                                                _mm256_cvtepi32_ps(dots),
                                                _mm256_mul_ps(d8, xs),
                                                _mm256_load_ps(cp),
                                            ),
                                        );
                                    }
                                }
                            }
                            for r in 0..chunk_rows {
                                store_8_cols(
                                    unsafe {
                                        _mm256_load_ps(carry.0.as_ptr().add(r) as *const f32)
                                    },
                                    bp,
                                    y,
                                    row0 + r,
                                    j,
                                    n,
                                    accumulate,
                                );
                            }
                            row0 += chunk_rows;
                        }
                        j += 8;
                    }
                }
                if j < c1 {
                    let mut carry1 = Carry1([0.0f32; CHUNK_ROWS]);
                    while j < c1 {
                        let col_ptr = unsafe { raw.as_ptr().add(j * rb) };
                        let bval = if bp.is_null() {
                            0.0
                        } else {
                            unsafe { *bp.add(j) }
                        };
                        let mut row0 = 0;
                        while row0 < m {
                            let chunk_rows = (m - row0).min(CHUNK_ROWS);
                            carry1.0[..chunk_rows].fill(0.0);
                            for g in 0..k_groups {
                                let blk = unsafe { col_ptr.add(g * Q8_0_BLOCK_BYTES) };
                                let d = f16_scalar(blk);
                                let wv =
                                    unsafe { _mm256_loadu_si256(blk.add(2) as *const __m256i) };
                                let wsum = hsum_i32_256(_mm256_madd_epi16(
                                    _mm256_maddubs_epi16(v1, wv),
                                    ones16,
                                ));
                                let wbias = wsum << if shifted { 6 } else { 7 };
                                let xq_g = unsafe { xq_base.add(row0 * stride + g * 32) };
                                let xs_g = unsafe { xs_base.add(row0 * groups + g) };
                                for (r, slot) in carry1.0.iter_mut().enumerate().take(chunk_rows) {
                                    let xv = _mm256_xor_si256(
                                        unsafe {
                                            _mm256_loadu_si256(
                                                xq_g.add(r * stride) as *const __m256i
                                            )
                                        },
                                        sign_flip,
                                    );
                                    let dot = hsum_i32_256($dpbusd(zero, xv, wv)) - wbias;
                                    *slot += (dot as f32) * (d * unsafe { *xs_g.add(r * groups) });
                                }
                            }
                            for (r, &val) in carry1.0.iter().enumerate().take(chunk_rows) {
                                unsafe {
                                    write_out(y, (row0 + r) * n + j, val, bval, accumulate);
                                }
                            }
                            row0 += chunk_rows;
                        }
                        j += 1;
                    }
                }
            }
        };
    }

    define_vnni_kernels!(
        matmul_iq4xs_avxvnni,
        matmul_q8_0_avxvnni,
        _mm256_dpbusd_avx_epi32,
        "avx2,fma,f16c,avxvnni"
    );

    #[cfg(target_arch = "x86_64")]
    define_vnni_kernels!(
        matmul_iq4xs_avx512vnni,
        matmul_q8_0_avx512vnni,
        _mm256_dpbusd_epi32,
        "avx2,fma,f16c,avx512f,avx512bw,avx512vl,avx512vnni"
    );
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
use x86_simd::{matmul_iq4xs_avx2, matmul_iq4xs_avxvnni, matmul_q8_0_avx2, matmul_q8_0_avxvnni};
#[cfg(target_arch = "x86_64")]
use x86_simd::{matmul_iq4xs_avx512vnni, matmul_q8_0_avx512vnni};

/// ARM64 NEON + dotprod `IQ4_XS` matmul kernel.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon,dotprod")]
unsafe fn matmul_iq4xs_dotprod(p: &Product<Iq4XsMatrix>, y: *mut f32, cols: Range<usize>) {
    let (a, w, bp, m, accumulate) = p.parts();
    let Range { start: c0, end: c1 } = cols;
    use std::arch::aarch64::*;
    const _: () = assert!(GROUP == 32);
    let raw = w.bytes();
    let row_bytes = w.row_bytes;
    let n = w.n;
    let lut = unsafe { vld1q_s8(KVALUES_IQ4NL.as_ptr()) };
    let mask_0f = vdupq_n_u8(0x0f);
    let zero_i32 = vdupq_n_s32(0);

    for j in c0..c1 {
        let col_raw = &raw[j * row_bytes..(j + 1) * row_bytes];
        let bval = if bp.is_null() {
            0.0
        } else {
            unsafe { *bp.add(j) }
        };
        let mut i = 0;
        while i + 4 <= m {
            let (xq0, xs0) = a.row(i);
            let (xq1, xs1) = a.row(i + 1);
            let (xq2, xs2) = a.row(i + 2);
            let (xq3, xs3) = a.row(i + 3);
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            let mut acc2 = vdupq_n_f32(0.0);
            let mut acc3 = vdupq_n_f32(0.0);
            for (b, block) in col_raw
                .as_chunks::<IQ4_XS_BLOCK_BYTES>()
                .0
                .iter()
                .enumerate()
            {
                let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let scales_h = u16::from_le_bytes([block[2], block[3]]);
                let scales_l = &block[4..8];
                let qs = &block[8..136];
                for ib in 0..8 {
                    let ls = i32::from((scales_l[ib / 2] >> (4 * (ib % 2))) & 0x0f)
                        | (i32::from((scales_h >> (2 * ib)) & 3) << 4);
                    let g = b * 8 + ib;
                    let dl = d * (ls - 32) as f32;
                    let q_raw = unsafe { vld1q_u8(qs.as_ptr().add(ib * 16)) };
                    let w_lo = vqtbl1q_s8(lut, vandq_u8(q_raw, mask_0f));
                    let w_hi = vqtbl1q_s8(lut, vshrq_n_u8::<4>(q_raw));
                    macro_rules! acc_row {
                        ($acc:expr, $xq:expr, $xs:expr) => {{
                            let x_lo = unsafe { vld1q_s8($xq.as_ptr().add(g * 32)) };
                            let x_hi = unsafe { vld1q_s8($xq.as_ptr().add(g * 32 + 16)) };
                            let dot = vdotq_s32(vdotq_s32(zero_i32, x_lo, w_lo), x_hi, w_hi);
                            $acc = vfmaq_f32($acc, vcvtq_f32_s32(dot), vdupq_n_f32(dl * $xs[g]));
                        }};
                    }
                    acc_row!(acc0, xq0, xs0);
                    acc_row!(acc1, xq1, xs1);
                    acc_row!(acc2, xq2, xs2);
                    acc_row!(acc3, xq3, xs3);
                }
            }
            unsafe {
                write_out(y, i * n + j, vaddvq_f32(acc0), bval, accumulate);
                write_out(y, (i + 1) * n + j, vaddvq_f32(acc1), bval, accumulate);
                write_out(y, (i + 2) * n + j, vaddvq_f32(acc2), bval, accumulate);
                write_out(y, (i + 3) * n + j, vaddvq_f32(acc3), bval, accumulate);
            }
            i += 4;
        }
        while i + 2 <= m {
            let (xq0, xs0) = a.row(i);
            let (xq1, xs1) = a.row(i + 1);
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            for (b, block) in col_raw
                .as_chunks::<IQ4_XS_BLOCK_BYTES>()
                .0
                .iter()
                .enumerate()
            {
                let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let scales_h = u16::from_le_bytes([block[2], block[3]]);
                let scales_l = &block[4..8];
                let qs = &block[8..136];
                for ib in 0..8 {
                    let ls = i32::from((scales_l[ib / 2] >> (4 * (ib % 2))) & 0x0f)
                        | (i32::from((scales_h >> (2 * ib)) & 3) << 4);
                    let g = b * 8 + ib;
                    let dl = d * (ls - 32) as f32;
                    let q_raw = unsafe { vld1q_u8(qs.as_ptr().add(ib * 16)) };
                    let w_lo = vqtbl1q_s8(lut, vandq_u8(q_raw, mask_0f));
                    let w_hi = vqtbl1q_s8(lut, vshrq_n_u8::<4>(q_raw));
                    macro_rules! acc_row {
                        ($acc:expr, $xq:expr, $xs:expr) => {{
                            let x_lo = unsafe { vld1q_s8($xq.as_ptr().add(g * 32)) };
                            let x_hi = unsafe { vld1q_s8($xq.as_ptr().add(g * 32 + 16)) };
                            let dot = vdotq_s32(vdotq_s32(zero_i32, x_lo, w_lo), x_hi, w_hi);
                            $acc = vfmaq_f32($acc, vcvtq_f32_s32(dot), vdupq_n_f32(dl * $xs[g]));
                        }};
                    }
                    acc_row!(acc0, xq0, xs0);
                    acc_row!(acc1, xq1, xs1);
                }
            }
            unsafe {
                write_out(y, i * n + j, vaddvq_f32(acc0), bval, accumulate);
                write_out(y, (i + 1) * n + j, vaddvq_f32(acc1), bval, accumulate);
            }
            i += 2;
        }
        if i < m {
            let (xq, xs) = a.row(i);
            let mut acc = vdupq_n_f32(0.0);
            for (b, block) in col_raw
                .as_chunks::<IQ4_XS_BLOCK_BYTES>()
                .0
                .iter()
                .enumerate()
            {
                let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let scales_h = u16::from_le_bytes([block[2], block[3]]);
                let scales_l = &block[4..8];
                let qs = &block[8..136];
                for ib in 0..8 {
                    let ls = i32::from((scales_l[ib / 2] >> (4 * (ib % 2))) & 0x0f)
                        | (i32::from((scales_h >> (2 * ib)) & 3) << 4);
                    let g = b * 8 + ib;
                    let scale = vdupq_n_f32(d * (ls - 32) as f32 * xs[g]);
                    let q_raw = unsafe { vld1q_u8(qs.as_ptr().add(ib * 16)) };
                    let w_lo = vqtbl1q_s8(lut, vandq_u8(q_raw, mask_0f));
                    let w_hi = vqtbl1q_s8(lut, vshrq_n_u8::<4>(q_raw));
                    let x_lo = unsafe { vld1q_s8(xq.as_ptr().add(g * 32)) };
                    let x_hi = unsafe { vld1q_s8(xq.as_ptr().add(g * 32 + 16)) };
                    let dot = vdotq_s32(vdotq_s32(zero_i32, x_lo, w_lo), x_hi, w_hi);
                    acc = vfmaq_f32(acc, vcvtq_f32_s32(dot), scale);
                }
            }
            unsafe { write_out(y, i * n + j, vaddvq_f32(acc), bval, accumulate) };
        }
    }
}

/// ARM64 NEON + dotprod `Q8_0` matmul kernel (4-column tiled across row chunks
/// so each activation load is reused 4x and outputs are stored contiguously).
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon,dotprod")]
unsafe fn matmul_q8_0_dotprod(p: &Product<Q8_0Matrix>, y: *mut f32, cols: Range<usize>) {
    const CHUNK_ROWS: usize = 64;
    let (a, w, bp, m, accumulate) = p.parts();
    let Range { start: c0, end: c1 } = cols;
    use std::arch::aarch64::*;
    const _: () = assert!(GROUP == 32);
    let raw = w.bytes();
    let rb = w.row_bytes;
    let n = w.n;
    let k_groups = w.k / Q8_0_BLOCK_ELEMS;
    let stride = a.k_pad;
    let groups = a.groups;
    let xq_base = a.q.as_ptr();
    let xs_base = a.scales.as_ptr();
    let zero_i32 = vdupq_n_s32(0);
    let shifted = a.shifted;
    let mut carry4 = [[0.0f32; 4]; CHUNK_ROWS];
    let mut carry1 = [0.0f32; CHUNK_ROWS];

    let mut j = c0;
    while j + 4 <= c1 {
        let cp0 = unsafe { raw.as_ptr().add(j * rb) };
        let bval = if bp.is_null() {
            vdupq_n_f32(0.0)
        } else {
            unsafe { vld1q_f32(bp.add(j)) }
        };
        let mut row0 = 0;
        while row0 < m {
            let chunk_rows = (m - row0).min(CHUNK_ROWS);
            carry4[..chunk_rows].fill([0.0; 4]);
            for g in 0..k_groups {
                let boff = g * Q8_0_BLOCK_BYTES;
                let b0 = unsafe { cp0.add(boff) };
                let b1 = unsafe { b0.add(rb) };
                let b2 = unsafe { b1.add(rb) };
                let b3 = unsafe { b2.add(rb) };
                let d_arr = [
                    f16_to_f32(unsafe { (b0 as *const u16).read_unaligned() }),
                    f16_to_f32(unsafe { (b1 as *const u16).read_unaligned() }),
                    f16_to_f32(unsafe { (b2 as *const u16).read_unaligned() }),
                    f16_to_f32(unsafe { (b3 as *const u16).read_unaligned() }),
                ];
                let d4 = unsafe { vld1q_f32(d_arr.as_ptr()) };
                let w0_lo = unsafe { vld1q_s8(b0.add(2) as *const i8) };
                let w0_hi = unsafe { vld1q_s8(b0.add(18) as *const i8) };
                let w1_lo = unsafe { vld1q_s8(b1.add(2) as *const i8) };
                let w1_hi = unsafe { vld1q_s8(b1.add(18) as *const i8) };
                let w2_lo = unsafe { vld1q_s8(b2.add(2) as *const i8) };
                let w2_hi = unsafe { vld1q_s8(b2.add(18) as *const i8) };
                let w3_lo = unsafe { vld1q_s8(b3.add(2) as *const i8) };
                let w3_hi = unsafe { vld1q_s8(b3.add(18) as *const i8) };
                let wbias = if shifted {
                    let s0 = (i32::from(vaddlvq_s8(w0_lo)) + i32::from(vaddlvq_s8(w0_hi))) << 6;
                    let s1 = (i32::from(vaddlvq_s8(w1_lo)) + i32::from(vaddlvq_s8(w1_hi))) << 6;
                    let s2 = (i32::from(vaddlvq_s8(w2_lo)) + i32::from(vaddlvq_s8(w2_hi))) << 6;
                    let s3 = (i32::from(vaddlvq_s8(w3_lo)) + i32::from(vaddlvq_s8(w3_hi))) << 6;
                    let arr = [s0, s1, s2, s3];
                    unsafe { vld1q_s32(arr.as_ptr()) }
                } else {
                    zero_i32
                };
                let xq_g = unsafe { xq_base.add(row0 * stride + g * 32) };
                let xs_g = unsafe { xs_base.add(row0 * groups + g) };
                for (r, slot) in carry4.iter_mut().enumerate().take(chunk_rows) {
                    let x_lo = unsafe { vld1q_s8(xq_g.add(r * stride)) };
                    let x_hi = unsafe { vld1q_s8(xq_g.add(r * stride + 16)) };
                    let d0 = vaddvq_s32(vdotq_s32(vdotq_s32(zero_i32, x_lo, w0_lo), x_hi, w0_hi));
                    let d1 = vaddvq_s32(vdotq_s32(vdotq_s32(zero_i32, x_lo, w1_lo), x_hi, w1_hi));
                    let d2 = vaddvq_s32(vdotq_s32(vdotq_s32(zero_i32, x_lo, w2_lo), x_hi, w2_hi));
                    let d3 = vaddvq_s32(vdotq_s32(vdotq_s32(zero_i32, x_lo, w3_lo), x_hi, w3_hi));
                    let dots_arr = [d0, d1, d2, d3];
                    let dots = vsubq_s32(unsafe { vld1q_s32(dots_arr.as_ptr()) }, wbias);
                    let xs = vdupq_n_f32(unsafe { *xs_g.add(r * groups) });
                    let cp = slot.as_mut_ptr();
                    let acc = vfmaq_f32(
                        unsafe { vld1q_f32(cp) },
                        vcvtq_f32_s32(dots),
                        vmulq_f32(d4, xs),
                    );
                    unsafe { vst1q_f32(cp, acc) };
                }
            }
            for (r, slot) in carry4.iter().enumerate().take(chunk_rows) {
                let yp = unsafe { y.add((row0 + r) * n + j) };
                let mut acc = vaddq_f32(unsafe { vld1q_f32(slot.as_ptr()) }, bval);
                if accumulate {
                    acc = vaddq_f32(unsafe { vld1q_f32(yp) }, acc);
                }
                unsafe { vst1q_f32(yp, acc) };
            }
            row0 += chunk_rows;
        }
        j += 4;
    }
    while j < c1 {
        let col_ptr = unsafe { raw.as_ptr().add(j * rb) };
        let bval = if bp.is_null() {
            0.0
        } else {
            unsafe { *bp.add(j) }
        };
        let mut row0 = 0;
        while row0 < m {
            let chunk_rows = (m - row0).min(CHUNK_ROWS);
            carry1[..chunk_rows].fill(0.0);
            for g in 0..k_groups {
                let blk = unsafe { col_ptr.add(g * Q8_0_BLOCK_BYTES) };
                let d = f16_to_f32(unsafe { (blk as *const u16).read_unaligned() });
                let w_lo = unsafe { vld1q_s8(blk.add(2) as *const i8) };
                let w_hi = unsafe { vld1q_s8(blk.add(18) as *const i8) };
                let wbias = if shifted {
                    (i32::from(vaddlvq_s8(w_lo)) + i32::from(vaddlvq_s8(w_hi))) << 6
                } else {
                    0
                };
                let xq_g = unsafe { xq_base.add(row0 * stride + g * 32) };
                let xs_g = unsafe { xs_base.add(row0 * groups + g) };
                for (r, slot) in carry1.iter_mut().enumerate().take(chunk_rows) {
                    let x_lo = unsafe { vld1q_s8(xq_g.add(r * stride)) };
                    let x_hi = unsafe { vld1q_s8(xq_g.add(r * stride + 16)) };
                    let dot =
                        vaddvq_s32(vdotq_s32(vdotq_s32(zero_i32, x_lo, w_lo), x_hi, w_hi)) - wbias;
                    *slot += (dot as f32) * (d * unsafe { *xs_g.add(r * groups) });
                }
            }
            for (r, &val) in carry1.iter().enumerate().take(chunk_rows) {
                unsafe { write_out(y, (row0 + r) * n + j, val, bval, accumulate) };
            }
            row0 += chunk_rows;
        }
        j += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iq4xs_kernel_matches_scalar_and_f32_reference() {
        let k = 512;
        let n = 35;
        let blocks_per_col = k / IQ4_XS_BLOCK_ELEMS;
        let mut raw = vec![0u8; n * blocks_per_col * IQ4_XS_BLOCK_BYTES];
        let mut w_f32 = vec![0f32; k * n];
        for j in 0..n {
            for b in 0..blocks_per_col {
                let off = (j * blocks_per_col + b) * IQ4_XS_BLOCK_BYTES;
                let d_f16 = f32_to_f16(0.015 * (1.0 + ((j + b) % 5) as f32 * 0.2));
                let d = f16_to_f32(d_f16);
                raw[off..off + 2].copy_from_slice(&d_f16.to_le_bytes());
                let mut scales_h = 0u16;
                let mut scales_l = [0u8; 4];
                for ib in 0..8 {
                    let ls = ((j * 7 + b * 3 + ib * 5) % 63) as u8;
                    scales_l[ib / 2] |= (ls & 0x0f) << (4 * (ib % 2));
                    scales_h |= u16::from((ls >> 4) & 3) << (2 * ib);
                    let dl = d * (i32::from(ls) - 32) as f32;
                    for t in 0..16 {
                        let lo = ((j + b + ib + t) * 3) & 0x0f;
                        let hi = ((j * 5 + ib + t * 7) + 1) & 0x0f;
                        raw[off + 8 + ib * 16 + t] = (lo | (hi << 4)) as u8;
                        w_f32[(b * 256 + ib * 32 + t) * n + j] = dl * f32::from(KVALUES_IQ4NL[lo]);
                        w_f32[(b * 256 + ib * 32 + t + 16) * n + j] =
                            dl * f32::from(KVALUES_IQ4NL[hi]);
                    }
                }
                raw[off + 2..off + 4].copy_from_slice(&scales_h.to_le_bytes());
                raw[off + 4..off + 8].copy_from_slice(&scales_l);
            }
        }
        let mat = Iq4XsMatrix::from_owned(k, n, Arc::from(raw)).unwrap();
        let bias: Vec<f32> = (0..n).map(|j| (j as f32 - 17.0) * 0.05).collect();
        for m in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 20, 24, 25, 30, 32, 35,
        ] {
            let x: Vec<f32> = (0..m * k)
                .map(|i| {
                    if i % 7 == 0 {
                        10.0
                    } else if i % 7 == 1 {
                        -10.0
                    } else {
                        (((i * 13 % 29) as f32) - 14.0) * 0.1
                    }
                })
                .collect();
            let mut act = QuantizedRows::default();
            act.quantize(&x, m, k);

            let mut y_simd = vec![0f32; m * n];
            matmul_iq4xs_cols(
                Product {
                    act: act.view(),
                    w: &mat,
                    bias: Some(&bias),
                    rows: m,
                    accumulate: false,
                },
                &mut y_simd,
                0..n,
            );

            let mut y_generic = vec![0f32; m * n];
            unsafe {
                matmul_iq4xs_generic(
                    &Product {
                        act: act.view(),
                        w: &mat,
                        bias: Some(&bias),
                        rows: m,
                        accumulate: false,
                    },
                    y_generic.as_mut_ptr(),
                    0..n,
                );
            }

            for idx in 0..m * n {
                let tol = 1e-3 + 1e-5 * y_generic[idx].abs();
                assert!(
                    (y_simd[idx] - y_generic[idx]).abs() < tol,
                    "iq4xs simd vs generic (m={m}) at {idx}: {} vs {}",
                    y_simd[idx],
                    y_generic[idx]
                );
            }
            // Also verify non-zero column block offset [16, n).
            let mut y_part_simd = vec![-3.0f32; m * n];
            let mut y_part_gen = vec![-3.0f32; m * n];
            matmul_iq4xs_cols(
                Product {
                    act: act.view(),
                    w: &mat,
                    bias: Some(&bias),
                    rows: m,
                    accumulate: false,
                },
                &mut y_part_simd,
                16..n,
            );
            unsafe {
                matmul_iq4xs_generic(
                    &Product {
                        act: act.view(),
                        w: &mat,
                        bias: Some(&bias),
                        rows: m,
                        accumulate: false,
                    },
                    y_part_gen.as_mut_ptr(),
                    16..n,
                );
            }
            for idx in 0..m * n {
                let tol = 1e-3 + 1e-5 * y_part_gen[idx].abs();
                assert!(
                    (y_part_simd[idx] - y_part_gen[idx]).abs() < tol,
                    "iq4xs partial cols (m={m}) at {idx}: {} vs {}",
                    y_part_simd[idx],
                    y_part_gen[idx]
                );
            }
            for i in 0..m {
                let row = &x[i * k..(i + 1) * k];
                let norm: f32 = row.iter().map(|v| v.abs()).sum();
                for j in 0..n {
                    let exact = bias[j] + (0..k).map(|kk| row[kk] * w_f32[kk * n + j]).sum::<f32>();
                    assert!(
                        (y_simd[i * n + j] - exact).abs() < 0.05 * norm,
                        "iq4xs vs f32 (m={m}) at ({i},{j}): {} vs {exact}",
                        y_simd[i * n + j]
                    );
                }
            }
        }
    }

    #[test]
    fn q8_0_kernel_handles_min_i8_and_matches_scalar() {
        let k = 64;
        let n = 19;
        let blocks_per_col = k / Q8_0_BLOCK_ELEMS;
        let mut raw = vec![0u8; n * blocks_per_col * Q8_0_BLOCK_BYTES];
        for j in 0..n {
            for b in 0..blocks_per_col {
                let off = (j * blocks_per_col + b) * Q8_0_BLOCK_BYTES;
                let d_f16 = f32_to_f16(0.02 * (1.0 + (j % 4) as f32 * 0.25));
                raw[off..off + 2].copy_from_slice(&d_f16.to_le_bytes());
                for t in 0..32 {
                    // Explicitly exercise -128 as well as normal i8 values.
                    let q: i8 = if (j + b + t) % 11 == 0 {
                        -128
                    } else {
                        (((j * 7 + b * 13 + t * 5) % 255) as i32 - 127) as i8
                    };
                    raw[off + 2 + t] = q as u8;
                }
            }
        }
        let mat = Q8_0Matrix::from_owned(k, n, Arc::from(raw)).unwrap();
        for m in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 20, 24, 25, 30, 32, 35,
        ] {
            let x: Vec<f32> = (0..m * k)
                .map(|i| (((i * 17 % 31) as f32) - 15.0) * 0.2)
                .collect();
            let mut act = QuantizedRows::default();
            act.quantize(&x, m, k);

            let mut y_simd = vec![1.5f32; m * n];
            matmul_q8_0_cols(
                Product {
                    act: act.view(),
                    w: &mat,
                    bias: None,
                    rows: m,
                    accumulate: true,
                },
                &mut y_simd,
                0..n,
            );

            let mut y_generic = vec![1.5f32; m * n];
            unsafe {
                matmul_q8_0_generic(
                    &Product {
                        act: act.view(),
                        w: &mat,
                        bias: None,
                        rows: m,
                        accumulate: true,
                    },
                    y_generic.as_mut_ptr(),
                    0..n,
                );
            }

            for idx in 0..m * n {
                assert!(
                    (y_simd[idx] - y_generic[idx]).abs() < 1e-3,
                    "q8_0 simd vs generic (m={m}) at {idx}: {} vs {}",
                    y_simd[idx],
                    y_generic[idx]
                );
            }
        }

        // Also test dequantize_row_add and from_f32_row_major round-trip.
        let mut row_out = vec![0f32; k];
        let add: Vec<f32> = (0..k).map(|i| i as f32 * 0.1).collect();
        mat.dequantize_row(3, &mut row_out);
        let mut row_add = vec![0f32; k];
        mat.dequantize_row_add(3, &add, &mut row_add);
        for t in 0..k {
            assert!((row_add[t] - (row_out[t] + add[t])).abs() < 1e-6);
        }

        let wf: Vec<f32> = (0..k * n)
            .map(|i| (((i * 11 % 23) as f32) - 11.0) * 0.05)
            .collect();
        let qm = Q8_0Matrix::from_f32_row_major(&wf, k, n).unwrap();
        let mut col0 = vec![0f32; k];
        qm.dequantize_row(0, &mut col0);
        for kk in 0..k {
            assert!((col0[kk] - wf[kk * n]).abs() < 0.01);
        }
    }

    #[test]
    fn q8_0_shifted_kernel_handles_min_i8_and_matches_generic() {
        for k in [64usize, 256] {
            let n = 19usize;
            let blocks_per_col = k / Q8_0_BLOCK_ELEMS;
            let mut raw = vec![0u8; n * blocks_per_col * Q8_0_BLOCK_BYTES];
            for j in 0..n {
                for b in 0..blocks_per_col {
                    let off = (j * blocks_per_col + b) * Q8_0_BLOCK_BYTES;
                    let d_f16 = f32_to_f16(0.02 * (1.0 + (j % 4) as f32 * 0.25));
                    raw[off..off + 2].copy_from_slice(&d_f16.to_le_bytes());
                    for t in 0..32 {
                        let q: i8 = if (j + b + t) % 9 == 0 {
                            -128
                        } else {
                            (((j * 7 + b * 13 + t * 5) % 255) as i32 - 127) as i8
                        };
                        raw[off + 2 + t] = q as u8;
                    }
                }
            }
            let mat = Q8_0Matrix::from_owned(k, n, Arc::from(raw)).unwrap();
            let bias: Vec<f32> = (0..n).map(|j| (j as f32 - 9.0) * 0.1).collect();
            for m in [1usize, 2, 3, 4, 7, 8, 15, 16, 35, 65] {
                let x: Vec<f32> = (0..m * k)
                    .map(|i| (((i * 17 % 31) as f32) - 15.0) * 0.2)
                    .collect();
                let mut act = QuantizedRows::default();
                let (qp, sp, k_pad, groups) = act.prepare_for_team(m, k, true);
                act.qmax = 63;
                unsafe {
                    for r in 0..m {
                        super::super::quantize_one_row_team(
                            &x[r * k..(r + 1) * k],
                            k,
                            k_pad,
                            groups,
                            qp,
                            sp,
                            r,
                            true,
                        );
                    }
                }
                for accumulate in [false, true] {
                    let init = if accumulate { 1.25f32 } else { -3.5f32 };
                    let mut y_simd = vec![init; m * n];
                    matmul_q8_0_cols(
                        Product {
                            act: act.view(),
                            w: &mat,
                            bias: Some(&bias),
                            rows: m,
                            accumulate,
                        },
                        &mut y_simd,
                        0..n,
                    );
                    let mut y_generic = vec![init; m * n];
                    unsafe {
                        matmul_q8_0_generic(
                            &Product {
                                act: act.view(),
                                w: &mat,
                                bias: Some(&bias),
                                rows: m,
                                accumulate,
                            },
                            y_generic.as_mut_ptr(),
                            0..n,
                        );
                    }
                    for idx in 0..m * n {
                        let tol = 1e-3 + 1e-5 * y_generic[idx].abs();
                        assert!(
                            (y_simd[idx] - y_generic[idx]).abs() < tol,
                            "q8_0 shifted simd vs generic (k={k}, m={m}, acc={accumulate}) at {idx}: {} vs {}",
                            y_simd[idx],
                            y_generic[idx]
                        );
                    }
                }
            }
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[test]
    fn avxvnni_quantized_kernels_match_scalar_when_supported() {
        if !has_avxvnni_f16c() {
            return;
        }
        let k = 256;
        let n = 19;
        let blocks_q8 = k / Q8_0_BLOCK_ELEMS;
        let mut raw_q8 = vec![0u8; n * blocks_q8 * Q8_0_BLOCK_BYTES];
        for j in 0..n {
            for b in 0..blocks_q8 {
                let off = (j * blocks_q8 + b) * Q8_0_BLOCK_BYTES;
                raw_q8[off..off + 2].copy_from_slice(&f32_to_f16(0.025).to_le_bytes());
                for t in 0..32 {
                    let q = (((j * 7 + b * 13 + t * 5) % 255) as i32 - 127) as i8;
                    raw_q8[off + 2 + t] = q as u8;
                }
            }
        }
        let mat_q8 = Q8_0Matrix::from_owned(k, n, Arc::from(raw_q8)).unwrap();

        let mut raw_iq4 = vec![0u8; n * IQ4_XS_BLOCK_BYTES];
        for j in 0..n {
            let off = j * IQ4_XS_BLOCK_BYTES;
            raw_iq4[off..off + 2].copy_from_slice(&f32_to_f16(0.02).to_le_bytes());
            for ib in 0..8 {
                let ls = ((j * 7 + ib * 5) % 63) as u8;
                raw_iq4[off + 4 + ib / 2] |= (ls & 0x0f) << (4 * (ib % 2));
                let sh = u16::from_le_bytes([raw_iq4[off + 2], raw_iq4[off + 3]])
                    | (u16::from((ls >> 4) & 3) << (2 * ib));
                raw_iq4[off + 2..off + 4].copy_from_slice(&sh.to_le_bytes());
                for t in 0..16 {
                    let lo = ((j + ib + t) * 3) & 0x0f;
                    let hi = ((j * 5 + ib + t * 7) + 1) & 0x0f;
                    raw_iq4[off + 8 + ib * 16 + t] = (lo | (hi << 4)) as u8;
                }
            }
        }
        let mat_iq4 = Iq4XsMatrix::from_owned(k, n, Arc::from(raw_iq4)).unwrap();

        for m in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 20, 24, 25, 30, 32, 35,
        ] {
            let x: Vec<f32> = (0..m * k)
                .map(|i| (((i * 17 % 31) as f32) - 15.0) * 0.15)
                .collect();
            let mut act = QuantizedRows::default();
            act.quantize(&x, m, k);

            with_scales_t(&act.view(), m, |scales_t, m_pad| {
                let mut y_vnni = vec![0f32; m * n];
                let mut y_gen = vec![0f32; m * n];
                let p_q8 = Product {
                    act: act.view(),
                    w: &mat_q8,
                    bias: None,
                    rows: m,
                    accumulate: false,
                };
                unsafe {
                    matmul_q8_0_avxvnni(&p_q8, y_vnni.as_mut_ptr(), 0..n);
                    matmul_q8_0_generic(&p_q8, y_gen.as_mut_ptr(), 0..n);
                }
                for idx in 0..m * n {
                    assert!(
                        (y_vnni[idx] - y_gen[idx]).abs() < 1e-3,
                        "q8_0 avxvnni vs generic (m={m}) at {idx}: {} vs {}",
                        y_vnni[idx],
                        y_gen[idx]
                    );
                }

                let mut y_vnni = vec![0f32; m * n];
                let mut y_gen = vec![0f32; m * n];
                let p_iq4 = Product {
                    act: act.view(),
                    w: &mat_iq4,
                    bias: None,
                    rows: m,
                    accumulate: false,
                };
                unsafe {
                    matmul_iq4xs_avxvnni(&p_iq4, scales_t, m_pad, y_vnni.as_mut_ptr(), 0..n);
                    matmul_iq4xs_generic(&p_iq4, y_gen.as_mut_ptr(), 0..n);
                }
                for idx in 0..m * n {
                    assert!(
                        (y_vnni[idx] - y_gen[idx]).abs() < 1e-3,
                        "iq4xs avxvnni vs generic (m={m}) at {idx}: {} vs {}",
                        y_vnni[idx],
                        y_gen[idx]
                    );
                }
            });
        }
        // Also verify shifted qmax=63 on AVX-VNNI.
        for m in [1usize, 2, 3, 4, 7, 8, 16, 35, 65] {
            let x: Vec<f32> = (0..m * k)
                .map(|i| (((i * 19 % 29) as f32) - 14.0) * 0.15)
                .collect();
            let mut act = QuantizedRows::default();
            let (qp, sp, k_pad, groups) = act.prepare_for_team(m, k, true);
            act.qmax = 63;
            unsafe {
                for r in 0..m {
                    super::super::quantize_one_row_team(
                        &x[r * k..(r + 1) * k],
                        k,
                        k_pad,
                        groups,
                        qp,
                        sp,
                        r,
                        true,
                    );
                }
            }
            let mut y_vnni = vec![0f32; m * n];
            let mut y_gen = vec![0f32; m * n];
            let p_q8 = Product {
                act: act.view(),
                w: &mat_q8,
                bias: None,
                rows: m,
                accumulate: false,
            };
            unsafe {
                matmul_q8_0_avxvnni(&p_q8, y_vnni.as_mut_ptr(), 0..n);
                matmul_q8_0_generic(&p_q8, y_gen.as_mut_ptr(), 0..n);
            }
            for idx in 0..m * n {
                assert!(
                    (y_vnni[idx] - y_gen[idx]).abs() < 1e-3,
                    "q8_0 shifted avxvnni vs generic (m={m}) at {idx}: {} vs {}",
                    y_vnni[idx],
                    y_gen[idx]
                );
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn pairable_group_portable_matches_avx2() {
        if !super::super::has_avx2_fma() {
            return;
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_byte = || -> i8 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 56) as u8 as i8
        };
        let mut cases = Vec::with_capacity(1024);
        for c in 0..1020 {
            let mut g = [0i8; GROUP * 16];
            match c % 4 {
                0 => {
                    for x in &mut g {
                        *x = next_byte();
                    }
                }
                1 => {
                    for x in &mut g {
                        *x = (next_byte() & 63) - 32;
                    }
                }
                2 => {
                    g.fill(64);
                    if c % 8 == 2 {
                        g[0] = 67;
                    }
                }
                _ => {
                    for x in &mut g {
                        *x = match next_byte() & 3 {
                            0 => -128,
                            1 => -64,
                            2 => 64,
                            _ => 127,
                        };
                    }
                }
            }
            cases.push(g);
        }
        cases.push([64i8; GROUP * 16]);
        let mut edge = [64i8; GROUP * 16];
        edge[0] = 65;
        edge[1] = 65;
        edge[64] = 65;
        edge[65] = 64;
        cases.push(edge);
        let mut neg_edge = [-64i8; GROUP * 16];
        neg_edge[0] = -65;
        neg_edge[1] = -65;
        neg_edge[64] = -64;
        neg_edge[65] = -64;
        cases.push(neg_edge);
        let mut neg_over = [-64i8; GROUP * 16];
        neg_over[0] = -65;
        neg_over[1] = -65;
        neg_over[64] = -65;
        neg_over[65] = -64;
        cases.push(neg_over);
        for (i, g) in cases.iter().enumerate() {
            assert_eq!(
                pairable_group_portable(g),
                unsafe { super::super::avx2::pairable_group(g) },
                "mismatch at case {i}"
            );
        }
    }
}
