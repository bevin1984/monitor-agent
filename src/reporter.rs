//! 上报模块：ureq + rustls 推送 JSON，含超时重试与内存队列补传。

use crate::collector::MetricSnapshot;
use crate::config::Config;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::collections::VecDeque;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Reporter {
    agent: ureq::Agent,
    url: String,
    key: String,
    key_header: String,
    max_retries: u32,
    base_delay: Duration,
    queue: VecDeque<String>,
    max_items: usize,
    flush_batch: usize,
}

impl Reporter {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let agent = build_agent(cfg)?;
        Ok(Self {
            agent,
            url: cfg.server.url.clone(),
            key: cfg.server.key.clone(),
            key_header: cfg.server.key_header.clone(),
            max_retries: cfg.network_client.max_retries,
            base_delay: Duration::from_millis(cfg.network_client.retry_base_delay_ms),
            queue: VecDeque::new(),
            max_items: if cfg.retry_queue.enabled {
                cfg.retry_queue.max_items
            } else {
                0
            },
            flush_batch: cfg.retry_queue.flush_batch_size,
        })
    }

    /// 发送快照：瞬态失败且启用队列则入队等待补传；确定性失败（如 3xx/4xx）直接丢弃。
    pub fn send(&mut self, snapshot: &MetricSnapshot, stop: &AtomicBool) {
        let payload = match serde_json::to_string(snapshot) {
            Ok(s) => s,
            Err(e) => {
                log::error!("序列化快照失败: {e}");
                return;
            }
        };
        match self.post_with_retry(&payload, stop) {
            PostOutcome::Ok => self.drain_queue(stop),
            PostOutcome::NoRetry(_) => {
                // 确定性失败（如 401/403/404/3xx）不入队，避免毒丸污染补传队列
            }
            PostOutcome::Retry(_) => {
                // 正在退出：内存队列即将随进程销毁，不再入队
                if !stop.load(Ordering::SeqCst) && self.max_items > 0 {
                    if self.queue.len() >= self.max_items {
                        self.queue.pop_front();
                    }
                    self.queue.push_back(payload);
                    log::warn!("上报失败已入队补传（队列长度 {}）", self.queue.len());
                }
            }
        }
    }

    /// 当前队列长度（自监控/测试用）。
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    fn post_with_retry(&self, payload: &str, stop: &AtomicBool) -> PostOutcome {
        let mut delay = self.base_delay;
        let mut last_err = String::new();
        for attempt in 0..=self.max_retries {
            if stop.load(Ordering::SeqCst) {
                return PostOutcome::Retry("收到退出信号，中止上报".to_string());
            }
            match post_once(&self.agent, &self.url, &self.key_header, &self.key, payload) {
                PostOutcome::Ok => return PostOutcome::Ok,
                PostOutcome::NoRetry(msg) => {
                    log::error!("上报失败（不重试）: {msg}");
                    return PostOutcome::NoRetry(msg);
                }
                PostOutcome::Retry(msg) => {
                    last_err = msg;
                    if attempt < self.max_retries {
                        log::warn!("上报失败（第{}次，重试）: {last_err}", attempt + 1);
                        sleep_interruptible_ms(delay, stop);
                        delay = delay.saturating_mul(2);
                    } else {
                        log::error!("上报失败（重试耗尽）: {last_err}");
                    }
                }
            }
        }
        PostOutcome::Retry(last_err)
    }

    fn drain_queue(&mut self, stop: &AtomicBool) {
        let n = self.flush_batch.min(self.queue.len());
        for _ in 0..n {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let payload = match self.queue.pop_front() {
                Some(p) => p,
                None => break,
            };
            match post_once(&self.agent, &self.url, &self.key_header, &self.key, &payload) {
                PostOutcome::Ok => {}
                PostOutcome::NoRetry(msg) => {
                    log::warn!(
                        "补传条目被服务端永久拒绝，已丢弃: {msg}（剩余队列 {}）",
                        self.queue.len()
                    );
                }
                PostOutcome::Retry(msg) => {
                    self.queue.push_front(payload);
                    log::warn!(
                        "补传暂时失败，暂停本次补传: {msg}（剩余队列 {}）",
                        self.queue.len()
                    );
                    break;
                }
            }
        }
    }
}

/// 分段可中断 sleep，避免重试退避阻塞优雅退出。
fn sleep_interruptible_ms(d: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(200);
    let mut remaining = d;
    while remaining > Duration::ZERO {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let s = step.min(remaining);
        std::thread::sleep(s);
        remaining = remaining.saturating_sub(s);
    }
}

enum PostOutcome {
    Ok,
    Retry(String),
    NoRetry(String),
}

/// 纯函数：按 HTTP 状态码分类（便于单元测试）。
fn classify_http_status(code: u16) -> PostOutcome {
    match code {
        200..=299 => PostOutcome::Ok,
        408 | 429 => PostOutcome::Retry(format!("HTTP {code}")),
        300..=499 => PostOutcome::NoRetry(format!("HTTP {code}")),
        _ => PostOutcome::Retry(format!("HTTP {code}")),
    }
}

/// 读取并丢弃响应体（上限 64 KiB），确保 ureq 将 Keep-Alive 连接归还连接池。
/// 返回读取的字节数。
fn drain_response_body(resp: ureq::Response) -> usize {
    const MAX_DRAIN_BYTES: usize = 64 * 1024;
    let mut reader = resp.into_reader();
    let mut sink = [0u8; 4096];
    let mut total = 0usize;
    while total < MAX_DRAIN_BYTES {
        match reader.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    total
}

fn post_once(
    agent: &ureq::Agent,
    url: &str,
    key_header: &str,
    key: &str,
    payload: &str,
) -> PostOutcome {
    match agent
        .post(url)
        .set(key_header, key)
        .set("Content-Type", "application/json")
        .send_string(payload)
    {
        Ok(resp) => {
            let status = resp.status();
            drain_response_body(resp);
            classify_http_status(status)
        }
        Err(ureq::Error::Status(code, resp)) => {
            drain_response_body(resp);
            classify_http_status(code)
        }
        Err(ureq::Error::Transport(t)) => PostOutcome::Retry(format!("transport: {t}")),
    }
}

fn build_agent(cfg: &Config) -> anyhow::Result<ureq::Agent> {
    let req_timeout = Duration::from_secs(cfg.network_client.request_timeout_secs);
    let mut builder = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(cfg.network_client.connect_timeout_secs))
        .timeout_read(req_timeout)
        .timeout_write(req_timeout)
        .timeout(req_timeout);

    if cfg.server.tls_skip_verify {
        let tls = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerifier))
        .with_no_client_auth();
        builder = builder.tls_config(Arc::new(tls));
        log::warn!("已启用 tls_skip_verify（跳过证书校验，仅应急使用）");
    } else if !cfg.server.ca_bundle_path.is_empty() {
        let roots = load_ca_bundle(&cfg.server.ca_bundle_path)?;
        let tls = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        builder = builder.tls_config(Arc::new(tls));
    }
    // 否则用 ureq 默认（rustls + webpki-roots）
    Ok(builder.build())
}

fn load_ca_bundle(path: &str) -> anyhow::Result<RootCertStore> {
    use rustls::pki_types::pem::PemObject;
    let f = std::fs::File::open(path)?;
    let mut reader = BufReader::new(f);
    let mut roots = RootCertStore::empty();
    let mut added = 0;
    for cert in CertificateDer::pem_reader_iter(&mut reader) {
        roots.add(cert?)?;
        added += 1;
    }
    if added == 0 {
        anyhow::bail!("CA 文件 {path} 未解析出任何证书");
    }
    Ok(roots)
}

const SUPPORTED_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::RSA_PKCS1_SHA256,
    SignatureScheme::RSA_PKCS1_SHA384,
    SignatureScheme::RSA_PKCS1_SHA512,
    SignatureScheme::ECDSA_NISTP256_SHA256,
    SignatureScheme::ECDSA_NISTP384_SHA384,
    SignatureScheme::ECDSA_NISTP521_SHA512,
    SignatureScheme::RSA_PSS_SHA256,
    SignatureScheme::RSA_PSS_SHA384,
    SignatureScheme::RSA_PSS_SHA512,
    SignatureScheme::ED25519,
];

/// 应急用：跳过所有证书校验（仅 tls_skip_verify=true 时使用）。
#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        SUPPORTED_SCHEMES.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_status() {
        assert!(matches!(classify_http_status(200), PostOutcome::Ok));
        assert!(matches!(classify_http_status(204), PostOutcome::Ok));
        assert!(matches!(classify_http_status(301), PostOutcome::NoRetry(_)));
        assert!(matches!(classify_http_status(302), PostOutcome::NoRetry(_)));
        assert!(matches!(classify_http_status(307), PostOutcome::NoRetry(_)));
        assert!(matches!(classify_http_status(401), PostOutcome::NoRetry(_)));
        assert!(matches!(classify_http_status(404), PostOutcome::NoRetry(_)));
        assert!(matches!(classify_http_status(408), PostOutcome::Retry(_)));
        assert!(matches!(classify_http_status(429), PostOutcome::Retry(_)));
        assert!(matches!(classify_http_status(500), PostOutcome::Retry(_)));
        assert!(matches!(classify_http_status(502), PostOutcome::Retry(_)));
    }

    #[test]
    fn build_default_agent() {
        let cfg = Config::default();
        assert!(Reporter::new(&cfg).is_ok(), "默认配置应能构建 reporter");
    }

    // ---- 以下用本地 mock 接收端验证上报行为（真实 TCP + HTTP，无 TLS）----

    use crate::collector::Collector;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::thread::JoinHandle;

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";

    fn status(code: u16, reason: &str) -> String {
        format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\n\r\n")
    }

    /// 本地 mock 接收端：按脚本顺序返回原始 HTTP 应答（最后一条重复），统计请求数与 TCP 连接数。
    struct MockReceiver {
        url: String,
        hits: Arc<AtomicUsize>,
        conns: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        accept_thread: Option<JoinHandle<()>>,
    }

    impl MockReceiver {
        /// `script` 接收 mock 自身的 `host:port`，返回应答列表。
        fn start(script: impl FnOnce(&str) -> Vec<String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let url = format!("http://{addr}/report");
            let script = script(&addr.to_string());
            assert!(!script.is_empty());
            let hits = Arc::new(AtomicUsize::new(0));
            let conns = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (hits2, conns2, stop2) =
                (Arc::clone(&hits), Arc::clone(&conns), Arc::clone(&stop));
            let accept_thread = std::thread::spawn(move || {
                while !stop2.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            conns2.fetch_add(1, Ordering::SeqCst);
                            let (script, hits) = (script.clone(), Arc::clone(&hits2));
                            std::thread::spawn(move || serve_connection(stream, &script, &hits));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(2)),
                    }
                }
            });
            Self {
                url,
                hits,
                conns,
                stop,
                accept_thread: Some(accept_thread),
            }
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for MockReceiver {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(t) = self.accept_thread.take() {
                let _ = t.join();
            }
        }
    }

    /// 在一条连接上循环处理请求（支持 Keep-Alive），连接关闭或 5 秒无数据时退出。
    fn serve_connection(mut stream: TcpStream, script: &[String], hits: &AtomicUsize) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let header_end = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_length = head
                .lines()
                .filter_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .next()
                .unwrap_or(0);
            while buf.len() < header_end + content_length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let n = hits.fetch_add(1, Ordering::SeqCst);
            let resp = script[n.min(script.len() - 1)].as_str();
            // 应答头与应答体分两次发送并稍作停顿，模拟真实网络中二者分批到达：
            // 这样客户端必须读完响应体，连接才能复用，否则会另起一条连接
            let (head, body) = match resp.find("\r\n\r\n") {
                Some(pos) => (&resp[..pos + 4], &resp[pos + 4..]),
                None => (resp, ""),
            };
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            if !body.is_empty() {
                std::thread::sleep(Duration::from_millis(50));
                if stream.write_all(body.as_bytes()).is_err() {
                    return;
                }
            }
            buf.drain(..header_end + content_length);
        }
    }

    fn reporter(url: &str, max_retries: u32, base_delay_ms: u64) -> Reporter {
        let mut cfg = Config::default();
        cfg.server.url = url.to_string();
        cfg.server.key = "test-key".to_string();
        cfg.network_client.max_retries = max_retries;
        cfg.network_client.retry_base_delay_ms = base_delay_ms;
        cfg.validate().unwrap();
        Reporter::new(&cfg).unwrap()
    }

    fn snapshot() -> MetricSnapshot {
        Collector::new(&Config::default()).unwrap().collect()
    }

    #[test]
    fn success_reuses_keep_alive_connection() {
        let mock = MockReceiver::start(|_| vec![OK.to_string()]);
        let mut r = reporter(&mock.url, 0, 1);
        let stop = AtomicBool::new(false);
        for _ in 0..3 {
            r.send(&snapshot(), &stop);
        }
        assert_eq!(mock.hits(), 3);
        assert_eq!(r.queued(), 0);
        assert_eq!(
            mock.conns.load(Ordering::SeqCst),
            1,
            "响应体读完后应复用同一条 TCP 连接"
        );
    }

    #[test]
    fn redirect_is_not_followed_and_not_queued() {
        // 重定向目标指向 mock 自身：若被跟随，mock 会收到第二次请求
        let mock = MockReceiver::start(|addr| {
            vec![format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{addr}/other\r\nContent-Length: 0\r\n\r\n"
            )]
        });
        let mut r = reporter(&mock.url, 3, 1);
        let stop = AtomicBool::new(false);
        r.send(&snapshot(), &stop);
        assert_eq!(mock.hits(), 1, "3xx 不应重试，也不应跟随重定向");
        assert_eq!(r.queued(), 0, "确定性失败不应入队");
    }

    #[test]
    fn permanent_4xx_is_not_retried_or_queued() {
        let mock = MockReceiver::start(|_| vec![status(401, "Unauthorized")]);
        let mut r = reporter(&mock.url, 3, 1);
        let stop = AtomicBool::new(false);
        r.send(&snapshot(), &stop);
        assert_eq!(mock.hits(), 1);
        assert_eq!(r.queued(), 0);
    }

    #[test]
    fn transient_failure_retries_then_queues() {
        for resp in [status(500, "Internal Server Error"), status(429, "Too Many Requests")] {
            let mock = MockReceiver::start(|_| vec![resp]);
            let mut r = reporter(&mock.url, 2, 1);
            let stop = AtomicBool::new(false);
            r.send(&snapshot(), &stop);
            assert_eq!(mock.hits(), 3, "1 次首发 + 2 次重试");
            assert_eq!(r.queued(), 1, "瞬态失败耗尽重试后入队");
        }
    }

    #[test]
    fn queue_drains_after_recovery_and_drops_rejected_items() {
        let mock = MockReceiver::start(|_| {
            vec![
                status(500, "Internal Server Error"),
                status(500, "Internal Server Error"),
                status(500, "Internal Server Error"),
                OK.to_string(),
                status(410, "Gone"),
            ]
        });
        let mut r = reporter(&mock.url, 2, 1);
        let stop = AtomicBool::new(false);
        r.send(&snapshot(), &stop);
        assert_eq!((mock.hits(), r.queued()), (3, 1), "重试耗尽后入队");

        // 服务恢复：新数据 2xx，随后补传的旧数据被 410 永久拒绝 → 丢弃，不阻塞队列
        r.send(&snapshot(), &stop);
        assert_eq!(mock.hits(), 5, "新数据 1 次 + 补传 1 次");
        assert_eq!(r.queued(), 0);
    }

    #[test]
    fn stop_flag_interrupts_retry_backoff() {
        let mock = MockReceiver::start(|_| vec![status(503, "Service Unavailable")]);
        // 退避从 60s 起步：若不可中断，本测试会卡住
        let mut r = reporter(&mock.url, 5, 60_000);
        let stop = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&stop);
        let hits = Arc::clone(&mock.hits);
        std::thread::spawn(move || {
            // 等 mock 确实收到第一个请求再发退出信号：若信号抢在请求之前到达，
            // agent 会按设计直接放弃上报（0 次请求），断言就失去了判别力
            while hits.load(Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            setter.store(true, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        r.send(&snapshot(), &stop);
        // 退避时长是 60 秒：若不可中断，这里至少要等满 60 秒。上限取一半并留出余量，
        // 以免在 qemu 等慢速模拟环境里（多线程调度慢）误报
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "退避应被退出信号打断"
        );
        assert_eq!(mock.hits(), 1);
        assert_eq!(r.queued(), 0, "退出中不应再入队");
    }

    #[test]
    fn drain_body_reads_to_end_with_cap() {
        let resp = ureq::Response::new(200, "OK", "{\"ok\":true}").unwrap();
        assert_eq!(drain_response_body(resp), 11);

        let big = "x".repeat(200_000);
        let resp = ureq::Response::new(200, "OK", &big).unwrap();
        let n = drain_response_body(resp);
        assert!(
            (64 * 1024..=64 * 1024 + 4096).contains(&n),
            "超过上限应停止读取，实际 {n}"
        );
    }
}
