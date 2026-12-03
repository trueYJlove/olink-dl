//! 直链解析：把 OpenList/DogList 网页链接换成对象存储的签名直链。

use std::sync::{Arc, Mutex};

use crate::net::{parse_location, HttpClient};

#[derive(Clone, Debug)]
pub struct Direct {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub pathq: String,
}

#[derive(Clone, Debug)]
pub struct Info {
    pub filename: String,
    pub size: u64,
    pub ranged: bool,
    pub direct_host: String,
}

pub struct Source {
    pub client: HttpClient,
    base_host: String,
    base_port: u16,
    base_tls: bool,
    req_path: String,
    disp_path: String,
    inner: Mutex<Inner>,
}

struct Inner {
    direct: Option<Direct>,
    info: Option<Info>,
    generation: u64,
}

fn split_url(url: &str) -> Result<(String, u16, bool, String), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "链接需要以 http:// 或 https:// 开头".to_string())?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        other => return Err(format!("不支持的协议: {other}")),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), p.parse::<u16>().map_err(|e| e.to_string())?)
        }
        _ => (host_port.to_string(), default_port),
    };
    if host.is_empty() {
        return Err("链接缺少主机名".into());
    }
    Ok((host, port, tls, path.to_string()))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

impl Source {
    pub fn new(url: &str, client: HttpClient) -> Result<Self, String> {
        let (host, port, tls, path) = split_url(url)?;
        let src = Self {
            client,
            base_host: host,
            base_port: port,
            base_tls: tls,
            req_path: path.clone(),
            disp_path: percent_decode(&path),
            inner: Mutex::new(Inner {
                direct: None,
                info: None,
                generation: 0,
            }),
        };
        src.resolve()?;
        Ok(src)
    }

    fn candidates(&self) -> Vec<String> {
        let p = &self.req_path;
        if p.starts_with("/d/") || p.starts_with("/p/") {
            return vec![p.clone()];
        }
        vec![format!("/d/{}", p.trim_start_matches('/')), p.clone()]
    }

    /// GET + 手动跟随 3xx，返回最终 (status, headers, host, port, tls, pathq)
    fn follow(
        &self,
        pathq: &str,
    ) -> Result<(u16, Vec<(String, String)>, String, u16, bool, String), String> {
        let mut host = self.base_host.clone();
        let mut port = self.base_port;
        let mut tls = self.base_tls;
        let mut cur = pathq.to_string();
        for _ in 0..6 {
            let stream = self.client.connect(&host, port, tls)?;
            let resp = self
                .client
                .request(stream, &host, &cur, &[("Range", "bytes=0-0")])?;
            if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                return Ok((resp.status, resp.headers, host, port, tls, cur));
            }
            let loc = match resp.header("location") {
                Some(v) => v.to_string(),
                None => return Ok((resp.status, resp.headers, host, port, tls, cur)),
            };
            match parse_location(&host, tls, &cur, &loc) {
                Some((h, p, t, path)) => {
                    host = h;
                    port = p;
                    tls = t;
                    cur = path;
                }
                None => return Ok((resp.status, resp.headers, host, port, tls, cur)),
            }
        }
        Err("跳转次数过多".into())
    }

    pub fn resolve(&self) -> Result<(), String> {
        let mut errors = Vec::new();
        for cand in self.candidates() {
            let (status, headers, host, port, tls, pathq) = match self.follow(&cand) {
                Ok(v) => v,
                Err(e) => {
                    errors.push(format!("{}: {e}", truncate(&cand, 50)));
                    continue;
                }
            };
            let header = |n: &str| -> Option<String> {
                headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(n))
                    .map(|(_, v)| v.clone())
            };
            if status == 416 {
                continue;
            }
            if !matches!(status, 200 | 206) {
                errors.push(format!("{}: HTTP {status}", truncate(&cand, 50)));
                continue;
            }
            if header("content-type")
                .map(|v| v.to_ascii_lowercase().contains("text/html"))
                .unwrap_or(false)
            {
                errors.push(format!("{}: 返回网页而非文件", truncate(&cand, 50)));
                continue;
            }

            let cr = header("content-range").and_then(|v| parse_content_range(&v));
            let (size, ranged) = match (status, cr) {
                (206, Some((_, _, Some(total)))) => (total, true),
                (206, _) => (0, true),
                (200, _) => {
                    let len = header("content-length")
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                    let acc = header("accept-ranges")
                        .map(|v| v.to_ascii_lowercase().contains("bytes"))
                        .unwrap_or(false);
                    (len, acc)
                }
                _ => (0, false),
            };
            if size == 0 {
                errors.push(format!("{}: 无法获取文件大小", truncate(&cand, 50)));
                continue;
            }

            let fallback = self
                .disp_path
                .split('?')
                .next()
                .unwrap_or("")
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("download.bin")
                .to_string();
            let filename = filename_from_headers(&headers, &fallback);

            let mut inner = self.inner.lock().unwrap();
            inner.direct = Some(Direct {
                host: host.clone(),
                port,
                tls,
                pathq,
            });
            inner.info = Some(Info {
                filename,
                size,
                ranged,
                direct_host: host,
            });
            inner.generation += 1;
            return Ok(());
        }
        Err(format!(
            "无法解析下载地址：\n{}",
            errors.join("\n")
        ))
    }

    pub fn snapshot(&self) -> (u64, Option<Direct>, Option<Info>) {
        let g = self.inner.lock().unwrap();
        (g.generation, g.direct.clone(), g.info.clone())
    }

    pub fn info(&self) -> Option<Info> {
        self.inner.lock().unwrap().info.clone()
    }

    /// 签名过期时刷新；已有别的线程刷新过则跳过。
    pub fn refresh(&self, seen_generation: u64) -> Result<bool, String> {
        if self.inner.lock().unwrap().generation != seen_generation {
            return Ok(false);
        }
        self.resolve()?;
        Ok(true)
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("…{}", &s[s.len() - n..])
    }
}

pub fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let v = v.trim();
    let rest = v.strip_prefix("bytes")?.trim();
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let start = a.trim().parse::<u64>().ok()?;
    let end = b.trim().parse::<u64>().ok()?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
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
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let t = cleaned.trim_matches(|c: char| c == ' ' || c == '.').to_string();
    if t.is_empty() {
        "download.bin".into()
    } else {
        t
    }
}

pub type ArcSource = Arc<Source>;
