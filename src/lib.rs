//! crate 根：库（给集成测试用）与二进制入口共用同一套模块。

pub mod archive;
pub mod cli;
pub mod config;
pub mod doctor;
pub mod fsops;
pub mod ingest;
pub mod naming;
pub mod newcmd;
pub mod plan;
pub mod progress;
pub mod sha256;
pub mod status;
pub mod timefmt;
pub mod ui;
