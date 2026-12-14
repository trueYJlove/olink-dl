//! 直链解析。分段传输须绑定强 ETag；URL、查询参数和 ETag 不写入断点或错误信息。

use crate::net::{HttpClient, Response};
use std::io::Read;
use std::sync::Mutex;
use url::Url;

pub struct Info {
    pub filename: String,
    /// None 仅表示源站使用分块传输且未声明解码后的总长度。
    pub size: Option<u64>,
    pub ranged: bool,
    pub direct_host: String,
    pub etag: Option<String>,
}

pub struct Source {
    pub client: HttpClient,
    pub info: Info,
    original: Url,
    direct: Mutex<Url>,
    refresh: Mutex<()>,
}

fn parse_url(raw: &str, base: Option<&Url>) -> Result<Url, String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err("链接为空或含控制字符".into());
    }
    let mut url = Url::options()
        .base_url(base)
        .parse(raw)
        .map_err(|_| "下载链接无效")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("仅支持不含用户名和密码的 HTTP(S) 链接".into());
    }
    if base.is_some_and(|b| b.scheme() == "https") && url.scheme() != "https" {
        return Err("拒绝从 HTTPS 跳转到明文 HTTP".into());
    }
    url.set_fragment(None);
    Ok(url)
}

fn follow(client: &HttpClient, mut url: Url) -> Result<(Url, Response), String> {
    for _ in 0..6 {
        let resp = client.request(client.connect(&url)?, &url, &[("Range", "bytes=0-0")])?;
        if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            return Ok((url, resp));
        }
        url = parse_url(resp.header("location").ok_or("跳转缺少地址")?, Some(&url))?;
    }
    Err("跳转次数过多".into())
}

fn decimal(v: &str) -> Option<u64> {
    v.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| v.parse().ok())?
}

fn content_range(v: &str) -> Option<(u64, u64, u64)> {
    let (unit, range) = v.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = range.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let (a, b, total) = (decimal(a)?, decimal(b)?, decimal(total)?);
    (a <= b && b < total).then_some((a, b, total))
}

fn strong_tag(tag: &str) -> bool {
    tag.len() >= 2
        && tag.starts_with('"')
        && tag.ends_with('"')
        && tag.as_bytes()[1..tag.len() - 1]
            .iter()
            .all(|&b| matches!(b, 0x21 | 0x23..=0x7e))
}

fn body_length(resp: &Response) -> Result<Option<u64>, String> {
    if resp
        .header("content-type")
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/html"))
    {
        return Err("返回网页而非文件".into());
    }
    if resp
        .header("content-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Err("暂不支持压缩编码".into());
    }
    if let Some(coding) = resp.header("transfer-encoding") {
        if resp.header("content-length").is_some() {
            return Err("响应同时包含传输编码和内容长度".into());
        }
        if !coding.eq_ignore_ascii_case("chunked") {
            return Err("暂不支持该传输编码".into());
        }
        return Ok(None);
    }
    let len = resp
        .header("content-length")
        .and_then(decimal)
        .ok_or("响应缺少有效的 Content-Length")?;
    if resp.buffered.len() as u64 > len {
        return Err("响应体超出声明长度".into());
    }
    Ok(Some(len))
}

fn inspect(url: &Url, resp: &mut Response) -> Result<Info, String> {
    if !matches!(resp.status, 200 | 206) {
        return Err(format!("HTTP {}", resp.status));
    }
    let len = body_length(resp)?;
    let range = resp.header("content-range");
    let size = match (resp.status, range.and_then(content_range)) {
        (206, Some((0, 0, total))) if len.is_none_or(|n| n == 1) => {
            // 分块探测没有 Content-Length；先确认完整的 1 字节响应，才启用分段。
            if len.is_none() {
                let input = resp.buffered.as_slice().chain(&mut resp.stream);
                crate::chunked::decode(input, Some(1), |_, _| Ok(()))?;
            }
            Some(total)
        }
        (200, None) if range.is_none() => len,
        _ => return Err("探测区间与请求不符".into()),
    };
    if size.is_some_and(|n| n == 0 || n > i64::MAX as u64) {
        return Err("文件大小无效或不支持空文件".into());
    }
    let etag = resp
        .header("etag")
        .filter(|s| strong_tag(s))
        .map(str::to_owned);
    Ok(Info {
        filename: String::new(),
        size,
        // Accept-Ranges 是提示，不能替代真实的 206 与稳定对象标识。
        ranged: resp.status == 206 && etag.is_some(),
        direct_host: url.host_str().unwrap_or_default().to_owned(),
        etag,
    })
}

impl Info {
    /// 返回解码后的预期长度；分块正文即使没有 Content-Length 也须核对已知区间。
    pub fn validate(
        &self,
        resp: &Response,
        range: Option<(u64, u64)>,
    ) -> Result<Option<u64>, String> {
        let len = body_length(resp)?;
        if let Some(tag) = &self.etag {
            if resp.header("etag") != Some(tag.as_str()) {
                return Err("文件标识已变化或缺失，请重新解析".into());
            }
        }
        let header = resp.header("content-range");
        let expected = match (range, self.size) {
            (Some((a, b)), Some(total))
                if resp.status == 206 && header.and_then(content_range) == Some((a, b, total)) =>
            {
                Some(b - a + 1)
            }
            (None, size) if resp.status == 200 && header.is_none() => size,
            _ => return Err(format!("HTTP {}：下载区间或长度与请求不符", resp.status)),
        };
        if len.is_some_and(|n| n == 0 || n > i64::MAX as u64 || expected.is_some_and(|v| n != v)) {
            return Err("下载长度与请求不符".into());
        }
        Ok(expected.or(len))
    }
}

impl Source {
    pub fn new(raw: &str, client: HttpClient) -> Result<Self, String> {
        let original = parse_url(raw.trim(), None)?;
        let path = original.path();
        let mut candidates = Vec::new();
        if !path.starts_with("/d/") && !path.starts_with("/p/") {
            let mut d = original.clone();
            d.set_path(&format!("/d/{}", path.trim_start_matches('/')));
            candidates.push(d);
        }
        candidates.push(original);
        let mut errors = Vec::new();
        for candidate in candidates {
            let result = follow(&client, candidate.clone()).and_then(|(url, mut resp)| {
                let mut info = inspect(&url, &mut resp)?;
                let fallback = percent_decode(
                    candidate
                        .path()
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or_default(),
                );
                info.filename = safe_filename(&filename_from_headers(&resp.headers, &fallback));
                Ok((url, info))
            });
            match result {
                Ok((direct, info)) => {
                    return Ok(Self {
                        client,
                        original: candidate,
                        info,
                        direct: Mutex::new(direct),
                        refresh: Mutex::new(()),
                    })
                }
                Err(e) => errors.push(e),
            }
        }
        Err(format!("无法解析下载地址：{}", errors.join("；")))
    }

    pub fn direct(&self) -> Url {
        self.direct.lock().unwrap().clone()
    }

    pub fn identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let direct = self.direct();
        let mut hash = Sha256::new();
        hash.update(self.original.as_str());
        hash.update([0]);
        hash.update(&direct[..url::Position::AfterPath]);
        format!("{:x}", hash.finalize())
    }

    // 每次仅一个线程重新探测；不将另一对象或另一来源的响应拼入当前文件。
    pub fn refresh(&self, previous: &Url) -> Result<(), String> {
        let _guard = self.refresh.lock().unwrap();
        if self.direct() != *previous {
            return Ok(());
        }
        let (next, mut resp) = follow(&self.client, self.original.clone())?;
        let info = inspect(&next, &mut resp)?;
        if !info.ranged
            || info.size != self.info.size
            || info.etag != self.info.etag
            || next.origin() != previous.origin()
            || next.path() != previous.path()
        {
            return Err("刷新后的下载对象不一致，请重新解析".into());
        }
        *self.direct.lock().unwrap() = next;
        Ok(())
    }
}

fn percent_decode(s: &str) -> String {
    let mut b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    while !b.is_empty() {
        if b[0] == b'%' && b.len() >= 3 && b[1].is_ascii_hexdigit() && b[2].is_ascii_hexdigit() {
            if let Some(v) = std::str::from_utf8(&b[1..3])
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
            {
                out.push(v);
                b = &b[3..];
                continue;
            }
        }
        out.push(b[0]);
        b = &b[1..];
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn filename_from_headers(headers: &[(String, String)], fallback: &str) -> String {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-disposition") {
            if let Some(i) = v.find("UTF-8''") {
                let raw = v[i + 7..].split(';').next().unwrap_or("").trim();
                let name = percent_decode(raw.trim_matches('"'));
                if !name.is_empty() {
                    return name;
                }
            }
            if let Some(i) = v.find("filename=") {
                let raw = v[i + 9..].split(';').next().unwrap_or("");
                let name = raw.trim().trim_matches('"').to_string();
                if !name.is_empty() {
                    return name;
                }
            }
        }
    }
    fallback.to_string()
}

pub fn safe_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '<' | '>' | '|' | '"' | '?' | '*' => '_',
            c if c.is_control()
                || matches!(c,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                '_'
            }
            c => c,
        })
        .collect();
    let t = cleaned
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();
    let stem = t
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return format!("_{t}");
    }
    if t.is_empty() {
        "download.bin".into()
    } else {
        t
    }
}
