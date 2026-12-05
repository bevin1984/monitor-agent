#![allow(dead_code)]

mod collector;
mod config;
mod reporter;
mod scheduler;

use clap::Parser;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(version, about = "Lightweight server resource monitoring agent")]
struct Args {
    /// 配置文件路径
    #[arg(long, default_value = "/etc/monitor-agent/config.toml")]
    config: String,
    /// 采集一次并把 JSON 打印到 stdout（不推送），用于调试与对接
    #[arg(long)]
    once: bool,
    /// 提高日志级别（-v info，-vv debug，-vvv trace）
    #[arg(short = 'v', long, action = clap::ArgAction::Count)]
    verbose: u8,
}

fn main() -> ExitCode {
    let args = Args::parse();
    if args.once {
        run_once(&args.config, args.verbose)
    } else {
        run_daemon(&args.config, args.verbose)
    }
}

/// 初始化日志：优先级 RUST_LOG > 命令行 -v > 配置文件 [logging] level > warn。
/// 默认将 ureq/rustls 限制为 warn，避免 debug 日志明文输出 X-Monitor-Key 请求头。
fn init_log(verbose: u8, config_level: Option<&str>) {
    let base_level = match verbose {
        0 => config_level
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("warn"),
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let default_filter = format!("{base_level},ureq=warn,rustls=warn");
    let env = env_logger::Env::default().default_filter_or(default_filter);
    let _ = env_logger::Builder::from_env(env)
        .format_timestamp_secs()
        .try_init();
}

fn run_once(config_path: &str, verbose: u8) -> ExitCode {
    let Some(cfg) = load_config(config_path, verbose) else {
        return ExitCode::FAILURE;
    };
    let mut collector = match collector::Collector::new(&cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("初始化采集器失败: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let snapshot = collector.collect();
    match serde_json::to_string_pretty(&snapshot) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("序列化失败: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// 加载配置并初始化日志；失败时向 stderr 输出错误并返回 None。
/// 日志级别来自配置文件的 [logging] level，所以日志必须在配置加载之后初始化，
/// "配置文件缺失"的提示也放在这里输出。
fn load_config(config_path: &str, verbose: u8) -> Option<config::Config> {
    let config_missing = !std::path::Path::new(config_path).exists();
    let cfg = match config::Config::load(config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("加载配置失败: {e:#}");
            return None;
        }
    };
    init_log(verbose, Some(&cfg.logging.level));
    if config_missing {
        log::warn!("配置文件 {config_path} 不存在，使用默认值");
    }
    Some(cfg)
}

fn run_daemon(config_path: &str, verbose: u8) -> ExitCode {
    let Some(cfg) = load_config(config_path, verbose) else {
        return ExitCode::FAILURE;
    };
    // 启动校验：常驻模式必须配置真实 key
    if cfg.server.key.is_empty() || cfg.server.key == "CHANGE_ME" {
        eprintln!(
            "server.key 未设置（仍为 CHANGE_ME 或空），拒绝运行。\
             请在配置文件或环境变量 MONITOR_AGENT_KEY 中设置。"
        );
        return ExitCode::FAILURE;
    }
    if cfg.server.url.starts_with("http://") {
        log::warn!(
            "server.url 使用明文 HTTP（{}），认证 key 与监控指标未加密，生产环境强烈建议改用 HTTPS",
            cfg.server.url
        );
    }
    match scheduler::run(cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("运行失败: {e:#}");
            ExitCode::FAILURE
        }
    }
}
