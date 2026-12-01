//! 给图形界面用的两条机器可读输出：进度行、计划指纹。
//!
//! 只有带 `--progress` 时才输出，命令行用户永远看不到这些行。
//! 前缀故意用不可能出现在正常输出里的字符串，界面按前缀整行截走。

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

pub const PROGRESS_TAG: &str = "@@PROGRESS@@";
pub const PLAN_TAG: &str = "@@PLAN@@";

static ON: AtomicBool = AtomicBool::new(false);
/// 上一次发出的百分比桶（0..=200）。用它节流，而不是对 done 取模——
/// 复制 4GB 文件时 done 每次只涨 1MiB，取模几乎永远撞不上，进度条还是不动。
static LAST_BUCKET: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_DONE: AtomicU64 = AtomicU64::new(u64::MAX);
/// 「具体到某个文件」的进度行单独限速：最多约 8 行/秒。
static DETAIL_START: OnceLock<Instant> = OnceLock::new();
static LAST_DETAIL_MS: AtomicU64 = AtomicU64::new(0);

pub fn enable(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// 按「个数」报进度（扫描、体检步骤、建目录）。
///
/// `done` 必须真的递增——它只喂这一行和界面上的进度条，不参与任何统计，
/// 所以少加一次不会影响结果，只是进度条不动（这类退化测试是盯着的）。
pub fn progress(done: usize, total: usize, label: &str) {
    emit(done as u64, total as u64, label, "个");
}

/// 按「字节」报进度。复制大文件时一个文件就有几 GB，按个数报会一直停在 0%。
pub fn progress_bytes(done: u64, total: u64, label: &str) {
    emit(done, total, label, "B");
}

/// 体检这类会逐个文件处理的命令用：标签里带上当前文件名，但按时间限速，
/// 不会因为几千个文件把管道刷爆。进度条本身仍按 done/total 走。
pub fn detail(done: u64, total: u64, label: &str) {
    if !enabled() || total == 0 {
        return;
    }
    let now = DETAIL_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64;
    let last = LAST_DETAIL_MS.load(Ordering::Relaxed);
    // last == 0 表示本次第一条，必须先发出来
    if last != 0 && done < total && now.saturating_sub(last) < 120 {
        return;
    }
    // now 可能是 0（启动不足 1ms），存成 1，避免下一次又把 0 当成"还没发过"
    LAST_DETAIL_MS.store(now.max(1), Ordering::Relaxed);
    write_line(done, total, label, "个");
}

fn write_line(done: u64, total: u64, label: &str, unit: &str) {
    let mut out = std::io::stdout();
    let _ = writeln!(
        out,
        "{}\t{}\t{}\t{}\t{}",
        PROGRESS_TAG, done, total, label, unit
    );
    let _ = out.flush();
}

/// 节流到最多约 200 次，避免几万个文件（或每 MB 一次的大文件）把管道刷爆。
fn emit(done: u64, total: u64, label: &str, unit: &str) {
    if !enabled() || total == 0 {
        return;
    }
    let bucket = (done as u128 * 200 / total as u128) as u64;
    let same = bucket == LAST_BUCKET.load(Ordering::Relaxed)
        && done == LAST_DONE.load(Ordering::Relaxed);
    if same || (done < total && bucket == LAST_BUCKET.load(Ordering::Relaxed)) {
        return;
    }
    LAST_BUCKET.store(bucket, Ordering::Relaxed);
    LAST_DONE.store(done, Ordering::Relaxed);
    write_line(done, total, label, unit);
}

/// 把计划指纹交给图形界面（同样只在 `--progress` 时输出）。
pub fn announce_plan(token: &str) {
    if !enabled() {
        return;
    }
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}\t{}", PLAN_TAG, token);
    let _ = out.flush();
}
