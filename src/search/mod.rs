//! Local search over mirrored Jira issues (and optionally markdown docs).
//!
//! Tier 1: SQLite FTS5 + BM25. Tier 2 (`embeddings` feature): vectors in a plain table,
//! brute-force cosine, fused with BM25 by reciprocal rank fusion.

pub mod adf;
pub mod db;
pub mod docs;
pub mod embed;
pub mod query;

pub use db::{Entry, Hit, Index, IndexStats, Kind};

#[cfg(test)]
mod tests;
