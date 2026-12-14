//! 轻量 HTTP/1.1 客户端：TLS 走 rustls，默认校验证书、
//! 手动跟随 3xx、Range 请求与 keep-alive 复用。

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use url::{Position, Url};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme,
    StreamOwned,
};

/// 仅显式测试选项可关闭证书链/主机名校验；仍验证握手签名。
#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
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
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn base_config(insecure: bool) -> Arc<ClientConfig> {
    let cfg = if insecure {
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth()
    };
    Arc::new(cfg)
}

/// 每个任务独立维护连接。仅流本身持有强引用，避免历史连接残留或按旧句柄误关新连接。
#[derive(Default)]
pub struct Interrupt {
    stopped: AtomicBool,
    sockets: Mutex<Vec<Weak<TcpStream>>>,
}

impl Interrupt {
    fn check(&self) -> Result<(), String> {
        if self.stopped.load(Ordering::Acquire) {
            Err("网络任务已停止".into())
        } else {
            Ok(())
        }
    }

    fn register(&self, socket: &TcpStream) -> Result<Arc<TcpStream>, String> {
        let owned = Arc::new(
            socket
                .try_clone()
                .map_err(|e| format!("无法登记下载连接：{e}"))?,
        );
        let mut sockets = self.sockets.lock().unwrap();
        // 持锁复查：停止与登记并发时，连接要么被收集，要么在开始 I/O 前退出。
        self.check()?;
        sockets.retain(|s| s.strong_count() > 0);
        sockets.push(Arc::downgrade(&owned));
        Ok(owned)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let sockets = std::mem::take(&mut *self.sockets.lock().unwrap());
        for socket in sockets.into_iter().filter_map(|s| s.upgrade()) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Clone)]
pub struct HttpClient {
    timeout: Duration,
    config: Arc<ClientConfig>,
    pub interrupt: Arc<Interrupt>,
}

#[derive(Debug)]
pub(crate) enum ConnectError {
    Transient(String),
    Fatal(String),
}

impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

pub struct Stream {
    transport: Transport,
    _interrupt_handle: Arc<TcpStream>,
}

/// 唯一持有读写权限的传输层。即使系统没有用 shutdown 唤醒等待，
/// 每轮等待最多 100ms；有数据或写缓冲可用时立即继续，不给正常 I/O 加固定延迟。
struct ReadySocket {
    socket: mio::net::TcpStream,
    poll: mio::Poll,
    events: mio::Events,
    interrupt: Arc<Interrupt>,
    timeout: Duration,
    phase_started: Option<std::time::Instant>,
}

impl ReadySocket {
    fn new(
        socket: TcpStream,
        interrupt: Arc<Interrupt>,
        timeout: Duration,
    ) -> std::io::Result<Self> {
        socket.set_nonblocking(true)?;
        let mut socket = mio::net::TcpStream::from_std(socket);
        let poll = mio::Poll::new()?;
        poll.registry().register(
            &mut socket,
            mio::Token(0),
            mio::Interest::READABLE | mio::Interest::WRITABLE,
        )?;
        Ok(Self {
            socket,
            poll,
            events: mio::Events::with_capacity(4),
            interrupt,
            timeout,
            phase_started: None,
        })
    }

    // 给 rustls 提供同步 Read/Write 语义。就绪通知也可能是虚假的，最终以实际 I/O 为准。
    fn io(
        &mut self,
        mut attempt: impl FnMut(&mut mio::net::TcpStream) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        // TCP + 握手共用连接总时限；响应头有独立总时限，正文按单次 I/O 计。
        let start = self.phase_started.unwrap_or_else(std::time::Instant::now);
        loop {
            if self.interrupt.stopped.load(Ordering::Acquire) {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            let remaining = self.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            match attempt(&mut self.socket) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
            let wait = remaining.min(Duration::from_millis(100));
            if let Err(e) = self.poll.poll(&mut self.events, Some(wait)) {
                if e.kind() != ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

impl Read for ReadySocket {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.io(|socket| socket.read(buf))
    }
}
impl Write for ReadySocket {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.io(|socket| socket.write(buf))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}

enum Transport {
    Plain(ReadySocket),
    Tls(Box<StreamOwned<ClientConnection, ReadySocket>>),
}

impl Stream {
    fn socket(&mut self) -> &mut ReadySocket {
        match &mut self.transport {
            Transport::Plain(s) => s,
            Transport::Tls(s) => s.get_mut(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.transport {
            Transport::Plain(s) => s.read(buf),
            Transport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut self.transport {
            Transport::Plain(s) => s.write(buf),
            Transport::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.transport {
            Transport::Plain(s) => s.flush(),
            Transport::Tls(s) => s.flush(),
        }
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub stream: Stream,
    pub buffered: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

impl HttpClient {
    pub fn new(insecure: bool, timeout_secs: u64) -> Self {
        Self {
            timeout: Duration::from_secs(timeout_secs.max(5)),
            config: base_config(insecure),
            interrupt: Arc::default(),
        }
    }

    pub fn connect(&self, url: &Url) -> Result<Stream, String> {
        self.open(url, None).map_err(|e| match e {
            ConnectError::Transient(message) | ConnectError::Fatal(message) => message,
        })
    }

    pub(crate) fn connect_range(&self, url: &Url, attempt: usize) -> Result<Stream, ConnectError> {
        self.open(url, Some(attempt))
    }

    fn open(&self, url: &Url, range_attempt: Option<usize>) -> Result<Stream, ConnectError> {
        self.interrupt.check()?;
        let host = match url.host().ok_or_else(|| "链接缺少主机名".to_string())? {
            url::Host::Domain(s) => s.to_string(),
            url::Host::Ipv4(v) => v.to_string(),
            url::Host::Ipv6(v) => v.to_string(),
        };
        let port = url
            .port_or_known_default()
            .ok_or_else(|| "链接缺少端口".to_string())?;
        let addrs = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| ConnectError::Transient(format!("解析主机名失败: {e}")))?
            .collect::<Vec<_>>();
        let name = match url.scheme() {
            "https" => Some(ServerName::try_from(host).map_err(|_| "无效主机名".to_string())?),
            "http" => None,
            _ => return Err(ConnectError::Fatal("不支持的链接协议".into())),
        };
        self.connect_resolved(name, addrs, range_attempt)
    }

    fn connect_resolved(
        &self,
        name: Option<ServerName<'static>>,
        mut addrs: Vec<std::net::SocketAddr>,
        range_attempt: Option<usize>,
    ) -> Result<Stream, ConnectError> {
        // 分段有自己的三次尝试预算，换一个解析地址起步，不叠加内部重试。
        if let (Some(_), Some(attempt)) = (&name, range_attempt) {
            let len = addrs.len();
            if len > 1 {
                addrs.rotate_left(attempt % len);
            }
        }
        let start = std::time::Instant::now();
        let mut last = "地址列表为空".to_string();
        let mut retry_handshake = range_attempt.is_none();
        let mut retry_addr = None;
        let mut addrs = addrs.into_iter();
        while let Some(addr) = addrs.next().or_else(|| retry_addr.take()) {
            self.interrupt.check()?;
            let remaining = self.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            let sock = match TcpStream::connect_timeout(&addr, remaining) {
                Ok(s) => s,
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            };
            let _ = sock.set_nodelay(true);
            let handle = self.interrupt.register(&sock)?;
            let mut sock = ReadySocket::new(sock, self.interrupt.clone(), self.timeout)
                .map_err(|e| format!("无法设置连接等待：{e}"))?;
            let Some(name) = &name else {
                return Ok(Stream {
                    transport: Transport::Plain(sock),
                    _interrupt_handle: handle,
                });
            };
            // rustls 默认延迟到首次写入才握手。先完成握手，才能在尚未发送 HTTP
            // 请求时安全地换连接；校验证书、协议协商等失败均直接返回。
            let mut conn = ClientConnection::new(self.config.clone(), name.clone())
                .map_err(|e| format!("TLS 初始化失败: {e}"))?;
            sock.phase_started = Some(start);
            let result = conn.complete_io(&mut sock);
            sock.phase_started = None;
            self.interrupt.check()?;
            if let Err(error) = result {
                let message = format!("TLS 握手失败：{error}");
                match error.kind() {
                    ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::BrokenPipe => {
                        if !retry_handshake {
                            return Err(ConnectError::Transient(message));
                        }
                    }
                    ErrorKind::TimedOut => return Err(ConnectError::Transient(message)),
                    _ => return Err(ConnectError::Fatal(message)),
                }
                retry_handshake = false;
                last = message;
                // 优先同一域名的下一个地址；没有其他可达地址时只重连一次。
                retry_addr = Some(addr);
                continue;
            }
            if conn.is_handshaking() {
                return Err(ConnectError::Fatal("TLS 握手未完成".into()));
            }
            return Ok(Stream {
                transport: Transport::Tls(Box::new(StreamOwned::new(conn, sock))),
                _interrupt_handle: handle,
            });
        }
        Err(ConnectError::Transient(format!("无法连接服务器：{last}")))
    }

    pub fn request(
        &self,
        mut stream: Stream,
        url: &Url,
        extra: &[(&str, &str)],
    ) -> Result<Response, String> {
        self.interrupt.check()?;
        let host = &url[Position::BeforeHost..Position::AfterPort];
        let pathq = &url[Position::BeforePath..Position::AfterQuery];
        let mut req = String::new();
        req.push_str(&format!("GET {pathq} HTTP/1.1\r\n"));
        req.push_str(&format!("Host: {host}\r\n"));
        req.push_str(&format!("User-Agent: {UA}\r\n"));
        req.push_str("Accept: */*\r\n");
        req.push_str("Accept-Encoding: identity\r\n");
        req.push_str("Connection: keep-alive\r\n");
        for (k, v) in extra {
            if v.chars().any(char::is_control) {
                return Err("请求头含控制字符".into());
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("发送请求失败: {e}"))?;
        stream.flush().map_err(|e| format!("发送请求失败: {e}"))?;

        let mut buf = Vec::with_capacity(8192);
        let mut tmp = [0u8; 8192];
        let header_end;
        let mut scan = 0;
        let started = std::time::Instant::now();
        stream.socket().phase_started = Some(started);
        loop {
            self.interrupt.check()?;
            if let Some(pos) = find_subslice(&buf[scan..], b"\r\n\r\n") {
                header_end = scan + pos;
                break;
            }
            if started.elapsed() >= self.timeout {
                return Err("响应头超时".into());
            }
            scan = buf.len().saturating_sub(3);
            let n = stream.read(&mut tmp).map_err(|e| {
                if e.kind() == std::io::ErrorKind::TimedOut {
                    "响应头超时".to_string()
                } else {
                    format!("读取响应头失败: {e}")
                }
            })?;
            if n == 0 {
                return Err("连接在响应头阶段被关闭".into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 256 * 1024 {
                return Err("响应头过大".into());
            }
        }

        stream.socket().phase_started = None;
        self.interrupt.check()?;
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let rest = buf[header_end + 4..].to_vec();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");

        let mut words = status_line.split_ascii_whitespace();
        let version = words.next();
        if !matches!(version, Some("HTTP/1.0" | "HTTP/1.1")) {
            return Err("不支持的 HTTP 版本".into());
        }
        let status = words
            .next()
            .filter(|s| s.len() == 3)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or("异常 HTTP 状态码")?;
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in lines {
            let (k, v) = line.split_once(':').ok_or("响应头格式不正确")?;
            let k = k.trim().to_ascii_lowercase();
            if k == "transfer-encoding" && version == Some("HTTP/1.0") {
                return Err("HTTP/1.0 不支持传输编码".into());
            }
            if matches!(
                k.as_str(),
                "content-length"
                    | "content-range"
                    | "content-encoding"
                    | "transfer-encoding"
                    | "etag"
                    | "location"
            ) && headers.iter().any(|(name, _)| *name == k)
            {
                return Err(format!("重复响应头：{k}"));
            }
            headers.push((k, v.trim().to_string()));
        }
        Ok(Response {
            status,
            headers,
            stream,
            buffered: rest,
        })
    }
}

pub fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    // 只接收真实的 ClientHello，不发送证书或 HTTP 数据。
    fn pending_handshake(listener: &TcpListener) -> TcpStream {
        let start = std::time::Instant::now();
        let mut peer = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(2) =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("未收到 TLS 连接：{e}"),
            }
        };
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut hello = rustls::server::Acceptor::default();
        while hello.accept().unwrap().is_none() {
            assert_ne!(hello.read_tls(&mut peer).unwrap(), 0);
        }
        peer
    }

    #[test]
    fn handshake_eof_is_identified_and_retries_are_bounded() {
        // 独立连接只补一次，分段连接由外层统一计数，两者不能叠加。
        for (range_attempt, count) in [(None, 2), (Some(0), 1)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url =
                Url::parse(&format!("https://{}/test", listener.local_addr().unwrap())).unwrap();
            let worker =
                thread::spawn(move || HttpClient::new(false, 5).open(&url, range_attempt).err());
            for _ in 0..count {
                pending_handshake(&listener)
                    .shutdown(Shutdown::Write)
                    .unwrap();
            }
            assert!(
                matches!(worker.join().unwrap(), Some(ConnectError::Transient(e)) if e.contains("TLS 握手失败"))
            );
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
    }

    #[test]
    fn cancelling_a_pending_handshake_never_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!("https://{}/test", listener.local_addr().unwrap())).unwrap();
        let client = HttpClient::new(false, 25);
        let interrupt = client.interrupt.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || tx.send(client.connect(&url).is_err()).unwrap());
        let peer = pending_handshake(&listener);
        interrupt.stop();
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(peer);
        worker.join().unwrap();
        assert_eq!(result, Ok(true));
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn header_wait_observes_stop_even_without_socket_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/file", listener.local_addr().unwrap())).unwrap();
        let client = HttpClient::new(false, 25);
        let interrupt = client.interrupt.clone();
        let stream = client.connect(&url).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = tx.send(client.request(stream, &url, &[]).is_err());
        });
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut b = [0];
            peer.read_exact(&mut b).unwrap();
            request.push(b[0]);
        }
        peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Len").unwrap();
        thread::sleep(Duration::from_millis(50));
        // 模拟平台未唤醒已挂起读取：只置位，不关连接，不再发送响应。
        interrupt.stopped.store(true, Ordering::Release);
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(peer);
        worker.join().unwrap();
        assert_eq!(result, Ok(true));
    }

    #[test]
    fn body_wait_and_write_backpressure_observe_stop_without_shutdown() {
        for write in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (peer, _) = listener.accept().unwrap();
            let interrupt = Arc::new(Interrupt::default());
            let mut io =
                ReadySocket::new(socket, interrupt.clone(), Duration::from_secs(25)).unwrap();
            let (tx, rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let result = if write {
                    // 模拟写缓冲满：不向回环服务端持续灌入数据。
                    io.io(|_| Err(std::io::ErrorKind::WouldBlock.into()))
                } else {
                    io.read(&mut [0])
                };
                let _ = tx.send(result.err().map(|e| e.kind()));
            });
            thread::sleep(Duration::from_millis(50));
            interrupt.stopped.store(true, Ordering::Release);
            let result = rx.recv_timeout(Duration::from_secs(2));
            drop(peer);
            worker.join().unwrap();
            assert_eq!(result, Ok(Some(std::io::ErrorKind::ConnectionAborted)));
        }
    }

    #[test]
    fn readiness_wakeups_do_not_reset_the_io_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        let mut io = ReadySocket::new(socket, Arc::default(), Duration::from_millis(240)).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            io.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() >= Duration::from_millis(240));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
