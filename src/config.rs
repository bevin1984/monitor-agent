//! 配置加载与校验。所有字段带默认值（向前兼容），支持环境变量覆盖。

use anyhow::{bail, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

/// 自定义 machine_id 的长度：与系统 machine-id 等长（32 位十六进制），不足或超出都视为配置错误。
const MACHINE_ID_LEN: usize = 32;

/// 顶层配置。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub agent: AgentConfig,
    pub network_client: NetworkClientConfig,
    pub retry_queue: RetryQueueConfig,
    pub collect: CollectConfig,
    pub logging: LoggingConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub url: String,
    pub key: String,
    /// 携带 key 的请求头名称。
    pub key_header: String,
    /// 信任的企业 CA PEM 文件路径；留空则用内置公共 CA。
    pub ca_bundle_path: String,
    /// 应急跳过证书校验（不推荐）。
    pub tls_skip_verify: bool,
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            url: "https://your-receiver.example.com/data/server".to_string(),
            key: "CHANGE_ME".to_string(),
            key_header: "X-Monitor-Key".to_string(),
            ca_bundle_path: String::new(),
            tls_skip_verify: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// 采集推送频率（分钟）。
    pub interval_minutes: u64,
    /// 服务器自定义标识；为空时回退 hostname。
    pub label: String,
    /// 自定义机器标识；非空时作为上报的 host.machine_id，为空时取系统 /etc/machine-id。
    pub machine_id: String,
}
impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            interval_minutes: 1,
            label: String::new(),
            machine_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NetworkClientConfig {
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
}
impl Default for NetworkClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout_secs: 5,
            request_timeout_secs: 15,
            max_retries: 3,
            retry_base_delay_ms: 500,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RetryQueueConfig {
    pub enabled: bool,
    pub max_items: usize,
    pub flush_batch_size: usize,
}
impl Default for RetryQueueConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_items: 60,
            flush_batch_size: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CollectConfig {
    pub cpu: bool,
    pub memory: bool,
    pub load: bool,
    pub process: bool,
    pub connections: bool,
    pub host: bool,
    pub disks: DiskFilterConfig,
    pub disk_io: DiskIoFilterConfig,
    pub network: NetworkFilterConfig,
}
impl Default for CollectConfig {
    fn default() -> Self {
        Self {
            cpu: true,
            memory: true,
            load: true,
            process: true,
            connections: true,
            host: true,
            disks: DiskFilterConfig::default(),
            disk_io: DiskIoFilterConfig::default(),
            network: NetworkFilterConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DiskFilterConfig {
    pub enabled: bool,
    pub mountpoint_blocklist: Vec<String>,
    pub fstype_blocklist: Vec<String>,
}
impl Default for DiskFilterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mountpoint_blocklist: Vec::new(),
            fstype_blocklist: [
                "proc", "sysfs", "devtmpfs", "devfs", "tmpfs", "tmp", "overlay", "squashfs",
                "cgroup", "cgroup2", "mqueue", "hugetlbfs", "autofs", "rpc_pipefs",
                "fuse.gvfsd-fuse", "none",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DiskIoFilterConfig {
    pub enabled: bool,
    pub device_blocklist: Vec<String>,
}
impl Default for DiskIoFilterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            device_blocklist: vec![
                "loop*".to_string(),
                "ram*".to_string(),
                // eMMC 的启动分区与安全存储（RPMB）分区，不承载业务读写（嵌入式设备常见）
                "mmcblk*boot*".to_string(),
                "mmcblk*rpmb".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NetworkFilterConfig {
    pub enabled: bool,
    pub interface_blocklist: Vec<String>,
}
impl Default for NetworkFilterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interface_blocklist: vec![
                "lo".to_string(),
                // CAN 总线接口，不承载 IP 流量
                "can*".to_string(),
                // 内核加载隧道模块时自建的占位接口，默认不承载流量
                "tunl*".to_string(),
                "sit*".to_string(),
                "ip*vti*".to_string(),
                "ip6tnl*".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
}
impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "warn".to_string(),
        }
    }
}

impl Config {
    /// 从 TOML 文件加载；文件缺失则用默认值；随后用环境变量覆盖部分字段。
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let mut cfg = if path.as_ref().exists() {
            let text = std::fs::read_to_string(&path)?;
            // 仅输出错误摘要，避免 toml_edit 的 Display 回显可能包含 key 的原始配置行
            toml::from_str::<Config>(&text)
                .map_err(|e| anyhow::anyhow!("解析配置文件失败: {}", e.message()))?
        } else {
            // 日志在配置加载之后才初始化，"配置文件缺失"的提示由调用方输出
            Config::default()
        };
        cfg.apply_env();
        cfg.finalize()
    }

    /// 规范化（去掉 url/key/machine_id 首尾空白）并校验。
    fn finalize(mut self) -> Result<Self> {
        self.server.url = self.server.url.trim().to_string();
        self.server.key = self.server.key.trim().to_string();
        self.agent.machine_id = self.agent.machine_id.trim().to_string();
        self.validate()?;
        Ok(self)
    }

    /// 环境变量覆盖（便于编排/容器注入）。优先级高于配置文件。
    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("MONITOR_AGENT_SERVER_URL") {
            if !v.trim().is_empty() {
                self.server.url = v;
            }
        }
        if let Ok(v) = std::env::var("MONITOR_AGENT_KEY") {
            if !v.trim().is_empty() {
                self.server.key = v;
            }
        }
        if let Ok(v) = std::env::var("MONITOR_AGENT_LABEL") {
            self.agent.label = v;
        }
        if let Ok(v) = std::env::var("MONITOR_AGENT_MACHINE_ID") {
            if !v.trim().is_empty() {
                self.agent.machine_id = v;
            }
        }
        if let Ok(v) = std::env::var("MONITOR_AGENT_INTERVAL_MINUTES") {
            match v.trim().parse::<u64>() {
                Ok(n) => self.agent.interval_minutes = n,
                Err(_) => eprintln!(
                    "警告: 环境变量 MONITOR_AGENT_INTERVAL_MINUTES 值无效（{v:?}），已忽略"
                ),
            }
        }
    }

    /// 基础格式校验（不强制 key，key 校验由运行模式决定）。
    pub fn validate(&self) -> Result<()> {
        let url = self.server.url.trim();
        if url.is_empty() {
            bail!("server.url 不能为空");
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("server.url 必须以 http:// 或 https:// 开头");
        }
        if self.agent.interval_minutes == 0 || self.agent.interval_minutes > 1440 {
            bail!("agent.interval_minutes 必须在 1..=1440 之间");
        }
        // 留空表示未配置（回退系统 machine-id）；配置了则必须正好 32 个字符
        let len = self.agent.machine_id.chars().count();
        if !self.agent.machine_id.is_empty() && len != MACHINE_ID_LEN {
            bail!("agent.machine_id 长度必须为 {MACHINE_ID_LEN} 个字符（当前 {len} 个）");
        }
        if self.network_client.connect_timeout_secs == 0 {
            bail!("network_client.connect_timeout_secs 必须 >= 1");
        }
        if self.network_client.request_timeout_secs == 0 {
            bail!("network_client.request_timeout_secs 必须 >= 1");
        }
        if self.network_client.max_retries > 10 {
            bail!("network_client.max_retries 过大（需 <= 10）");
        }
        if self.network_client.retry_base_delay_ms > 60_000 {
            bail!("network_client.retry_base_delay_ms 过大（需 <= 60000）");
        }
        if self.retry_queue.enabled && self.retry_queue.flush_batch_size == 0 {
            bail!("retry_queue.flush_batch_size 必须 >= 1");
        }
        Ok(())
    }

    /// 编译采集过滤规则。
    pub fn compiled_filters(&self) -> Result<CompiledFilters> {
        CompiledFilters::from_config(&self.collect)
    }
}

/// 预编译的过滤规则集合。
#[derive(Debug)]
pub struct CompiledFilters {
    pub mountpoint_block: GlobSet,
    pub fstype_block: HashSet<String>,
    pub device_block: GlobSet,
    pub interface_block: GlobSet,
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(Glob::new(p)?);
    }
    Ok(b.build()?)
}

impl CompiledFilters {
    pub fn from_config(c: &CollectConfig) -> Result<Self> {
        Ok(Self {
            mountpoint_block: build_globset(&c.disks.mountpoint_blocklist)?,
            fstype_block: c.disks.fstype_blocklist.iter().cloned().collect(),
            device_block: build_globset(&c.disk_io.device_blocklist)?,
            interface_block: build_globset(&c.network.interface_blocklist)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_values() {
        let c = Config::default();
        assert_eq!(c.server.key_header, "X-Monitor-Key");
        assert_eq!(c.server.key, "CHANGE_ME");
        assert_eq!(c.agent.interval_minutes, 1);
        assert!(c.retry_queue.enabled);
        assert!(c.collect.cpu);
        assert!(c.collect.disks.enabled);
        assert!(c.collect.network.interface_blocklist.contains(&"lo".to_string()));
        assert!(c.collect.network.interface_blocklist.contains(&"can*".to_string()));
        assert!(c.collect.disks.fstype_blocklist.contains(&"tmpfs".to_string()));
        assert!(c.collect.disk_io.device_blocklist.contains(&"mmcblk*boot*".to_string()));
    }

    #[test]
    fn parse_overrides() {
        let toml = r#"
[server]
url = "https://example.com/api"
key = "abc123"

[agent]
interval_minutes = 5
label = "web-01"

[collect.network]
interface_blocklist = ["lo", "docker*", "veth*"]
"#;
        let c: Config = toml::from_str(toml).unwrap();
        assert_eq!(c.server.url, "https://example.com/api");
        assert_eq!(c.server.key, "abc123");
        assert_eq!(c.agent.interval_minutes, 5);
        assert_eq!(c.agent.label, "web-01");
        assert_eq!(c.collect.network.interface_blocklist.len(), 3);
        // 未指定的字段保留默认
        assert!(c.collect.cpu);
    }

    #[test]
    fn validate_bad_url() {
        let mut c = Config::default();
        c.server.url = "ftp://x".into();
        assert!(c.validate().is_err());
        c.server.url = "".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_zero_interval() {
        let mut c = Config::default();
        c.agent.interval_minutes = 0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn glob_compile_and_match() {
        let c = Config::default();
        let f = c.compiled_filters().unwrap();
        assert!(f.interface_block.is_match("lo"));
        assert!(!f.interface_block.is_match("eth0"));
        assert!(f.device_block.is_match("loop0"));
        assert!(!f.device_block.is_match("sda"));
        assert!(f.fstype_block.contains("tmpfs"));
    }

    #[test]
    fn default_blocklists_cover_embedded_interfaces() {
        let f = Config::default().compiled_filters().unwrap();

        // CAN 总线接口与内核自建的隧道占位接口被排除
        for name in ["can0", "can1", "tunl0", "sit0", "ip_vti0", "ip6_vti0", "ip6tnl0"] {
            assert!(f.interface_block.is_match(name), "{name} 应在默认网卡黑名单里");
        }
        // 承载真实流量的网卡保留：物理口、无线、USB、ZeroTier
        for name in [
            "eth0",
            "eth1",
            "ens18",
            "usb0",
            "wlan0",
            "wlan1",
            "ztif3px77s",
            "docker0",
        ] {
            assert!(!f.interface_block.is_match(name), "{name} 不应被默认排除");
        }

        // eMMC 启动分区与 RPMB 分区被排除，eMMC 本体与其他磁盘保留
        for name in ["mmcblk0boot0", "mmcblk0boot1", "mmcblk0rpmb"] {
            assert!(f.device_block.is_match(name), "{name} 应在默认设备黑名单里");
        }
        for name in ["mmcblk0", "mmcblk1", "sda", "nvme0n1", "vda", "dm-0"] {
            assert!(!f.device_block.is_match(name), "{name} 不应被默认排除");
        }
    }

    #[test]
    fn validate_bounds() {
        let mut c = Config::default();
        assert!(c.validate().is_ok());

        c.agent.interval_minutes = 1441;
        assert!(c.validate().is_err(), "采集间隔上限 1440 分钟");
        c.agent.interval_minutes = 1;

        c.network_client.connect_timeout_secs = 0;
        assert!(c.validate().is_err());
        c.network_client.connect_timeout_secs = 5;

        c.network_client.request_timeout_secs = 0;
        assert!(c.validate().is_err());
        c.network_client.request_timeout_secs = 15;

        c.network_client.max_retries = 11;
        assert!(c.validate().is_err());
        c.network_client.max_retries = 3;

        c.network_client.retry_base_delay_ms = 60_001;
        assert!(c.validate().is_err());
        c.network_client.retry_base_delay_ms = 500;

        c.retry_queue.flush_batch_size = 0;
        assert!(c.validate().is_err(), "启用补传队列时批量必须 >= 1");
        c.retry_queue.enabled = false;
        assert!(c.validate().is_ok(), "未启用队列时不校验批量");
    }

    #[test]
    fn finalize_trims_url_and_key() {
        let toml = r#"
[server]
url = "  https://example.com/api  "
key = "  abc123  "
"#;
        let c: Config = toml::from_str(toml).unwrap();
        let c = c.finalize().unwrap();
        assert_eq!(c.server.url, "https://example.com/api");
        assert_eq!(c.server.key, "abc123");
    }

    #[test]
    fn machine_id_defaults_to_empty_and_override_is_trimmed() {
        // 未配置 → 空串（由采集器回退到系统 machine-id）
        assert_eq!(Config::default().agent.machine_id, "");

        let toml = r#"
[agent]
machine_id = "  0123456789abcdef0123456789abcdef  "
"#;
        let c: Config = toml::from_str(toml).unwrap();
        let c = c.finalize().unwrap();
        assert_eq!(c.agent.machine_id, "0123456789abcdef0123456789abcdef");

        // 全是空白 → 规范化为空，等同未配置
        let c: Config = toml::from_str("[agent]\nmachine_id = \"   \"\n").unwrap();
        assert_eq!(c.finalize().unwrap().agent.machine_id, "");
    }

    #[test]
    fn validate_machine_id_length() {
        let mut c = Config::default();
        // 留空合法（回退系统 machine-id）
        assert!(c.validate().is_ok());

        c.agent.machine_id = "0".repeat(MACHINE_ID_LEN);
        assert!(c.validate().is_ok(), "正好 32 个字符");

        c.agent.machine_id = "0".repeat(MACHINE_ID_LEN - 1);
        let err = c.validate().unwrap_err().to_string();
        assert!(err.contains("32"), "31 个字符应被拒绝: {err}");

        c.agent.machine_id = "0".repeat(MACHINE_ID_LEN + 1);
        assert!(c.validate().is_err(), "33 个字符应被拒绝");
    }
}
