//! 主机元数据采集：hostname / machine-id / product_uuid / os-release / kernel / cpuinfo / uptime。

use anyhow::Result;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize)]
pub struct HostMetrics {
    pub hostname: String,
    /// 机器唯一标识（首选）：配置了 agent.machine_id 时为其值，否则为系统的 /etc/machine-id。
    /// 克隆镜像场景需注意去重。
    pub machine_id: String,
    /// DMI 产品 UUID（root 可读，作为 machine-id 重复时的辅助）。
    pub product_uuid: String,
    pub os: String,
    pub os_id: String,
    pub os_version: String,
    pub kernel: String,
    pub arch: String,
    pub cpu_model: String,
    pub cpu_cores: u64,
    pub uptime_secs: u64,
}

/// 有状态的主机元数据采集器：静态字段仅在启动时读取一次，每周期只刷新 uptime_secs。
pub struct HostCollector {
    /// 配置指定的 machine_id；为空表示使用系统值。
    machine_id_override: String,
    cached: Option<HostMetrics>,
}

impl HostCollector {
    /// `machine_id_override` 为空时上报系统的 machine-id，否则上报该值。
    pub fn new(machine_id_override: impl Into<String>) -> Self {
        Self {
            machine_id_override: machine_id_override.into(),
            cached: None,
        }
    }

    pub fn collect(&mut self) -> Result<HostMetrics> {
        let h = match &mut self.cached {
            Some(c) => {
                c.uptime_secs = parse_uptime().unwrap_or(0);
                c.clone()
            }
            None => {
                let mut fresh = read()?;
                fresh.machine_id = resolve_machine_id(&self.machine_id_override, || {
                    std::mem::take(&mut fresh.machine_id)
                });
                self.cached = Some(fresh.clone());
                fresh
            }
        };
        Ok(h)
    }
}

/// 决定上报的 machine_id：配置值（去空白后非空）优先，否则用系统值。
pub fn resolve_machine_id(configured: &str, system: impl FnOnce() -> String) -> String {
    let configured = configured.trim();
    if configured.is_empty() {
        system()
    } else {
        configured.to_string()
    }
}

pub fn read() -> Result<HostMetrics> {
    let hostname = read_first_line("/proc/sys/kernel/hostname").unwrap_or_default();
    let machine_id = read_first_line("/etc/machine-id")
        .or_else(|_| read_first_line("/var/lib/dbus/machine-id"))
        .unwrap_or_default();
    let product_uuid = read_first_line("/sys/class/dmi/id/product_uuid").unwrap_or_default();
    let (os, os_id, os_version) = parse_os_release().unwrap_or_default();
    let kernel = read_first_line("/proc/sys/kernel/osrelease").unwrap_or_default();
    let arch = std::env::consts::ARCH.to_string();
    let (cpu_model, cpu_cores) = parse_cpuinfo().unwrap_or((String::new(), 0));
    let uptime_secs = parse_uptime().unwrap_or(0);
    Ok(HostMetrics {
        hostname,
        machine_id,
        product_uuid,
        os,
        os_id,
        os_version,
        kernel,
        arch,
        cpu_model,
        cpu_cores,
        uptime_secs,
    })
}

fn read_first_line(path: &str) -> Result<String> {
    let s = std::fs::read_to_string(path)?;
    Ok(s.trim().to_string())
}

fn parse_os_release() -> Result<(String, String, String)> {
    let text = std::fs::read_to_string("/etc/os-release")?;
    let map = parse_osrelease_kv(&text);
    Ok((
        map.get("PRETTY_NAME").cloned().unwrap_or_default(),
        map.get("ID").cloned().unwrap_or_default(),
        map.get("VERSION_ID").cloned().unwrap_or_default(),
    ))
}

/// 解析 os-release 的 `KEY=value`（去掉值的引号）。
pub fn parse_osrelease_kv(text: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').to_string();
            m.insert(k.trim().to_string(), v);
        }
    }
    m
}

/// 解析 /proc/cpuinfo：首个 model name + processor 行数（逻辑核数）。
pub fn parse_cpuinfo() -> Result<(String, u64)> {
    let text = std::fs::read_to_string("/proc/cpuinfo")?;
    Ok(parse_cpuinfo_text(&text))
}

pub fn parse_cpuinfo_text(text: &str) -> (String, u64) {
    let mut model = String::new();
    let mut fallback_model = String::new();
    let mut cores = 0u64;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k == "model name" && model.is_empty() {
                model = v.to_string();
            } else if matches!(k, "Hardware" | "Model" | "Processor")
                && fallback_model.is_empty()
                && !v.is_empty()
            {
                fallback_model = v.to_string();
            }
            if k == "processor" {
                cores += 1;
            }
        }
    }
    if model.is_empty() {
        model = fallback_model;
    }
    (model, cores)
}

pub fn parse_uptime() -> Result<u64> {
    let text = std::fs::read_to_string("/proc/uptime")?;
    parse_uptime_text(&text)
}

pub fn parse_uptime_text(text: &str) -> Result<u64> {
    let first = text
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("/proc/uptime 为空"))?;
    let secs: f64 = first.parse()?;
    Ok(secs as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_osrelease_sample() {
        let s = "PRETTY_NAME=\"Anolis OS 8.10\"\nID=anolis\nVERSION_ID=\"8.10\"\n";
        let m = parse_osrelease_kv(s);
        assert_eq!(m.get("PRETTY_NAME").unwrap(), "Anolis OS 8.10");
        assert_eq!(m.get("ID").unwrap(), "anolis");
        assert_eq!(m.get("VERSION_ID").unwrap(), "8.10");
    }

    #[test]
    fn parse_cpuinfo_sample() {
        let s = "processor\t: 0\nmodel name\t: Intel(R) Xeon(R) CPU @ 2.70GHz\nprocessor\t: 1\nmodel name\t: Intel(R) Xeon(R) CPU @ 2.70GHz\n";
        let (model, cores) = parse_cpuinfo_text(s);
        assert_eq!(model, "Intel(R) Xeon(R) CPU @ 2.70GHz");
        assert_eq!(cores, 2);
    }

    #[test]
    fn parse_cpuinfo_fallback_model() {
        // ARM 平台没有 model name：依次回退到 Hardware / Model / Processor
        let arm = "processor\t: 0\nBogoMIPS\t: 48.00\nCPU part\t: 0xd03\n\
                   processor\t: 1\nCPU part\t: 0xd03\nHardware\t: BCM2835\nModel\t\t: Raspberry Pi 3\n";
        let (model, cores) = parse_cpuinfo_text(arm);
        assert_eq!(cores, 2);
        assert_eq!(model, "BCM2835");

        // x86 存在 model name 时不使用回退字段
        let x86 = "processor\t: 0\nmodel\t\t: 158\nmodel name\t: Intel(R) Xeon(R) CPU\n";
        assert_eq!(parse_cpuinfo_text(x86).0, "Intel(R) Xeon(R) CPU");
    }

    #[test]
    fn parse_uptime_sample() {
        let s = "1816988.60 72627289.64\n";
        assert_eq!(parse_uptime_text(s).unwrap(), 1816988);
    }

    #[test]
    fn resolve_machine_id_prefers_configured_value() {
        // 配置了非空值 → 用配置值（去掉首尾空白）
        assert_eq!(
            resolve_machine_id("  custom-id-01  ", || "system-id".to_string()),
            "custom-id-01"
        );
        // 未配置 / 全是空白 → 用系统值（系统值本身可能为空，原样保留）
        assert_eq!(
            resolve_machine_id("", || "system-id".to_string()),
            "system-id"
        );
        assert_eq!(
            resolve_machine_id("  \n", || "system-id".to_string()),
            "system-id"
        );
        assert_eq!(resolve_machine_id("", String::new), "");
    }

    #[test]
    fn host_collector_override_and_fallback() {
        let system = read().unwrap().machine_id;

        let mut with_override = HostCollector::new("custom-id-02");
        assert_eq!(with_override.collect().unwrap().machine_id, "custom-id-02");
        // 第二次采集走缓存，machine_id 保持为配置值
        assert_eq!(with_override.collect().unwrap().machine_id, "custom-id-02");

        let mut without_override = HostCollector::new("");
        assert_eq!(without_override.collect().unwrap().machine_id, system);

        let mut blank = HostCollector::new("  ");
        assert_eq!(blank.collect().unwrap().machine_id, system);
    }

    #[test]
    fn read_from_proc() {
        if let Ok(h) = read() {
            assert!(!h.hostname.is_empty());
            assert!(h.uptime_secs > 0 || h.uptime_secs == 0); // 仅验证不 panic
            assert!(!h.kernel.is_empty());
        }
    }
}
