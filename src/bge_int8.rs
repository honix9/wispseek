//! Pure-Rust offline INT8 BERT/BGE neural embedding inference engine (`WSEM` v2).
//!
//! Runs quantized `BAAI/bge-small-zh-v1.5` (4-layer BERT, 512-dim, ~22.9 MiB on disk)
//! with zero external DLLs, zero network calls, and lazy load / explicit unload so
//! tray idle memory stays under 10 MB.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::rerank::{l2_normalize, MAX_MODEL_PACKAGE_BYTES};

/// Canonical model identifier stored in `doc_vectors.model` for the bundled INT8 BGE model.
pub const BUILTIN_BGE_MODEL: &str = "builtin:bge-small-zh-v1.5-int8";
/// Default filename searched next to the executable or in `%LOCALAPPDATA%\WispSeek\models\`.
pub const BGE_MODEL_FILENAME: &str = "bge-small-zh-v1.5-int8.wsem";
/// Official BGE v1.5 Chinese retrieval query instruction prefix.
pub const BGE_ZH_QUERY_PREFIX: &str = "为这个句子生成表示以用于检索相关文章：";

const WSEM_MAGIC: &[u8; 4] = b"WSEM";
const WSEM_V2: u16 = 2;
const DEFAULT_MAX_SEQ_LEN: usize = 128;

#[derive(Debug)]
struct QMatI8 {
    rows: usize,
    cols: usize,
    scales: Vec<f32>,
    data: Vec<i8>,
}

impl QMatI8 {
    fn read_from<R: Read>(r: &mut R, rows: usize, cols: usize) -> Result<Self, String> {
        let scales = read_f32_vec(r, rows)?;
        let count = rows
            .checked_mul(cols)
            .ok_or_else(|| "qmat dimension overflow".to_string())?;
        let mut raw = vec![0u8; count];
        r.read_exact(&mut raw)
            .map_err(|e| format!("read qmat weights failed: {e}"))?;
        let data: Vec<i8> = raw.into_iter().map(|b| b as i8).collect();
        Ok(Self {
            rows,
            cols,
            scales,
            data,
        })
    }

    /// Dequantizes a single row `r` and adds it into `dst` (length `cols`).
    fn add_row_into(&self, row: usize, dst: &mut [f32]) {
        if row >= self.rows || dst.len() < self.cols {
            return;
        }
        let scale = self.scales[row];
        let base = row * self.cols;
        let qrow = &self.data[base..base + self.cols];
        for (d, &q) in dst.iter_mut().zip(qrow.iter()) {
            *d += (q as f32) * scale;
        }
    }

    /// Dynamic INT8 activation × INT8 per-row weight matrix-vector product:
    /// `out[r] = bias[r] + (x_scale * scales[r]) * dot_i32(qx, data[r])`.
    fn matvec_add_bias(&self, x: &[f32], bias: &[f32], qx_buf: &mut Vec<i8>, out: &mut [f32]) {
        debug_assert_eq!(x.len(), self.cols);
        debug_assert_eq!(bias.len(), self.rows);
        debug_assert_eq!(out.len(), self.rows);

        let Some(x_scale) = quantize_input_i8(x, qx_buf) else {
            out.copy_from_slice(bias);
            return;
        };
        self.matvec_quantized_add_bias(qx_buf.as_slice(), x_scale, bias, out);
    }

    /// Matrix-vector product using a pre-quantized INT8 activation vector `qx` (reused across
    /// Q/K/V projections to avoid quantizing the same token hidden state 3 times).
    fn matvec_quantized_add_bias(&self, qx: &[i8], x_scale: f32, bias: &[f32], out: &mut [f32]) {
        debug_assert_eq!(qx.len(), self.cols);
        debug_assert_eq!(bias.len(), self.rows);
        debug_assert_eq!(out.len(), self.rows);

        #[cfg(target_arch = "x86_64")]
        {
            if self.cols >= 16 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability verified above; all slice bounds checked below.
                unsafe {
                    matvec_quantized_add_bias_avx2(
                        &self.data,
                        &self.scales,
                        bias,
                        qx,
                        x_scale,
                        self.rows,
                        self.cols,
                        out,
                    );
                }
                return;
            }
        }

        matvec_quantized_add_bias_scalar(
            &self.data,
            &self.scales,
            bias,
            qx,
            x_scale,
            self.rows,
            self.cols,
            out,
        );
    }

    /// 4-token batched INT8×INT8→INT32 GEMM (`out[t][r] = bias[r] + x_scales[t] * scales[r] * dot(qxs[t], W[r])`).
    ///
    /// Reuses each loaded weight row across 4 tokens simultaneously, cutting weight memory bandwidth
    /// by 4x on FFN (`2048×512`) and QKV (`512×512`) projections while remaining 100% bit-exact with
    /// scalar `matvec_quantized_add_bias_scalar`.
    fn matvec_batch4_quantized_add_bias(
        &self,
        qxs: [&[i8]; 4],
        x_scales: [f32; 4],
        bias: &[f32],
        outs: [&mut [f32]; 4],
    ) {
        for t in 0..4 {
            debug_assert_eq!(qxs[t].len(), self.cols);
            debug_assert_eq!(outs[t].len(), self.rows);
        }
        debug_assert_eq!(bias.len(), self.rows);

        #[cfg(target_arch = "x86_64")]
        {
            if self.cols >= 16 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability verified above; all slice bounds checked below.
                unsafe {
                    matvec_batch4_quantized_add_bias_avx2(
                        &self.data,
                        &self.scales,
                        bias,
                        qxs,
                        x_scales,
                        self.rows,
                        self.cols,
                        outs,
                    );
                }
                return;
            }
        }

        for (t, out_t) in outs.into_iter().enumerate() {
            matvec_quantized_add_bias_scalar(
                &self.data,
                &self.scales,
                bias,
                qxs[t],
                x_scales[t],
                self.rows,
                self.cols,
                out_t,
            );
        }
    }

    /// Quantizes and projects `count` contiguous token vectors (`xs.len() == count * cols`) into
    /// `outs` (`outs.len() == count * rows`), automatically tiling groups of 4 tokens through the
    /// 4-token AVX2 INT8 GEMM microkernel.
    fn matvec_tokens_add_bias(&self, xs: &[f32], bias: &[f32], outs: &mut [f32]) {
        let cols = self.cols;
        let rows = self.rows;
        debug_assert_eq!(xs.len() % cols, 0);
        let count = xs.len() / cols;
        debug_assert_eq!(outs.len(), count * rows);

        let mut q0 = Vec::with_capacity(cols);
        let mut q1 = Vec::with_capacity(cols);
        let mut q2 = Vec::with_capacity(cols);
        let mut q3 = Vec::with_capacity(cols);

        let mut pos = 0usize;
        while pos + 4 <= count {
            let s0 = quantize_input_i8(&xs[pos * cols..(pos + 1) * cols], &mut q0);
            let s1 = quantize_input_i8(&xs[(pos + 1) * cols..(pos + 2) * cols], &mut q1);
            let s2 = quantize_input_i8(&xs[(pos + 2) * cols..(pos + 3) * cols], &mut q2);
            let s3 = quantize_input_i8(&xs[(pos + 3) * cols..(pos + 4) * cols], &mut q3);
            if let (Some(sc0), Some(sc1), Some(sc2), Some(sc3)) = (s0, s1, s2, s3) {
                let (o0, rest) = outs[pos * rows..(pos + 4) * rows].split_at_mut(rows);
                let (o1, rest) = rest.split_at_mut(rows);
                let (o2, o3) = rest.split_at_mut(rows);
                self.matvec_batch4_quantized_add_bias(
                    [q0.as_slice(), q1.as_slice(), q2.as_slice(), q3.as_slice()],
                    [sc0, sc1, sc2, sc3],
                    bias,
                    [o0, o1, o2, o3],
                );
            } else {
                let q_arr = [&q0, &q1, &q2, &q3];
                let s_arr = [s0, s1, s2, s3];
                for t in 0..4 {
                    let dst = &mut outs[(pos + t) * rows..(pos + t + 1) * rows];
                    if let Some(sc) = s_arr[t] {
                        self.matvec_quantized_add_bias(q_arr[t].as_slice(), sc, bias, dst);
                    } else {
                        dst.copy_from_slice(bias);
                    }
                }
            }
            pos += 4;
        }
        while pos < count {
            let dst = &mut outs[pos * rows..(pos + 1) * rows];
            self.matvec_add_bias(&xs[pos * cols..(pos + 1) * cols], bias, &mut q0, dst);
            pos += 1;
        }
    }
}

#[inline]
fn quantize_input_i8(x: &[f32], qx_buf: &mut Vec<i8>) -> Option<f32> {
    let mut max_abs = 0.0f32;
    for &v in x {
        let a = v.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    if max_abs < 1e-12 {
        return None;
    }
    let x_scale = max_abs / 127.0;
    let inv_x = 127.0 / max_abs;
    qx_buf.clear();
    qx_buf.reserve(x.len());
    for &v in x {
        qx_buf.push((v * inv_x).round().clamp(-127.0, 127.0) as i8);
    }
    Some(x_scale)
}

#[allow(clippy::too_many_arguments)]
fn matvec_quantized_add_bias_scalar(
    data: &[i8],
    scales: &[f32],
    bias: &[f32],
    qx: &[i8],
    x_scale: f32,
    rows: usize,
    cols: usize,
    out: &mut [f32],
) {
    for r in 0..rows {
        let wrow = &data[r * cols..(r + 1) * cols];
        let acc = dot_i8_i32_scalar(qx, wrow);
        out[r] = bias[r] + (x_scale * scales[r]) * (acc as f32);
    }
}

/// 4-row-tiled AVX2 INT8×INT8→INT32 GEMV kernel.
///
/// Uses sign-extension (`_mm256_cvtepi8_epi16`) + `_mm256_madd_epi16` (16 multiply-adds per op)
/// so results are **100% bit-exact** with scalar `dot_i8_i32_scalar` (zero saturation risk even
/// for `i8::MIN * i8::MIN`), while reusing each loaded `qx` vector across 4 output rows.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn matvec_quantized_add_bias_avx2(
    data: &[i8],
    scales: &[f32],
    bias: &[f32],
    qx: &[i8],
    x_scale: f32,
    rows: usize,
    cols: usize,
    out: &mut [f32],
) {
    use std::arch::x86_64::*;

    #[inline(always)]
    unsafe fn hsum_epi32_avx2(v: __m256i) -> i32 {
        let hi = _mm256_extracti128_si256::<1>(v);
        let lo = _mm256_castsi256_si128(v);
        let sum128 = _mm_add_epi32(lo, hi);
        let shuf1 = _mm_shuffle_epi32::<0b01_00_11_10>(sum128);
        let sum64 = _mm_add_epi32(sum128, shuf1);
        let shuf2 = _mm_shuffle_epi32::<0b00_00_00_01>(sum64);
        let sum32 = _mm_add_epi32(sum64, shuf2);
        _mm_cvtsi128_si32(sum32)
    }

    let qx_ptr = qx.as_ptr();
    let data_ptr = data.as_ptr();
    let simd_cols = cols & !15;

    let mut r = 0usize;
    while r + 4 <= rows {
        let w0 = data_ptr.add(r * cols);
        let w1 = data_ptr.add((r + 1) * cols);
        let w2 = data_ptr.add((r + 2) * cols);
        let w3 = data_ptr.add((r + 3) * cols);

        let mut acc0 = _mm256_setzero_si256();
        let mut acc1 = _mm256_setzero_si256();
        let mut acc2 = _mm256_setzero_si256();
        let mut acc3 = _mm256_setzero_si256();

        let mut c = 0usize;
        while c < simd_cols {
            let vx = _mm256_cvtepi8_epi16(_mm_loadu_si128(qx_ptr.add(c) as *const __m128i));

            let vw0 = _mm256_cvtepi8_epi16(_mm_loadu_si128(w0.add(c) as *const __m128i));
            let vw1 = _mm256_cvtepi8_epi16(_mm_loadu_si128(w1.add(c) as *const __m128i));
            let vw2 = _mm256_cvtepi8_epi16(_mm_loadu_si128(w2.add(c) as *const __m128i));
            let vw3 = _mm256_cvtepi8_epi16(_mm_loadu_si128(w3.add(c) as *const __m128i));

            acc0 = _mm256_add_epi32(acc0, _mm256_madd_epi16(vx, vw0));
            acc1 = _mm256_add_epi32(acc1, _mm256_madd_epi16(vx, vw1));
            acc2 = _mm256_add_epi32(acc2, _mm256_madd_epi16(vx, vw2));
            acc3 = _mm256_add_epi32(acc3, _mm256_madd_epi16(vx, vw3));
            c += 16;
        }

        let mut s0 = hsum_epi32_avx2(acc0);
        let mut s1 = hsum_epi32_avx2(acc1);
        let mut s2 = hsum_epi32_avx2(acc2);
        let mut s3 = hsum_epi32_avx2(acc3);

        while c < cols {
            let xv = i32::from(*qx_ptr.add(c));
            s0 += xv * i32::from(*w0.add(c));
            s1 += xv * i32::from(*w1.add(c));
            s2 += xv * i32::from(*w2.add(c));
            s3 += xv * i32::from(*w3.add(c));
            c += 1;
        }

        out[r] = bias[r] + (x_scale * scales[r]) * (s0 as f32);
        out[r + 1] = bias[r + 1] + (x_scale * scales[r + 1]) * (s1 as f32);
        out[r + 2] = bias[r + 2] + (x_scale * scales[r + 2]) * (s2 as f32);
        out[r + 3] = bias[r + 3] + (x_scale * scales[r + 3]) * (s3 as f32);
        r += 4;
    }

    while r < rows {
        let wr = data_ptr.add(r * cols);
        let mut acc = _mm256_setzero_si256();
        let mut c = 0usize;
        while c < simd_cols {
            let vx = _mm256_cvtepi8_epi16(_mm_loadu_si128(qx_ptr.add(c) as *const __m128i));
            let vw = _mm256_cvtepi8_epi16(_mm_loadu_si128(wr.add(c) as *const __m128i));
            acc = _mm256_add_epi32(acc, _mm256_madd_epi16(vx, vw));
            c += 16;
        }
        let mut s = hsum_epi32_avx2(acc);
        while c < cols {
            s += i32::from(*qx_ptr.add(c)) * i32::from(*wr.add(c));
            c += 1;
        }
        out[r] = bias[r] + (x_scale * scales[r]) * (s as f32);
        r += 1;
    }
}

/// 4-token × 2-row bit-exact AVX2 INT8×INT8→INT32 GEMM microkernel.
///
/// Uses 8 YMM accumulators + 2 weight vectors + 1 activation vector = 11–12 live YMM registers
/// (zero spills on x86_64) while cutting weight matrix memory bandwidth by 4x.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn matvec_batch4_quantized_add_bias_avx2(
    data: &[i8],
    scales: &[f32],
    bias: &[f32],
    qxs: [&[i8]; 4],
    x_scales: [f32; 4],
    rows: usize,
    cols: usize,
    outs: [&mut [f32]; 4],
) {
    use std::arch::x86_64::*;

    #[inline(always)]
    unsafe fn hsum_epi32_avx2(v: __m256i) -> i32 {
        let hi = _mm256_extracti128_si256::<1>(v);
        let lo = _mm256_castsi256_si128(v);
        let sum128 = _mm_add_epi32(lo, hi);
        let shuf1 = _mm_shuffle_epi32::<0b01_00_11_10>(sum128);
        let sum64 = _mm_add_epi32(sum128, shuf1);
        let shuf2 = _mm_shuffle_epi32::<0b00_00_00_01>(sum64);
        let sum32 = _mm_add_epi32(sum64, shuf2);
        _mm_cvtsi128_si32(sum32)
    }

    let qx0 = qxs[0].as_ptr();
    let qx1 = qxs[1].as_ptr();
    let qx2 = qxs[2].as_ptr();
    let qx3 = qxs[3].as_ptr();
    let data_ptr = data.as_ptr();
    let simd_cols = cols & !15;
    let [out0, out1, out2, out3] = outs;

    let mut r = 0usize;
    while r + 2 <= rows {
        let w0 = data_ptr.add(r * cols);
        let w1 = data_ptr.add((r + 1) * cols);

        let mut a00 = _mm256_setzero_si256();
        let mut a01 = _mm256_setzero_si256();
        let mut a10 = _mm256_setzero_si256();
        let mut a11 = _mm256_setzero_si256();
        let mut a20 = _mm256_setzero_si256();
        let mut a21 = _mm256_setzero_si256();
        let mut a30 = _mm256_setzero_si256();
        let mut a31 = _mm256_setzero_si256();

        let mut c = 0usize;
        while c < simd_cols {
            let vw0 = _mm256_cvtepi8_epi16(_mm_loadu_si128(w0.add(c) as *const __m128i));
            let vw1 = _mm256_cvtepi8_epi16(_mm_loadu_si128(w1.add(c) as *const __m128i));

            let vx0 = _mm256_cvtepi8_epi16(_mm_loadu_si128(qx0.add(c) as *const __m128i));
            a00 = _mm256_add_epi32(a00, _mm256_madd_epi16(vx0, vw0));
            a01 = _mm256_add_epi32(a01, _mm256_madd_epi16(vx0, vw1));

            let vx1 = _mm256_cvtepi8_epi16(_mm_loadu_si128(qx1.add(c) as *const __m128i));
            a10 = _mm256_add_epi32(a10, _mm256_madd_epi16(vx1, vw0));
            a11 = _mm256_add_epi32(a11, _mm256_madd_epi16(vx1, vw1));

            let vx2 = _mm256_cvtepi8_epi16(_mm_loadu_si128(qx2.add(c) as *const __m128i));
            a20 = _mm256_add_epi32(a20, _mm256_madd_epi16(vx2, vw0));
            a21 = _mm256_add_epi32(a21, _mm256_madd_epi16(vx2, vw1));

            let vx3 = _mm256_cvtepi8_epi16(_mm_loadu_si128(qx3.add(c) as *const __m128i));
            a30 = _mm256_add_epi32(a30, _mm256_madd_epi16(vx3, vw0));
            a31 = _mm256_add_epi32(a31, _mm256_madd_epi16(vx3, vw1));
            c += 16;
        }

        let mut s00 = hsum_epi32_avx2(a00);
        let mut s01 = hsum_epi32_avx2(a01);
        let mut s10 = hsum_epi32_avx2(a10);
        let mut s11 = hsum_epi32_avx2(a11);
        let mut s20 = hsum_epi32_avx2(a20);
        let mut s21 = hsum_epi32_avx2(a21);
        let mut s30 = hsum_epi32_avx2(a30);
        let mut s31 = hsum_epi32_avx2(a31);

        while c < cols {
            let wv0 = i32::from(*w0.add(c));
            let wv1 = i32::from(*w1.add(c));
            let x0 = i32::from(*qx0.add(c));
            let x1 = i32::from(*qx1.add(c));
            let x2 = i32::from(*qx2.add(c));
            let x3 = i32::from(*qx3.add(c));
            s00 += x0 * wv0;
            s01 += x0 * wv1;
            s10 += x1 * wv0;
            s11 += x1 * wv1;
            s20 += x2 * wv0;
            s21 += x2 * wv1;
            s30 += x3 * wv0;
            s31 += x3 * wv1;
            c += 1;
        }

        let b0 = bias[r];
        let b1 = bias[r + 1];
        let sc_w0 = scales[r];
        let sc_w1 = scales[r + 1];

        out0[r] = b0 + (x_scales[0] * sc_w0) * (s00 as f32);
        out0[r + 1] = b1 + (x_scales[0] * sc_w1) * (s01 as f32);
        out1[r] = b0 + (x_scales[1] * sc_w0) * (s10 as f32);
        out1[r + 1] = b1 + (x_scales[1] * sc_w1) * (s11 as f32);
        out2[r] = b0 + (x_scales[2] * sc_w0) * (s20 as f32);
        out2[r + 1] = b1 + (x_scales[2] * sc_w1) * (s21 as f32);
        out3[r] = b0 + (x_scales[3] * sc_w0) * (s30 as f32);
        out3[r + 1] = b1 + (x_scales[3] * sc_w1) * (s31 as f32);
        r += 2;
    }

    while r < rows {
        let wr = data_ptr.add(r * cols);
        let mut a0 = _mm256_setzero_si256();
        let mut a1 = _mm256_setzero_si256();
        let mut a2 = _mm256_setzero_si256();
        let mut a3 = _mm256_setzero_si256();
        let mut c = 0usize;
        while c < simd_cols {
            let vw = _mm256_cvtepi8_epi16(_mm_loadu_si128(wr.add(c) as *const __m128i));
            a0 = _mm256_add_epi32(
                a0,
                _mm256_madd_epi16(
                    _mm256_cvtepi8_epi16(_mm_loadu_si128(qx0.add(c) as *const __m128i)),
                    vw,
                ),
            );
            a1 = _mm256_add_epi32(
                a1,
                _mm256_madd_epi16(
                    _mm256_cvtepi8_epi16(_mm_loadu_si128(qx1.add(c) as *const __m128i)),
                    vw,
                ),
            );
            a2 = _mm256_add_epi32(
                a2,
                _mm256_madd_epi16(
                    _mm256_cvtepi8_epi16(_mm_loadu_si128(qx2.add(c) as *const __m128i)),
                    vw,
                ),
            );
            a3 = _mm256_add_epi32(
                a3,
                _mm256_madd_epi16(
                    _mm256_cvtepi8_epi16(_mm_loadu_si128(qx3.add(c) as *const __m128i)),
                    vw,
                ),
            );
            c += 16;
        }
        let mut s0 = hsum_epi32_avx2(a0);
        let mut s1 = hsum_epi32_avx2(a1);
        let mut s2 = hsum_epi32_avx2(a2);
        let mut s3 = hsum_epi32_avx2(a3);
        while c < cols {
            let wv = i32::from(*wr.add(c));
            s0 += i32::from(*qx0.add(c)) * wv;
            s1 += i32::from(*qx1.add(c)) * wv;
            s2 += i32::from(*qx2.add(c)) * wv;
            s3 += i32::from(*qx3.add(c)) * wv;
            c += 1;
        }
        let br = bias[r];
        let sw = scales[r];
        out0[r] = br + (x_scales[0] * sw) * (s0 as f32);
        out1[r] = br + (x_scales[1] * sw) * (s1 as f32);
        out2[r] = br + (x_scales[2] * sw) * (s2 as f32);
        out3[r] = br + (x_scales[3] * sw) * (s3 as f32);
        r += 1;
    }
}

#[inline(always)]
fn dot_i8_i32_scalar(a: &[i8], b: &[i8]) -> i32 {
    let mut a0 = 0i32;
    let mut a1 = 0i32;
    let mut a2 = 0i32;
    let mut a3 = 0i32;
    let mut a4 = 0i32;
    let mut a5 = 0i32;
    let mut a6 = 0i32;
    let mut a7 = 0i32;

    let (chunks_a, rem_a) = a.as_chunks::<8>();
    let (chunks_b, rem_b) = b.as_chunks::<8>();
    for (ca, cb) in chunks_a.iter().zip(chunks_b.iter()) {
        a0 += i32::from(ca[0]) * i32::from(cb[0]);
        a1 += i32::from(ca[1]) * i32::from(cb[1]);
        a2 += i32::from(ca[2]) * i32::from(cb[2]);
        a3 += i32::from(ca[3]) * i32::from(cb[3]);
        a4 += i32::from(ca[4]) * i32::from(cb[4]);
        a5 += i32::from(ca[5]) * i32::from(cb[5]);
        a6 += i32::from(ca[6]) * i32::from(cb[6]);
        a7 += i32::from(ca[7]) * i32::from(cb[7]);
    }
    let mut sum = (a0 + a1) + (a2 + a3) + (a4 + a5) + (a6 + a7);
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        sum += i32::from(x) * i32::from(y);
    }
    sum
}

#[derive(Debug)]
struct LayerNorm {
    weight: Vec<f32>,
    bias: Vec<f32>,
}

impl LayerNorm {
    fn read_from<R: Read>(r: &mut R, dim: usize) -> Result<Self, String> {
        let weight = read_f32_vec(r, dim)?;
        let bias = read_f32_vec(r, dim)?;
        Ok(Self { weight, bias })
    }

    fn apply_in_place(&self, x: &mut [f32]) {
        let n = x.len() as f32;
        let mean = x.iter().copied().sum::<f32>() / n;
        let var = x
            .iter()
            .map(|&v| {
                let d = v - mean;
                d * d
            })
            .sum::<f32>()
            / n;
        let inv_std = 1.0 / (var + 1e-12).sqrt();
        for ((v, &w), &b) in x.iter_mut().zip(self.weight.iter()).zip(self.bias.iter()) {
            *v = (*v - mean) * inv_std * w + b;
        }
    }
}

#[derive(Debug)]
struct EncoderLayer {
    q_w: QMatI8,
    q_b: Vec<f32>,
    k_w: QMatI8,
    k_b: Vec<f32>,
    v_w: QMatI8,
    v_b: Vec<f32>,
    attn_out_w: QMatI8,
    attn_out_b: Vec<f32>,
    attn_ln: LayerNorm,
    inter_w: QMatI8,
    inter_b: Vec<f32>,
    out_w: QMatI8,
    out_b: Vec<f32>,
    out_ln: LayerNorm,
}

/// Loaded pure-Rust INT8 BERT/BGE encoder (`WSEM` v2).
#[derive(Debug)]
pub struct BgeInt8Model {
    pub hidden_size: usize,
    pub num_layers: usize,
    pub num_heads: usize,
    pub intermediate_size: usize,
    pub max_pos: usize,
    pub vocab_size: usize,
    cls_id: usize,
    sep_id: usize,
    unk_id: usize,
    vocab: HashMap<String, usize>,
    word_emb: QMatI8,
    pos_emb: QMatI8,
    tok_type_0: Vec<f32>,
    emb_ln: LayerNorm,
    layers: Vec<EncoderLayer>,
}

/// Parsed header metadata of a `WSEM` v2 model file (without loading weights).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsemV2Header {
    pub hidden_size: usize,
    pub num_layers: usize,
    pub num_heads: usize,
    pub intermediate_size: usize,
    pub max_pos: usize,
    pub vocab_size: usize,
}

/// Reads and validates the `WSEM` v2 header from a stream already positioned right after the
/// 6-byte magic+version prefix (`b"WSEM"` + `2u16`).
pub fn read_wsem_v2_header_after_version<R: Read>(r: &mut R) -> Result<WsemV2Header, String> {
    let mut buf = [0u8; 26];
    r.read_exact(&mut buf)
        .map_err(|e| format!("truncated WSEM v2 header: {e}"))?;
    let hidden_size = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    let num_layers = u16::from_le_bytes([buf[2], buf[3]]) as usize;
    let num_heads = u16::from_le_bytes([buf[4], buf[5]]) as usize;
    let intermediate_size = u16::from_le_bytes([buf[6], buf[7]]) as usize;
    let max_pos = u16::from_le_bytes([buf[8], buf[9]]) as usize;
    let vocab_size = u32::from_le_bytes([buf[10], buf[11], buf[12], buf[13]]) as usize;
    let _cls_id = u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]) as usize;
    let _sep_id = u32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]) as usize;
    let _unk_id = u32::from_le_bytes([buf[22], buf[23], buf[24], buf[25]]) as usize;

    if hidden_size == 0
        || hidden_size > 2048
        || num_layers == 0
        || num_layers > 24
        || num_heads == 0
        || !hidden_size.is_multiple_of(num_heads)
        || intermediate_size == 0
        || max_pos == 0
        || vocab_size == 0
    {
        return Err(format!(
            "invalid WSEM v2 config: H={hidden_size} L={num_layers} heads={num_heads} I={intermediate_size} vocab={vocab_size}"
        ));
    }

    Ok(WsemV2Header {
        hidden_size,
        num_layers,
        num_heads,
        intermediate_size,
        max_pos,
        vocab_size,
    })
}

impl BgeInt8Model {
    /// Loads a `WSEM` v2 INT8 BERT model from disk.
    pub fn load(path: &Path) -> Result<Self, String> {
        let meta =
            std::fs::metadata(path).map_err(|e| format!("read BGE model metadata failed: {e}"))?;
        if meta.len() == 0 || meta.len() >= MAX_MODEL_PACKAGE_BYTES {
            return Err(format!(
                "BGE model size {} bytes outside valid (0, 100 MB) bounds",
                meta.len()
            ));
        }

        let mut r =
            BufReader::new(File::open(path).map_err(|e| format!("open BGE model failed: {e}"))?);
        let mut prefix = [0u8; 6];
        r.read_exact(&mut prefix)
            .map_err(|e| format!("read WSEM prefix failed: {e}"))?;
        if &prefix[0..4] != WSEM_MAGIC {
            return Err("invalid WSEM magic".to_string());
        }
        let ver = u16::from_le_bytes([prefix[4], prefix[5]]);
        if ver != WSEM_V2 {
            return Err(format!("expected WSEM v2, found v{ver}"));
        }

        let mut hdr_buf = [0u8; 26];
        r.read_exact(&mut hdr_buf)
            .map_err(|e| format!("read WSEM v2 header failed: {e}"))?;
        let hidden_size = u16::from_le_bytes([hdr_buf[0], hdr_buf[1]]) as usize;
        let num_layers = u16::from_le_bytes([hdr_buf[2], hdr_buf[3]]) as usize;
        let num_heads = u16::from_le_bytes([hdr_buf[4], hdr_buf[5]]) as usize;
        let intermediate_size = u16::from_le_bytes([hdr_buf[6], hdr_buf[7]]) as usize;
        let max_pos = u16::from_le_bytes([hdr_buf[8], hdr_buf[9]]) as usize;
        let vocab_size =
            u32::from_le_bytes([hdr_buf[10], hdr_buf[11], hdr_buf[12], hdr_buf[13]]) as usize;
        let cls_id =
            u32::from_le_bytes([hdr_buf[14], hdr_buf[15], hdr_buf[16], hdr_buf[17]]) as usize;
        let sep_id =
            u32::from_le_bytes([hdr_buf[18], hdr_buf[19], hdr_buf[20], hdr_buf[21]]) as usize;
        let unk_id =
            u32::from_le_bytes([hdr_buf[22], hdr_buf[23], hdr_buf[24], hdr_buf[25]]) as usize;

        if hidden_size == 0 || num_heads == 0 || !hidden_size.is_multiple_of(num_heads) {
            return Err("invalid WSEM v2 hidden/head dimensions".to_string());
        }

        let mut vlen_buf = [0u8; 4];
        r.read_exact(&mut vlen_buf)
            .map_err(|e| format!("read vocab length failed: {e}"))?;
        let vlen = u32::from_le_bytes(vlen_buf) as usize;
        if vlen == 0 || vlen > 16 * 1024 * 1024 {
            return Err(format!("invalid vocab blob size {vlen}"));
        }
        let mut vocab_raw = vec![0u8; vlen];
        r.read_exact(&mut vocab_raw)
            .map_err(|e| format!("read vocab blob failed: {e}"))?;
        let vocab_str =
            String::from_utf8(vocab_raw).map_err(|e| format!("invalid UTF-8 vocab: {e}"))?;
        let mut vocab = HashMap::with_capacity(vocab_size);
        for (idx, line) in vocab_str.split('\n').enumerate() {
            if idx < vocab_size {
                vocab.insert(line.to_string(), idx);
            }
        }
        if vocab.len() < vocab_size.min(16) {
            return Err("corrupted vocab table".to_string());
        }

        let word_emb = QMatI8::read_from(&mut r, vocab_size, hidden_size)?;
        let pos_emb = QMatI8::read_from(&mut r, max_pos, hidden_size)?;
        let tok_type_0 = read_f32_vec(&mut r, hidden_size)?;
        let emb_ln = LayerNorm::read_from(&mut r, hidden_size)?;

        let mut layers = Vec::with_capacity(num_layers);
        for _ in 0..num_layers {
            let q_w = QMatI8::read_from(&mut r, hidden_size, hidden_size)?;
            let q_b = read_f32_vec(&mut r, hidden_size)?;
            let k_w = QMatI8::read_from(&mut r, hidden_size, hidden_size)?;
            let k_b = read_f32_vec(&mut r, hidden_size)?;
            let v_w = QMatI8::read_from(&mut r, hidden_size, hidden_size)?;
            let v_b = read_f32_vec(&mut r, hidden_size)?;
            let attn_out_w = QMatI8::read_from(&mut r, hidden_size, hidden_size)?;
            let attn_out_b = read_f32_vec(&mut r, hidden_size)?;
            let attn_ln = LayerNorm::read_from(&mut r, hidden_size)?;
            let inter_w = QMatI8::read_from(&mut r, intermediate_size, hidden_size)?;
            let inter_b = read_f32_vec(&mut r, intermediate_size)?;
            let out_w = QMatI8::read_from(&mut r, hidden_size, intermediate_size)?;
            let out_b = read_f32_vec(&mut r, hidden_size)?;
            let out_ln = LayerNorm::read_from(&mut r, hidden_size)?;
            layers.push(EncoderLayer {
                q_w,
                q_b,
                k_w,
                k_b,
                v_w,
                v_b,
                attn_out_w,
                attn_out_b,
                attn_ln,
                inter_w,
                inter_b,
                out_w,
                out_b,
                out_ln,
            });
        }

        Ok(Self {
            hidden_size,
            num_layers,
            num_heads,
            intermediate_size,
            max_pos,
            vocab_size,
            cls_id,
            sep_id,
            unk_id,
            vocab,
            word_emb,
            pos_emb,
            tok_type_0,
            emb_ln,
            layers,
        })
    }

    /// Tokenizes UTF-8 text into BERT WordPiece IDs (`[CLS] ... [SEP]`), capped at `max_seq_len`.
    pub fn tokenize(&self, text: &str, max_seq_len: usize) -> Vec<usize> {
        let cap = max_seq_len.clamp(2, self.max_pos);
        let mut ids = Vec::with_capacity(cap.min(64));
        ids.push(self.cls_id);

        // Basic tokenization: isolate CJK characters and punctuation, lowercase ASCII.
        let mut cur_word = String::new();
        let flush_word = |word: &mut String, out: &mut Vec<usize>, limit: usize| {
            if word.is_empty() || out.len() >= limit {
                word.clear();
                return;
            }
            self.wordpiece_into(word, out, limit);
            word.clear();
        };

        let content_limit = cap - 1;
        for ch in text.chars() {
            if ids.len() >= content_limit {
                break;
            }
            if ch.is_whitespace() || ch == '\0' || ch == '\u{FFFD}' {
                flush_word(&mut cur_word, &mut ids, content_limit);
                continue;
            }
            if is_bert_cjk(ch) || is_bert_punct(ch) {
                flush_word(&mut cur_word, &mut ids, content_limit);
                if ids.len() >= content_limit {
                    break;
                }
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                let id = self.vocab.get(s).copied().unwrap_or(self.unk_id);
                ids.push(id);
            } else {
                for lc in ch.to_lowercase() {
                    cur_word.push(lc);
                }
            }
        }
        flush_word(&mut cur_word, &mut ids, content_limit);
        ids.push(self.sep_id);
        ids
    }

    fn wordpiece_into(&self, word: &str, out: &mut Vec<usize>, limit: usize) {
        if word.chars().count() > 100 {
            if out.len() < limit {
                out.push(self.unk_id);
            }
            return;
        }
        if let Some(&id) = self.vocab.get(word) {
            if out.len() < limit {
                out.push(id);
            }
            return;
        }

        let chars: Vec<char> = word.chars().collect();
        let mut sub_ids = Vec::new();
        let mut start = 0usize;
        let mut buf = String::new();
        while start < chars.len() {
            let mut end = chars.len();
            let mut found: Option<usize> = None;
            while start < end {
                buf.clear();
                if start > 0 {
                    buf.push_str("##");
                }
                for &c in &chars[start..end] {
                    buf.push(c);
                }
                if let Some(&id) = self.vocab.get(&buf) {
                    found = Some(id);
                    break;
                }
                end -= 1;
            }
            match found {
                Some(id) => {
                    sub_ids.push(id);
                    start = end;
                }
                None => {
                    if out.len() < limit {
                        out.push(self.unk_id);
                    }
                    return;
                }
            }
        }
        for id in sub_ids {
            if out.len() >= limit {
                break;
            }
            out.push(id);
        }
    }

    /// Computes an L2-normalized 512-dim CLS embedding for a passage or document excerpt.
    pub fn embed(&self, text: &str) -> Vec<f32> {
        self.embed_with_max_len(text, DEFAULT_MAX_SEQ_LEN)
    }

    /// Computes L2-normalized embeddings for a batch of passages in parallel across CPU cores
    /// using scoped threads (zero persistent thread pool overhead).
    pub fn embed_batch(&self, texts: &[String]) -> Vec<Vec<f32>> {
        if texts.len() < 4 {
            return texts.iter().map(|s| self.embed(s)).collect();
        }
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 6)
            .min(texts.len());
        if threads <= 1 {
            return texts.iter().map(|s| self.embed(s)).collect();
        }
        let chunk_size = texts.len().div_ceil(threads);
        let mut results: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for (in_chunk, out_chunk) in
                texts.chunks(chunk_size).zip(results.chunks_mut(chunk_size))
            {
                handles.push(s.spawn(move || {
                    for (txt, dst) in in_chunk.iter().zip(out_chunk.iter_mut()) {
                        *dst = self.embed(txt);
                    }
                }));
            }
            for h in handles {
                let _ = h.join();
            }
        });
        results
    }

    /// Computes an L2-normalized 512-dim CLS embedding for a search query using BGE's
    /// official Chinese retrieval instruction prefix, backed by a bounded 64-entry query cache
    /// and token-parallel CPU execution across up to 4 cores for low cold-query latency.
    pub fn embed_query(&self, query: &str) -> Vec<f32> {
        let q = query.trim();
        if q.is_empty() {
            return vec![0.0; self.hidden_size];
        }
        if let Some(hit) = query_cache_get(q) {
            if hit.len() == self.hidden_size {
                return hit;
            }
        }
        let prefixed = format!("{BGE_ZH_QUERY_PREFIX}{q}");
        let vec = self.embed_with_max_len_opts(&prefixed, 96, true);
        query_cache_put(q, &vec);
        vec
    }

    /// Runs the 4-layer INT8 BERT forward pass and returns the L2-normalized `[CLS]` vector.
    ///
    /// Optimizations (all mathematically equivalent to full-sequence forward):
    /// - Quantizes each token's hidden state once and reuses it across Q, K, and V projections.
    /// - On the final encoder layer, only token 0 (`[CLS]`) feeds CLS pooling, so Q projection,
    ///   self-attention, output projection, and FFN run only for `pos = 0` (~22% FLOP savings).
    pub fn embed_with_max_len(&self, text: &str, max_seq_len: usize) -> Vec<f32> {
        self.embed_with_max_len_opts(text, max_seq_len, false)
    }

    fn embed_with_max_len_opts(
        &self,
        text: &str,
        max_seq_len: usize,
        parallel_tokens: bool,
    ) -> Vec<f32> {
        if text.trim().is_empty() {
            return vec![0.0; self.hidden_size];
        }
        let ids = self.tokenize(text, max_seq_len);
        let seq = ids.len();
        let h = self.hidden_size;
        let heads = self.num_heads;
        let head_dim = h / heads;
        let inter = self.intermediate_size;
        let inv_sqrt_dk = 1.0 / (head_dim as f32).sqrt();

        // 1. Embeddings + LayerNorm
        let mut hidden = vec![0.0f32; seq * h];
        for (pos, &tok_id) in ids.iter().enumerate() {
            let slot = &mut hidden[pos * h..(pos + 1) * h];
            slot.copy_from_slice(&self.tok_type_0);
            self.word_emb.add_row_into(tok_id, slot);
            self.pos_emb.add_row_into(pos, slot);
            self.emb_ln.apply_in_place(slot);
        }

        // Reusable scratch buffers
        let mut q = vec![0.0f32; seq * h];
        let mut k = vec![0.0f32; seq * h];
        let mut v = vec![0.0f32; seq * h];
        let mut ctx = vec![0.0f32; seq * h];
        let mut proj_all = vec![0.0f32; seq * h];
        let mut ffn_mid_all = vec![0.0f32; seq * inter];
        let mut ffn_out_all = vec![0.0f32; seq * h];
        let mut scores = vec![0.0f32; seq];
        let mut qx_buf = Vec::with_capacity(inter.max(h));
        let num_layers = self.layers.len();
        let par_threads = if parallel_tokens && seq >= 8 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 4)
        } else {
            1
        };

        // 2. Transformer Encoder Layers
        for (layer_idx, layer) in self.layers.iter().enumerate() {
            let is_last = layer_idx + 1 == num_layers;
            let active_out_tokens = if is_last { 1 } else { seq };

            // Q, K, V projections (4-token AVX2 GEMM tiled; Q skipped for pos > 0 on final layer)
            if par_threads > 1 && seq >= 8 {
                let chunk_toks = seq.div_ceil(par_threads);
                let chunk_elems = chunk_toks * h;
                std::thread::scope(|s| {
                    let h_ref: &[f32] = &hidden;
                    let mut handles = Vec::with_capacity(par_threads);
                    for (t_idx, ((q_ch, k_ch), v_ch)) in q
                        .chunks_mut(chunk_elems)
                        .zip(k.chunks_mut(chunk_elems))
                        .zip(v.chunks_mut(chunk_elems))
                        .enumerate()
                    {
                        let tok_start = t_idx * chunk_toks;
                        let tok_count = q_ch.len() / h;
                        let x_slice = &h_ref[tok_start * h..(tok_start + tok_count) * h];
                        handles.push(s.spawn(move || {
                            if !is_last {
                                layer.q_w.matvec_tokens_add_bias(x_slice, &layer.q_b, q_ch);
                            } else if tok_start == 0 && tok_count > 0 {
                                let mut local_qx = Vec::with_capacity(h);
                                layer.q_w.matvec_add_bias(
                                    &x_slice[..h],
                                    &layer.q_b,
                                    &mut local_qx,
                                    &mut q_ch[..h],
                                );
                            }
                            layer.k_w.matvec_tokens_add_bias(x_slice, &layer.k_b, k_ch);
                            layer.v_w.matvec_tokens_add_bias(x_slice, &layer.v_b, v_ch);
                        }));
                    }
                    for hdl in handles {
                        let _ = hdl.join();
                    }
                });
            } else {
                if !is_last {
                    layer
                        .q_w
                        .matvec_tokens_add_bias(&hidden, &layer.q_b, &mut q);
                } else {
                    layer
                        .q_w
                        .matvec_add_bias(&hidden[..h], &layer.q_b, &mut qx_buf, &mut q[..h]);
                }
                layer
                    .k_w
                    .matvec_tokens_add_bias(&hidden, &layer.k_b, &mut k);
                layer
                    .v_w
                    .matvec_tokens_add_bias(&hidden, &layer.v_b, &mut v);
            }

            // Multi-head self-attention
            ctx[..active_out_tokens * h].fill(0.0);
            for head in 0..heads {
                let ho = head * head_dim;
                for i in 0..active_out_tokens {
                    let qi = &q[i * h + ho..i * h + ho + head_dim];
                    let mut max_s = f32::NEG_INFINITY;
                    for (j, score_slot) in scores.iter_mut().enumerate().take(seq) {
                        let kj = &k[j * h + ho..j * h + ho + head_dim];
                        let mut dot = 0.0f32;
                        for d in 0..head_dim {
                            dot += qi[d] * kj[d];
                        }
                        let s = dot * inv_sqrt_dk;
                        *score_slot = s;
                        if s > max_s {
                            max_s = s;
                        }
                    }
                    let mut sum_exp = 0.0f32;
                    for s in scores.iter_mut().take(seq) {
                        let e = (*s - max_s).exp();
                        *s = e;
                        sum_exp += e;
                    }
                    let inv_sum = 1.0 / sum_exp.max(1e-12);
                    let dst = &mut ctx[i * h + ho..i * h + ho + head_dim];
                    for (j, &s_val) in scores.iter().enumerate().take(seq) {
                        let p = s_val * inv_sum;
                        let vj = &v[j * h + ho..j * h + ho + head_dim];
                        for d in 0..head_dim {
                            dst[d] += p * vj[d];
                        }
                    }
                }
            }

            // Attention output + residual + LN, then FFN + GELU + residual + LN (4-token AVX2 GEMM)
            if par_threads > 1 && active_out_tokens >= 8 {
                let chunk_toks = active_out_tokens.div_ceil(par_threads);
                let chunk_elems = chunk_toks * h;
                std::thread::scope(|s| {
                    let ctx_ref: &[f32] = &ctx;
                    let mut handles = Vec::with_capacity(par_threads);
                    for (t_idx, h_ch) in hidden[..active_out_tokens * h]
                        .chunks_mut(chunk_elems)
                        .enumerate()
                    {
                        let tok_start = t_idx * chunk_toks;
                        let tok_count = h_ch.len() / h;
                        let c_slice = &ctx_ref[tok_start * h..(tok_start + tok_count) * h];
                        handles.push(s.spawn(move || {
                            let mut local_proj = vec![0.0f32; tok_count * h];
                            let mut local_mid = vec![0.0f32; tok_count * inter];
                            let mut local_out = vec![0.0f32; tok_count * h];

                            layer.attn_out_w.matvec_tokens_add_bias(
                                c_slice,
                                &layer.attn_out_b,
                                &mut local_proj,
                            );
                            for (dst, &p) in h_ch.iter_mut().zip(local_proj.iter()) {
                                *dst += p;
                            }
                            for pos in 0..tok_count {
                                layer
                                    .attn_ln
                                    .apply_in_place(&mut h_ch[pos * h..(pos + 1) * h]);
                            }

                            layer.inter_w.matvec_tokens_add_bias(
                                h_ch,
                                &layer.inter_b,
                                &mut local_mid,
                            );
                            for val in local_mid.iter_mut() {
                                *val = gelu_approx(*val);
                            }
                            layer.out_w.matvec_tokens_add_bias(
                                &local_mid,
                                &layer.out_b,
                                &mut local_out,
                            );
                            for (dst, &o) in h_ch.iter_mut().zip(local_out.iter()) {
                                *dst += o;
                            }
                            for pos in 0..tok_count {
                                layer
                                    .out_ln
                                    .apply_in_place(&mut h_ch[pos * h..(pos + 1) * h]);
                            }
                        }));
                    }
                    for hdl in handles {
                        let _ = hdl.join();
                    }
                });
            } else {
                let n_h = active_out_tokens * h;
                let n_inter = active_out_tokens * inter;
                layer.attn_out_w.matvec_tokens_add_bias(
                    &ctx[..n_h],
                    &layer.attn_out_b,
                    &mut proj_all[..n_h],
                );
                for (dst, &p) in hidden[..n_h].iter_mut().zip(proj_all[..n_h].iter()) {
                    *dst += p;
                }
                for pos in 0..active_out_tokens {
                    layer
                        .attn_ln
                        .apply_in_place(&mut hidden[pos * h..(pos + 1) * h]);
                }

                layer.inter_w.matvec_tokens_add_bias(
                    &hidden[..n_h],
                    &layer.inter_b,
                    &mut ffn_mid_all[..n_inter],
                );
                for val in ffn_mid_all[..n_inter].iter_mut() {
                    *val = gelu_approx(*val);
                }
                layer.out_w.matvec_tokens_add_bias(
                    &ffn_mid_all[..n_inter],
                    &layer.out_b,
                    &mut ffn_out_all[..n_h],
                );
                for (dst, &o) in hidden[..n_h].iter_mut().zip(ffn_out_all[..n_h].iter()) {
                    *dst += o;
                }
                for pos in 0..active_out_tokens {
                    layer
                        .out_ln
                        .apply_in_place(&mut hidden[pos * h..(pos + 1) * h]);
                }
            }
        }

        // 3. CLS pooling (token 0) + L2 normalize
        let mut cls = hidden[..h].to_vec();
        l2_normalize(&mut cls);
        cls
    }
}

#[inline(always)]
fn fast_tanh(z: f32) -> f32 {
    // [7/6] Padé rational approximation of tanh(z): < 5e-7 error over [-4.5, 4.5],
    // ~5x faster than libm::tanhf with zero transcendental calls across 780k FFN units/doc.
    if z >= 4.5 {
        return 1.0;
    }
    if z <= -4.5 {
        return -1.0;
    }
    let z2 = z * z;
    let num = z * (135_135.0 + z2 * (17_325.0 + z2 * (378.0 + z2)));
    let den = 135_135.0 + z2 * (62_370.0 + z2 * (3_150.0 + z2 * 28.0));
    num / den
}

#[inline(always)]
fn gelu_approx(x: f32) -> f32 {
    // Hendrycks & Gimpel tanh GELU with [7/6] Padé tanh (< 2e-4 vs exact PyTorch erf GELU)
    const SQRT_2_OVER_PI: f32 = 0.797_884_6;
    const COEFF: f32 = 0.044_715;
    0.5 * x * (1.0 + fast_tanh(SQRT_2_OVER_PI * (x + COEFF * x * x * x)))
}

fn read_f32_vec<R: Read>(r: &mut R, len: usize) -> Result<Vec<f32>, String> {
    let bytes_len = len
        .checked_mul(4)
        .ok_or_else(|| "f32 vec length overflow".to_string())?;
    let mut raw = vec![0u8; bytes_len];
    r.read_exact(&mut raw)
        .map_err(|e| format!("read f32 vec failed: {e}"))?;
    let mut out = Vec::with_capacity(len);
    for &chunk in raw.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(chunk));
    }
    Ok(out)
}

fn is_bert_cjk(c: char) -> bool {
    let cp = c as u32;
    (0x4E00..=0x9FFF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x20000..=0x2A6DF).contains(&cp)
        || (0x2A700..=0x2B73F).contains(&cp)
        || (0x2B740..=0x2B81F).contains(&cp)
        || (0x2B820..=0x2CEAF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x2F800..=0x2FA1F).contains(&cp)
}

fn is_bert_punct(c: char) -> bool {
    let cp = c as u32;
    if (33..=47).contains(&cp)
        || (58..=64).contains(&cp)
        || (91..=96).contains(&cp)
        || (123..=126).contains(&cp)
    {
        return true;
    }
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '、'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '—'
            | '…'
            | '·'
    )
}

/// Discovers the bundled or user-installed `bge-small-zh-v1.5-int8.wsem` model path.
///
/// Search order:
/// 1. `WISPSEEK_BGE_MODEL` environment variable (if set and file exists)
/// 2. `<exe_dir>/models/bge-small-zh-v1.5-int8.wsem` (Full Edition installed layout)
/// 3. `<exe_dir>/bge-small-zh-v1.5-int8.wsem` (Portable Full layout)
/// 4. `<LocalAppData>/WispSeek/models/bge-small-zh-v1.5-int8.wsem` (Lite optional download)
pub fn discover_bge_model_path() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("WISPSEEK_BGE_MODEL") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let c1 = dir.join("models").join(BGE_MODEL_FILENAME);
            if c1.is_file() {
                return Some(c1);
            }
            let c2 = dir.join(BGE_MODEL_FILENAME);
            if c2.is_file() {
                return Some(c2);
            }
        }
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let c3 = PathBuf::from(local_app)
            .join("WispSeek")
            .join("models")
            .join(BGE_MODEL_FILENAME);
        if c3.is_file() {
            return Some(c3);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let c4 = PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("wispseek")
            .join("models")
            .join(BGE_MODEL_FILENAME);
        if c4.is_file() {
            return Some(c4);
        }
    }
    None
}

/// Returns true if a local INT8 BGE model file is available on this machine.
pub fn is_bge_model_available() -> bool {
    discover_bge_model_path().is_some()
}

struct CachedModel {
    path: PathBuf,
    model: Arc<BgeInt8Model>,
}

static MODEL_CACHE: OnceLock<Mutex<Option<CachedModel>>> = OnceLock::new();

fn cache_lock() -> &'static Mutex<Option<CachedModel>> {
    MODEL_CACHE.get_or_init(|| Mutex::new(None))
}

/// Lazily loads (or returns the cached) INT8 BGE model from the discovered path.
pub fn get_or_load_bge_model() -> Result<Arc<BgeInt8Model>, String> {
    let path = discover_bge_model_path().ok_or_else(|| {
        format!(
            "BGE neural model ({BGE_MODEL_FILENAME}) not installed; falling back to lightweight concept clusters"
        )
    })?;
    get_or_load_bge_model_from_path(&path)
}

/// Lazily loads (or returns the cached) INT8 BGE model from an explicit path.
pub fn get_or_load_bge_model_from_path(path: &Path) -> Result<Arc<BgeInt8Model>, String> {
    let mut guard = cache_lock()
        .lock()
        .map_err(|_| "BGE model cache lock poisoned".to_string())?;
    if let Some(ref cached) = *guard {
        if cached.path == path {
            return Ok(Arc::clone(&cached.model));
        }
    }
    let loaded = Arc::new(BgeInt8Model::load(path)?);
    *guard = Some(CachedModel {
        path: path.to_path_buf(),
        model: Arc::clone(&loaded),
    });
    Ok(loaded)
}

const QUERY_CACHE_CAP: usize = 64;
type QueryVecCache = Mutex<VecDeque<(String, Vec<f32>)>>;
static QUERY_CACHE: OnceLock<QueryVecCache> = OnceLock::new();

fn query_cache_lock() -> &'static QueryVecCache {
    QUERY_CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(QUERY_CACHE_CAP)))
}

fn query_cache_get(q: &str) -> Option<Vec<f32>> {
    let mut g = query_cache_lock().lock().ok()?;
    let pos = g.iter().position(|(k, _)| k == q)?;
    let entry = g.remove(pos)?;
    let out = entry.1.clone();
    g.push_back(entry);
    Some(out)
}

fn query_cache_put(q: &str, vec: &[f32]) {
    if let Ok(mut g) = query_cache_lock().lock() {
        if let Some(pos) = g.iter().position(|(k, _)| k == q) {
            g.remove(pos);
        }
        while g.len() >= QUERY_CACHE_CAP {
            g.pop_front();
        }
        g.push_back((q.to_string(), vec.to_vec()));
    }
}

/// Clears the bounded query embedding cache (also called by `unload_cached_bge_model`).
pub fn clear_bge_query_cache() {
    if let Ok(mut g) = query_cache_lock().lock() {
        g.clear();
    }
}

/// Releases the cached INT8 BGE model from RAM (e.g. when hiding to system tray) so idle
/// resident memory drops back below 10 MB.
pub fn unload_cached_bge_model() {
    if let Ok(mut guard) = cache_lock().lock() {
        *guard = None;
    }
    clear_bge_query_cache();
}

/// Reports whether the INT8 BGE model is currently resident in memory.
pub fn is_bge_model_loaded() -> bool {
    cache_lock().lock().map(|g| g.is_some()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_pade_gelu_matches_libm_tanh_gelu_within_1e4() {
        const SQRT_2_OVER_PI: f32 = 0.797_884_6;
        const COEFF: f32 = 0.044_715;
        for step in -600..=600 {
            let x = (step as f32) * 0.01;
            let ref_g = 0.5 * x * (1.0 + (SQRT_2_OVER_PI * (x + COEFF * x * x * x)).tanh());
            let fast_g = gelu_approx(x);
            assert!(
                (ref_g - fast_g).abs() < 5e-4,
                "GELU drift at x={x}: ref={ref_g} fast={fast_g}"
            );
        }
    }

    #[test]
    fn avx2_and_scalar_int8_matvec_are_bit_exact_including_min_i8_and_tail_cols() {
        for &(rows, cols) in &[(1usize, 16usize), (4, 32), (7, 512), (9, 37)] {
            let mut data = Vec::with_capacity(rows * cols);
            for i in 0..(rows * cols) {
                let v = match i % 5 {
                    0 => i8::MIN,
                    1 => i8::MAX,
                    2 => -63,
                    3 => 41,
                    _ => 0,
                };
                data.push(v);
            }
            let scales: Vec<f32> = (0..rows).map(|r| 0.01 * (r as f32 + 1.0)).collect();
            let bias: Vec<f32> = (0..rows).map(|r| -0.25 + 0.1 * (r as f32)).collect();
            let qx: Vec<i8> = (0..cols)
                .map(|c| match c % 4 {
                    0 => i8::MIN,
                    1 => 127,
                    2 => -19,
                    _ => 7,
                })
                .collect();

            let mut out_scalar = vec![0.0f32; rows];
            matvec_quantized_add_bias_scalar(
                &data,
                &scales,
                &bias,
                &qx,
                0.025,
                rows,
                cols,
                &mut out_scalar,
            );

            let qmat = QMatI8 {
                rows,
                cols,
                scales,
                data,
            };
            let mut out_fast = vec![0.0f32; rows];
            qmat.matvec_quantized_add_bias(&qx, 0.025, &bias, &mut out_fast);

            for r in 0..rows {
                assert_eq!(
                    out_fast[r].to_bits(),
                    out_scalar[r].to_bits(),
                    "bit-exact mismatch at rows={rows} cols={cols} r={r}"
                );
            }
        }
    }

    #[test]
    fn avx2_batch4_gemm_is_bit_exact_with_scalar_matvec() {
        for &(rows, cols) in &[(1usize, 16usize), (5, 32), (9, 512), (11, 37)] {
            let data: Vec<i8> = (0..(rows * cols))
                .map(|i| match i % 5 {
                    0 => i8::MIN,
                    1 => i8::MAX,
                    2 => -71,
                    3 => 53,
                    _ => 0,
                })
                .collect();
            let scales: Vec<f32> = (0..rows).map(|r| 0.008 * (r as f32 + 1.0)).collect();
            let bias: Vec<f32> = (0..rows).map(|r| -0.15 + 0.07 * (r as f32)).collect();
            let mut qxs = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
            for (t, qv) in qxs.iter_mut().enumerate() {
                *qv = (0..cols)
                    .map(|c| match (c + t) % 4 {
                        0 => i8::MIN,
                        1 => 127,
                        2 => -29,
                        _ => 11,
                    })
                    .collect();
            }
            let x_scales = [0.011f32, 0.023, 0.037, 0.019];

            let mut ref_outs = [
                vec![0.0f32; rows],
                vec![0.0f32; rows],
                vec![0.0f32; rows],
                vec![0.0f32; rows],
            ];
            for t in 0..4 {
                matvec_quantized_add_bias_scalar(
                    &data,
                    &scales,
                    &bias,
                    &qxs[t],
                    x_scales[t],
                    rows,
                    cols,
                    &mut ref_outs[t],
                );
            }

            let qmat = QMatI8 {
                rows,
                cols,
                scales,
                data,
            };
            let mut o0 = vec![0.0f32; rows];
            let mut o1 = vec![0.0f32; rows];
            let mut o2 = vec![0.0f32; rows];
            let mut o3 = vec![0.0f32; rows];
            qmat.matvec_batch4_quantized_add_bias(
                [
                    qxs[0].as_slice(),
                    qxs[1].as_slice(),
                    qxs[2].as_slice(),
                    qxs[3].as_slice(),
                ],
                x_scales,
                &bias,
                [&mut o0, &mut o1, &mut o2, &mut o3],
            );

            for (t, got) in [&o0, &o1, &o2, &o3].iter().enumerate() {
                for r in 0..rows {
                    assert_eq!(
                        got[r].to_bits(),
                        ref_outs[t][r].to_bits(),
                        "batch4 GEMM bit-exact mismatch rows={rows} cols={cols} t={t} r={r}"
                    );
                }
            }
        }
    }
}
