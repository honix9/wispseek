//! Pure-Rust offline INT8 BERT/BGE neural embedding inference engine (`WSEM` v2).
//!
//! Runs quantized `BAAI/bge-small-zh-v1.5` (4-layer BERT, 512-dim, ~22.9 MiB on disk)
//! with zero external DLLs, zero network calls, and lazy load / explicit unload so
//! tray idle memory stays under 10 MB.

use std::collections::HashMap;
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

        let mut max_abs = 0.0f32;
        for &v in x {
            let a = v.abs();
            if a > max_abs {
                max_abs = a;
            }
        }
        if max_abs < 1e-12 {
            out.copy_from_slice(bias);
            return;
        }
        let x_scale = max_abs / 127.0;
        let inv_x = 127.0 / max_abs;
        qx_buf.clear();
        qx_buf.reserve(self.cols);
        for &v in x {
            qx_buf.push((v * inv_x).round().clamp(-127.0, 127.0) as i8);
        }

        let qx = qx_buf.as_slice();
        let cols = self.cols;
        for r in 0..self.rows {
            let wrow = &self.data[r * cols..(r + 1) * cols];
            let acc = dot_i8_i32(qx, wrow);
            out[r] = bias[r] + (x_scale * self.scales[r]) * (acc as f32);
        }
    }
}

#[inline(always)]
fn dot_i8_i32(a: &[i8], b: &[i8]) -> i32 {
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

    /// Computes an L2-normalized 512-dim CLS embedding for a search query using BGE's
    /// official Chinese retrieval instruction prefix.
    pub fn embed_query(&self, query: &str) -> Vec<f32> {
        let q = query.trim();
        if q.is_empty() {
            return vec![0.0; self.hidden_size];
        }
        let prefixed = format!("{BGE_ZH_QUERY_PREFIX}{q}");
        self.embed_with_max_len(&prefixed, 96)
    }

    /// Runs the 4-layer INT8 BERT forward pass and returns the L2-normalized `[CLS]` vector.
    pub fn embed_with_max_len(&self, text: &str, max_seq_len: usize) -> Vec<f32> {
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
        let mut proj = vec![0.0f32; h];
        let mut ffn_mid = vec![0.0f32; inter];
        let mut ffn_out = vec![0.0f32; h];
        let mut scores = vec![0.0f32; seq];
        let mut qx_buf = Vec::with_capacity(inter.max(h));

        // 2. Transformer Encoder Layers
        for layer in &self.layers {
            for pos in 0..seq {
                let x = &hidden[pos * h..(pos + 1) * h];
                layer.q_w.matvec_add_bias(
                    x,
                    &layer.q_b,
                    &mut qx_buf,
                    &mut q[pos * h..(pos + 1) * h],
                );
                layer.k_w.matvec_add_bias(
                    x,
                    &layer.k_b,
                    &mut qx_buf,
                    &mut k[pos * h..(pos + 1) * h],
                );
                layer.v_w.matvec_add_bias(
                    x,
                    &layer.v_b,
                    &mut qx_buf,
                    &mut v[pos * h..(pos + 1) * h],
                );
            }

            // Multi-head self-attention
            ctx.fill(0.0);
            for head in 0..heads {
                let ho = head * head_dim;
                for i in 0..seq {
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

            // Attention output + residual + LN, then FFN + GELU + residual + LN
            for pos in 0..seq {
                let c_row = &ctx[pos * h..(pos + 1) * h];
                layer
                    .attn_out_w
                    .matvec_add_bias(c_row, &layer.attn_out_b, &mut qx_buf, &mut proj);
                let h_row = &mut hidden[pos * h..(pos + 1) * h];
                for d in 0..h {
                    h_row[d] += proj[d];
                }
                layer.attn_ln.apply_in_place(h_row);

                layer
                    .inter_w
                    .matvec_add_bias(h_row, &layer.inter_b, &mut qx_buf, &mut ffn_mid);
                for val in ffn_mid.iter_mut() {
                    *val = gelu_approx(*val);
                }
                layer
                    .out_w
                    .matvec_add_bias(&ffn_mid, &layer.out_b, &mut qx_buf, &mut ffn_out);
                for d in 0..h {
                    h_row[d] += ffn_out[d];
                }
                layer.out_ln.apply_in_place(h_row);
            }
        }

        // 3. CLS pooling (token 0) + L2 normalize
        let mut cls = hidden[..h].to_vec();
        l2_normalize(&mut cls);
        cls
    }
}

#[inline(always)]
fn gelu_approx(x: f32) -> f32 {
    // Hendrycks & Gimpel tanh GELU approximation (matches PyTorch erf GELU to < 2e-4)
    const SQRT_2_OVER_PI: f32 = 0.797_884_6;
    const COEFF: f32 = 0.044_715;
    0.5 * x * (1.0 + (SQRT_2_OVER_PI * (x + COEFF * x * x * x)).tanh())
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

/// Releases the cached INT8 BGE model from RAM (e.g. when hiding to system tray) so idle
/// resident memory drops back below 10 MB.
pub fn unload_cached_bge_model() {
    if let Ok(mut guard) = cache_lock().lock() {
        *guard = None;
    }
}

/// Reports whether the INT8 BGE model is currently resident in memory.
pub fn is_bge_model_loaded() -> bool {
    cache_lock().lock().map(|g| g.is_some()).unwrap_or(false)
}
