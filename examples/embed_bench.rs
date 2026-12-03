//! Embedding throughput probe: `cargo run --release --features embeddings --example embed_bench -- <issues_dir>`.
//! Env: N (rows), REPS, BATCH, SORT=1 (length-sort), MAXLEN, THREADS, EP (auto|cpu), TEXTMAX (chars per row), NOKAI=1.
//! Timings on a loaded host vary several-fold run to run: compare configs interleaved, best of REPS.
use std::time::Instant;

use fastembed::{AutoDevicePolicy, EmbeddingModel, TextEmbedding, TextInitOptions};
use jirasync::search::db::Entry;

fn env<T: std::str::FromStr>(k: &str) -> Option<T> {
    std::env::var(k).ok().and_then(|v| v.parse().ok())
}

fn main() {
    let dir = std::env::args().nth(1).expect("issues dir");
    let n: usize = env("N").unwrap_or(200);
    let textmax: usize = env("TEXTMAX").unwrap_or(1500);
    let mut texts: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.unwrap().path()).unwrap()).ok())
        .filter_map(|v| Entry::from_issue(&v))
        .map(|e| e.embed_text().chars().take(textmax).collect())
        .collect();
    texts.truncate(n);
    let mut lens: Vec<usize> = texts.iter().map(|t| t.chars().count()).collect();
    lens.sort();
    println!("chars p50={} p90={} max={}", lens[lens.len() / 2], lens[lens.len() * 9 / 10], lens[lens.len() - 1]);
    if env::<u8>("REPS") == Some(0) {
        return;
    }
    if env::<u8>("SORT") == Some(1) {
        texts.sort_by_key(|t| t.len());
    }
    let cache = std::env::var("XDG_CACHE_HOME").unwrap() + "/jirasync/models";
    let mut o = TextInitOptions::new(EmbeddingModel::BGESmallENV15Q).with_cache_dir(cache.into());
    if let Some(m) = env("MAXLEN") {
        o = o.with_max_length(m);
    }
    if let Some(t) = env("THREADS") {
        o = o.with_intra_threads(t);
    }
    if env::<String>("EP").as_deref() == Some("cpu") {
        o = o.with_auto_device(AutoDevicePolicy::PreferCPU);
    }
    if env::<u8>("NOKAI") == Some(1) {
        o = o.with_session_config("mlas.disable_kleidiai", "1");
    }
    let t0 = Instant::now();
    let mut m = TextEmbedding::try_new(o).unwrap();
    let load = t0.elapsed();
    let mut best = None;
    for _ in 0..env("REPS").unwrap_or(3) {
        let t1 = Instant::now();
        let v = m.embed(&texts, env("BATCH")).unwrap();
        let d = t1.elapsed();
        println!("  rep {d:.2?}");
        best = Some(best.map_or((d, v.len()), |(b, n): (std::time::Duration, usize)| (b.min(d), n)));
    }
    let (d, n) = best.unwrap();
    println!("rows={n} load={load:.2?} best_embed={d:.2?} per_row={:.1?}", d / n as u32);
}
