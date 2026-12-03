//! Embedding port, brute-force cosine, and reciprocal rank fusion.

use anyhow::Result;

pub trait Embedder: Send + Sync {
    /// Stable id stored with each vector; vectors from another model are ignored.
    fn model_id(&self) -> &str;
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}

pub fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

pub fn from_blob(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na.sqrt() * nb.sqrt()) }
}

/// Reciprocal rank fusion over ranked id lists (best first); returns ids by descending score.
pub fn rrf(lists: &[Vec<i64>], k: f64) -> Vec<(i64, f64)> {
    let mut score: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
    let mut order: Vec<i64> = Vec::new();
    for list in lists {
        for (rank, id) in list.iter().enumerate() {
            let e = score.entry(*id).or_insert_with(|| {
                order.push(*id);
                0.0
            });
            *e += 1.0 / (k + rank as f64 + 1.0);
        }
    }
    let mut out: Vec<(i64, f64)> = order.into_iter().map(|id| (id, score[&id])).collect();
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

#[cfg(feature = "embeddings")]
pub mod fast {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use anyhow::{Context, Result};
    use fastembed::{AutoDevicePolicy, EmbeddingModel, TextEmbedding, TextInitOptions};

    use super::Embedder;

    pub const MODEL_ID: &str = "bge-small-en-v1.5-q";
    /// Rows per ONNX run after length-sorting; small so padding stays near the real token count.
    const BATCH: usize = 8;
    /// Token cap matching `EMBED_TEXT_MAX` (800 chars) with headroom for identifiers that tokenize poorly.
    const MAX_TOKENS: usize = 256;

    pub struct FastEmbedder(Mutex<TextEmbedding>);

    pub fn cache_dir() -> PathBuf {
        if let Some(x) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(x).join("jirasync/models");
        }
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/jirasync/models")
    }

    /// `JIRASYNC_EMBED_THREADS` overrides; else half the cores, at most 6 (more threads did not help short sequences).
    fn intra_threads() -> usize {
        let env = std::env::var("JIRASYNC_EMBED_THREADS").ok().and_then(|v| v.parse().ok());
        env.unwrap_or_else(|| (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).clamp(1, 6))
    }

    impl FastEmbedder {
        /// Downloads the model into the XDG cache on first use.
        pub fn new() -> Result<Self> {
            let opts = TextInitOptions::new(EmbeddingModel::BGESmallENV15Q)
                .with_cache_dir(cache_dir())
                .with_show_download_progress(true)
                .with_max_length(MAX_TOKENS)
                .with_intra_threads(intra_threads())
                // Default auto-selection registers CoreML on macOS, which is slower than the CPU EP for this int8 model.
                .with_auto_device(AutoDevicePolicy::PreferCPU);
            Ok(Self(Mutex::new(TextEmbedding::try_new(opts).context("loading embedding model")?)))
        }
    }

    impl Embedder for FastEmbedder {
        fn model_id(&self) -> &str {
            MODEL_ID
        }
        /// Batches are formed over length-sorted rows: fastembed pads every batch to its longest row, so
        /// mixed lengths in one 256-row default batch cost several times the real token count.
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            let mut order: Vec<usize> = (0..texts.len()).collect();
            order.sort_by_key(|&i| texts[i].len());
            let mut out: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
            let mut m = self.0.lock().map_err(|_| anyhow::anyhow!("embedder lock poisoned"))?;
            for idx in order.chunks(BATCH) {
                let batch: Vec<&str> = idx.iter().map(|&i| texts[i].as_str()).collect();
                let vecs = m.embed(batch, Some(BATCH)).context("embedding failed")?;
                for (&i, v) in idx.iter().zip(vecs) {
                    out[i] = v;
                }
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_should_be_one_for_parallel_zero_for_orthogonal() {
        assert!((cosine(&[1.0, 2.0], &[2.0, 4.0]) - 1.0).abs() < 1e-6);
        assert_eq!(cosine(&[1.0, 0.0], &[0.0, 1.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
    }

    #[test]
    fn blob_should_round_trip() {
        let v = vec![0.5f32, -1.25, 3.0];
        assert_eq!(from_blob(&to_blob(&v)), v);
    }

    #[test]
    fn rrf_should_promote_items_ranked_well_in_both_lists() {
        let fused = rrf(&[vec![1, 2], vec![3, 2]], 60.0);
        let ids: Vec<i64> = fused.iter().map(|x| x.0).collect();
        assert_eq!(ids[0], 2, "{ids:?}");
        assert_eq!(ids.len(), 3);
    }
}
