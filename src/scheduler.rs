//! 调度循环：周期采集 + 上报，SIGTERM/SIGINT 优雅退出。

use crate::collector::Collector;
use crate::config::Config;
use crate::reporter::Reporter;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn run(cfg: Config) -> anyhow::Result<()> {
    let mut collector = Collector::new(&cfg)?;
    let mut reporter = Reporter::new(&cfg)?;

    let stop = Arc::new(AtomicBool::new(false));
    flag::register(SIGTERM, Arc::clone(&stop))?;
    flag::register(SIGINT, Arc::clone(&stop))?;

    collector.warmup();
    log::info!(
        "monitor-agent 启动，采集间隔 {} 分钟，上报至 {}",
        cfg.agent.interval_minutes,
        cfg.server.url
    );

    let interval = Duration::from_secs(cfg.agent.interval_minutes.saturating_mul(60));
    let mut next_tick = Instant::now() + interval;
    loop {
        let now = Instant::now();
        if next_tick > now {
            sleep_interruptible(&(next_tick - now), &stop);
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let snapshot = collector.collect();
        reporter.send(&snapshot, &stop);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // 按绝对截止时间推进，若本次采集/上报耗时超过一个周期则从当前时间重新对齐
        let after = Instant::now();
        next_tick += interval;
        if next_tick <= after {
            next_tick = after + interval;
        }
    }
    let remaining = reporter.queued();
    if remaining > 0 {
        log::info!("monitor-agent 收到退出信号，已停止（未补传队列剩余 {remaining} 条）");
    } else {
        log::info!("monitor-agent 收到退出信号，已停止");
    }
    Ok(())
}

/// 分段 sleep，每秒检查停止标志，收到信号即返回。
fn sleep_interruptible(d: &Duration, stop: &AtomicBool) {
    let step = Duration::from_secs(1);
    let mut remaining = *d;
    while remaining > Duration::ZERO {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let s = step.min(remaining);
        std::thread::sleep(s);
        remaining = remaining.saturating_sub(s);
    }
}
