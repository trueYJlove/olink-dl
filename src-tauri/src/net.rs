//! 轻量 HTTP/1.1 客户端：TLS 走 rustls，支持自定义 CA 跳过校验、
//! 手动跟随 3xx、Range 请求与 keep-alive 复用。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme, StreamOwned};

/// 接受任意证书的校验器（这类网盘多用自签证书）。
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
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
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

#[derive(Clone)]
pub struct HttpClient {
    timeout: Duration,
    config: Arc<ClientConfig>,
}

pub enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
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
        let lname = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lname))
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
        }
    }

    pub fn connect(&self, host: &str, port: u16, tls: bool) -> Result<Stream, String> {
        let addr = format!("{host}:{port}");
        let mut last = String::new();
        for attempt in 0..6u32 {
            match TcpStream::connect(&addr) {
                Ok(sock) => {
                    let _ = sock.set_read_timeout(Some(self.timeout));
                    let _ = sock.set_write_timeout(Some(self.timeout));
                    let _ = sock.set_nodelay(true);
                    if !tls {
                        return Ok(Stream::Plain(sock));
                    }
                    let name = ServerName::try_from(host.to_string())
                        .map_err(|e| format!("无效主机名: {e}"))?;
                    let conn = ClientConnection::new(self.config.clone(), name)
                        .map_err(|e| format!("TLS 初始化失败: {e}"))?;
                    let mut s = StreamOwned::new(conn, sock);
                    // 触发握手
                    match s.flush() {
                        Ok(_) => return Ok(Stream::Tls(Box::new(s))),
                        Err(e) => last = format!("TLS 握手失败: {e}"),
                    }
                }
                Err(e) => last = format!("连接失败: {e}"),
            }
            std::thread::sleep(Duration::from_millis(250 * (attempt as u64 + 1)));
        }
        Err(format!("无法连接 {addr}（{last}）"))
    }

    /// 发送请求并读取响应头。extra 为附加头。
    pub fn request(
        &self,
        mut stream: Stream,
        host: &str,
        pathq: &str,
        extra: &[(&str, &str)],
    ) -> Result<Response, String> {
        let mut req = String::new();
        req.push_str(&format!("GET {pathq} HTTP/1.1\r\n"));
        req.push_str(&format!("Host: {host}\r\n"));
        req.push_str(&format!("User-Agent: {UA}\r\n"));
        req.push_str("Accept: */*\r\n");
        req.push_str("Accept-Encoding: identity\r\n");
        req.push_str("Connection: keep-alive\r\n");
        for (k, v) in extra {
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
        loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                header_end = pos;
                break;
            }
            let n = stream
                .read(&mut tmp)
                .map_err(|e| format!("读取响应头失败: {e}"))?;
            if n == 0 {
                return Err("连接在响应头阶段被关闭".into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 256 * 1024 {
                return Err("响应头过大".into());
            }
        }

        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let rest = buf[header_end + 4..].to_vec();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| format!("异常状态行: {status_line}"))?;
        let mut headers = Vec::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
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

/// 把 Location 头解析成 (host, port, tls, pathq)，相对地址基于当前请求补全。
pub fn parse_location(
    base_host: &str,
    base_tls: bool,
    current_pathq: &str,
    loc: &str,
) -> Option<(String, u16, bool, String)> {
    let scheme = if base_tls { "https" } else { "http" };
    let absolute = if loc.starts_with("http://") || loc.starts_with("https://") {
        loc.to_string()
    } else if loc.starts_with("//") {
        format!("{scheme}:{loc}")
    } else if loc.starts_with('/') {
        format!("{scheme}://{base_host}{loc}")
    } else {
        let dir = current_pathq
            .split('?')
            .next()
            .unwrap_or("")
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or("");
        format!("{scheme}://{base_host}{dir}/{loc}")
    };

    let (scheme, rest) = absolute.split_once("://")?;
    let tls = scheme.eq_ignore_ascii_case("https");
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), p.parse::<u16>().ok()?)
        }
        _ => (host_port.to_string(), default_port),
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port, tls, path.to_string()))
}
