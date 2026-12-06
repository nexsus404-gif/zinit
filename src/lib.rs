pub mod boot;
pub mod config;
pub mod graph;
pub mod ipc;
pub mod ringbuf;
pub mod storage;
pub mod supervisor;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
