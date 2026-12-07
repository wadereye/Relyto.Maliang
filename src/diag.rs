//! 启动与卡顿诊断埋点(只在设了 `MALIANG_DIAG` 时工作)。
//!
//! 用途是把「启动后到底发生了什么」变成可读的时间线:各阶段耗时、
//! 视图重建耗时、帧间隔、扫描起止、写锁等待。日志落在数据目录
//! `diag.log`,与索引服务自己的 `index-service.log` 分开。
//!
//! 默认全关:`enabled()` 为假时所有入口都是几条原子读,不进 IO。

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// 埋点总开关(设了 `MALIANG_DIAG` 且非 "0" 时打开)。
static ENABLED: AtomicBool = AtomicBool::new(false);
/// 进程启动时刻:所有时间戳都相对它,便于和外部日志对齐。
static T0: OnceLock<Instant> = OnceLock::new();
/// 日志文件(打不开时恒为 None,埋点自动降级为无操作)。
static FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
/// 已写出行数:超过上限就停止追加,免得吃满数据盘。
static LINES: AtomicU64 = AtomicU64::new(0);
/// 行数上限。
const MAX_LINES: u64 = 200_000;

/// 打开埋点;重复调用无副作用。数据目录这时可能还没建,失败就静默降级。
pub fn init() {
    if std::env::var_os("MALIANG_DIAG").is_none() {
        return;
    }
    ENABLED.store(true, Ordering::Relaxed);
    let _ = T0.set(Instant::now());
    let path = crate::db::data_dir().join("diag.log");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    let _ = FILE.set(Mutex::new(f));
}

/// 埋点是否开着(调用方可用它跳过取数)。
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 距进程启动的毫秒数;未 `init` 时返回 0。
fn elapsed_ms() -> u64 {
    T0.get()
        .map(|t| t.elapsed().as_millis() as u64)
        .unwrap_or(0)
}

/// 写一行带相对时刻的日志。`args` 按顺序拼在事件名后面。
pub fn log(event: &str, detail: &str) {
    if !enabled() {
        return;
    }
    if LINES.fetch_add(1, Ordering::Relaxed) >= MAX_LINES {
        return;
    }
    let stamp = chrono::Local::now().format("%H:%M:%S%.3f");
    let line = format!("[{stamp}] +{:<7} {} {}\n", elapsed_ms(), event, detail);
    let cell = FILE.get();
    if let Some(g) = cell {
        let mut g = g.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.as_mut() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
    }
}

/// 一条带起止耗时的事件:`note` 里可写自己的上下文。
pub fn span(event: &str, ms: u128, note: &str) {
    log(event, &format!("{note} {ms}ms"));
}

/// 计时器:`Drop` 时自动落一条 `{name} <耗时>ms`。
pub struct Timer(&'static str, Instant);

/// 起一个计时器。
pub fn timer(name: &'static str) -> Timer {
    Timer(name, Instant::now())
}

impl Drop for Timer {
    fn drop(&mut self) {
        if enabled() {
            span(self.0, self.1.elapsed().as_millis(), "");
        }
    }
}