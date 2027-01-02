//! Core library for WispSeek, a lightweight local full-text search engine.

pub mod api;
pub mod backup;
pub mod bge_int8;
pub mod cjk_seg;
pub mod cli;
pub mod dedup;
pub mod diag;
pub mod diff;
pub mod disks;
pub mod errkind;
pub mod events;
pub mod extractor;
pub mod index;
pub mod mcp;
pub mod media;
pub mod power;
pub mod profiles;
pub mod query;
pub mod rerank;
pub mod scanner;
pub mod secrets;
pub mod subproc;
pub mod tokenizer;
pub mod updater;
pub mod usn;
pub mod watcher;
