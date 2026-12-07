//! 交互冷却闸门:后台派生任务取活前统一问这里。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// 交互后后台让出的时长。
const COOLDOWN: Duration = Duration::from_secs(2);
/// 启动静默期:首帧未稳时不让后台抢 CPU。
const STARTUP_QUIET: Duration = Duration::from_secs(2);

static T0: OnceLock<Instant> = OnceLock::new();
static LAST_INPUT_MS: AtomicU64 = AtomicU64::new(0);
static PREVIEW: AtomicBool = AtomicBool::new(false);

fn t0() -> Instant {
    *T0.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    t0().elapsed().as_millis() as u64
}

/// UI 线程:记一次用户输入(指针/键盘/滚轮)。
pub fn note_interaction() {
    LAST_INPUT_MS.store(now_ms(), Ordering::Relaxed);
}

/// 用户正在预览大图:派生任务降速但不全停。
pub fn set_preview(on: bool) {
    PREVIEW.store(on, Ordering::Relaxed);
}

/// 后台是否可取新活(全库补漏口径)。
pub fn idle() -> bool {
    let now = now_ms();
    if now < STARTUP_QUIET.as_millis() as u64 {
        return false;
    }
    let last = LAST_INPUT_MS.load(Ordering::Relaxed);
    now.saturating_sub(last) >= COOLDOWN.as_millis() as u64
}

/// 退避建议:冷却期给短睡,静默期给长睡。
pub fn backoff() -> Duration {
    if now_ms() < STARTUP_QUIET.as_millis() as u64 {
        Duration::from_millis(500)
    } else if PREVIEW.load(Ordering::Relaxed) {
        Duration::from_millis(300)
    } else {
        Duration::from_millis(200)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_closes_on_interaction() {
        note_interaction();
        assert!(!idle(), "刚交互完不放行");
    }
}
