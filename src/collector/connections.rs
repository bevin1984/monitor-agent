//! TCP 连接数采集：/proc/net/tcp(+tcp6) 统计 established/time_wait/listen/total。

use anyhow::Result;
use serde::Serialize;
use std::io::{BufRead, BufReader};

#[derive(Debug, Clone, Serialize, Default)]
pub struct TcpMetrics {
    pub established: u64,
    pub time_wait: u64,
    pub listen: u64,
    pub total: u64,
}

#[inline]
fn count_tcp_line(line: &str, m: &mut TcpMetrics) {
    // 零分配提取第 4 列（索引 3）：01=ESTABLISHED, 06=TIME_WAIT, 0A=LISTEN
    let Some(st) = line.split_ascii_whitespace().nth(3) else {
        return;
    };
    m.total += 1;
    match st {
        "01" => m.established += 1,
        "06" => m.time_wait += 1,
        "0A" => m.listen += 1,
        _ => {}
    }
}

/// 解析 /proc/net/tcp 或 /proc/net/tcp6 文本（跳过表头，第 4 列为十六进制状态）。
/// 01=ESTABLISHED, 06=TIME_WAIT, 0A=LISTEN。
pub fn parse_tcp(text: &str) -> TcpMetrics {
    let mut m = TcpMetrics::default();
    for line in text.lines().skip(1) {
        count_tcp_line(line, &mut m);
    }
    m
}

/// 流式解析 /proc/net/tcp*，固定 16 KiB 缓冲复用单行，避免高连接数下 OOM。
fn read_tcp_file(path: &str, m: &mut TcpMetrics) -> Result<()> {
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::with_capacity(16 * 1024, file);
    let mut line = String::with_capacity(256);
    // 跳过表头
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        count_tcp_line(&line, m);
    }
    Ok(())
}

/// 合并 IPv4(/proc/net/tcp) 与 IPv6(/proc/net/tcp6)。
/// 单个文件缺失（如关闭 IPv6）时优雅降级；两个文件都不可读时返回错误。
pub fn read() -> Result<TcpMetrics> {
    let mut m = TcpMetrics::default();
    let mut any_ok = false;
    let mut last_err = None;
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        match read_tcp_file(path, &mut m) {
            Ok(()) => any_ok = true,
            Err(e) => last_err = Some((path, e)),
        }
    }
    if !any_ok {
        if let Some((path, e)) = last_err {
            return Err(e.context(format!("无法读取 {path}")));
        }
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tcp_sample() {
        let s = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:0016 00000000:0000 0A 0 0 00:00000000 0 0 0 0 1234 1 0 100 0 0 10 0\n\
   1: 0100007F:D4E2 0100007F:831F 01 0 0 00:00000000 0 0 0 0 1234 1 0 20 4 30 10 -1\n\
   2: 0100007F:1234 0100007F:5678 06 0 0 00:00000000 0 0 0 0 1234 1 0 20 4 30 10 -1\n";
        let m = parse_tcp(s);
        assert_eq!(m.listen, 1);
        assert_eq!(m.established, 1);
        assert_eq!(m.time_wait, 1);
        assert_eq!(m.total, 3);
    }

    #[test]
    fn read_from_proc() {
        if let Ok(m) = read() {
            // total 含所有状态，必不少于 established 子集
            assert!(m.total >= m.established);
        }
    }
}
