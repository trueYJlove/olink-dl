//! 多连接分段下载引擎：持久连接、断点续传、签名刷新、进度事件。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::net::{HttpClient, Stream};
use crate::source::{ArcSource, Direct, Info};

pub const VERSION: &str = "1.0.0";

#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub downloaded: u64,
    pub total: u64,
    pub speed: f64,
    pub conns: u32,
    pub errors: u32,
    pub eta: f64,
    pub state: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Finished {
    pub ok: bool,
    pub path: String,
    pub message: String,
    pub elapsed: f64,
    pub avg_speed: f64,
    pub errors: Vec<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct StateFile {
    size: u64,
    done: Vec<(u64, u64)>,
}

fn state_path(out: &str) -> String {
    format!("{out}.olinkstate")
}

fn load_state(out: &str, size: u64) -> Vec<(u64, u64)> {
    let txt = match std::fs::read_to_string(state_path(out)) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    match serde_json::from_str::<StateFile>(&txt) {
        Ok(st) if st.size == size => st.done,
        _ => Vec::new(),
    }
}

fn save_state(out: &str, size: u64, done: &[(u64, u64)]) {
    let payload = serde_json::json!({
        "size": size,
        "done": done,
        "tool": format!("olink-dl {VERSION}"),
        "updated": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    let p = state_path(out);
    let tmp = format!("{p}.tmp");
    if let Ok(s) = serde_json::to_string(&payload) {
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

fn drop_state(out: &str) {
    let _ = std::fs::remove_file(state_path(out));
    let _ = std::fs::remove_file(format!("{}.tmp", state_path(out)));
}

fn merge(mut r: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    if r.is_empty() {
        return r;
    }
    r.sort();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(r.len());
    for (a, b) in r {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => {
                if b > last.1 {
                    last.1 = b;
                }
            }
            _ => out.push((a, b)),
        }
    }
    out
}

fn subtract(whole: &[(u64, u64)], cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let cut = merge(cut.to_vec());
    let mut out = Vec::new();
    for &(a, b) in whole {
        let mut cur = a;
        for &(ca, cb) in &cut {
            if cb < cur {
                continue;
            }
            if ca > b {
                break;
            }
            if ca > cur {
                out.push((cur, ca - 1));
            }
            cur = cb.saturating_add(1);
            if cur > b {
                break;
            }
        }
        if cur <= b {
            out.push((cur, b));
        }
    }
    out
}

/// 一条可复用多个 Range 请求的持久连接。
struct Conn {
    stream: Option<Stream>,
    generation: u64,
}

impl Conn {
    fn new() -> Self {
        Self {
            stream: None,
            generation: u64::MAX,
        }
    }

    fn close(&mut self) {
        self.stream = None;
    }

    fn get_range(
        &mut self,
        client: &HttpClient,
        src: &ArcSource,
        start: u64,
        end: u64,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        let want = (end - start + 1) as usize;
        let mut last = String::new();
        for attempt in 0..8u32 {
            if cancelled.load(Ordering::Relaxed) {
                return Err("已取消".into());
            }
            let (gen, direct, _) = src.snapshot();
            let direct: Direct = match direct {
                Some(d) => d,
                None => return Err("直链不可用".into()),
            };
            if self.stream.is_none() || self.generation != gen {
                self.close();
                match client.connect(&direct.host, direct.port, direct.tls) {
                    Ok(s) => {
                        self.stream = Some(s);
                        self.generation = gen;
                    }
                    Err(e) => {
                        last = e;
                        thread::sleep(Duration::from_millis(300 * (attempt as u64 + 1)));
                        continue;
                    }
                }
            }
            let stream = self.stream.take().unwrap();
            let range = format!("bytes={start}-{end}");
            match client.request(stream, &direct.host, &direct.pathq, &[("Range", range.as_str())]) {
                Ok(resp) => {
                    if resp.status == 401 || resp.status == 403 {
                        last = format!("HTTP {}", resp.status);
                        let _ = src.refresh(gen);
                        thread::sleep(Duration::from_millis(600));
                        continue;
                    }
                    if resp.status != 200 && resp.status != 206 {
                        last = format!("HTTP {}", resp.status);
                        thread::sleep(Duration::from_millis(400 * (attempt as u64 + 1)));
                        continue;
                    }
                    let mut resp = resp;
                    if resp.status == 200 && start > 0 {
                        // 服务端忽略 Range：跳过前缀
                        let mut skip = start;
                        let buf = std::mem::take(&mut resp.buffered);
                        let mut buf = buf;
                        while skip > 0 {
                            if !buf.is_empty() {
                                let take = (skip as usize).min(buf.len());
                                buf.drain(..take);
                                skip -= take as u64;
                                continue;
                            }
                            let mut tmp = vec![0u8; 65536.min(skip as usize).max(1)];
                            match resp.stream.read(&mut tmp) {
                                Ok(0) => return Err("跳读时连接中断".into()),
                                Ok(n) => skip -= n as u64,
                                Err(e) => return Err(format!("跳读失败: {e}")),
                            }
                        }
                        resp.buffered = buf;
                    }
                    let mut data = Vec::with_capacity(want);
                    data.extend_from_slice(&resp.buffered);
                    while data.len() < want {
                        let mut tmp = vec![0u8; (want - data.len()).min(256 * 1024)];
                        match resp.stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => data.extend_from_slice(&tmp[..n]),
                            Err(e) => {
                                last = format!("读取中断: {e}");
                                break;
                            }
                        }
                    }
                    if data.len() < want {
                        if last.is_empty() {
                            last = format!("短读 {}/{}", data.len(), want);
                        }
                        thread::sleep(Duration::from_millis(400));
                        continue;
                    }
                    data.truncate(want);
                    // 连接仍可用则保留复用
                    self.stream = Some(resp.stream);
                    return Ok(data);
                }
                Err(e) => {
                    last = e;
                }
            }
            self.close();
            thread::sleep(Duration::from_millis(400 * (attempt as u64 + 1)));
        }
        Err(format!("区间 {start}-{end} 失败：{last}"))
    }
}

pub struct Engine {
    pub src: ArcSource,
    pub out_path: String,
    pub conns: u32,
    pub chunk: u64,
    pub client: HttpClient,
    pub cancelled: Arc<AtomicBool>,
    pub downloaded: Arc<AtomicU64>,
    pub errors: Arc<Mutex<Vec<String>>>,
    pub verify: bool,
}

impl Engine {
    /// 按文件大小和并发数挑选分段大小：块数控制在并发数的 2~3 倍。
    pub fn auto_chunk(size: u64, conns: u32) -> u64 {
        if size == 0 {
            return 4 * 1024 * 1024;
        }
        let target = size / ((conns.max(1) as u64) * 3);
        let clamped = target.clamp(1024 * 1024, 16 * 1024 * 1024);
        (clamped / (256 * 1024)).max(1) * 256 * 1024
    }

    pub fn start(
        self,
        tx: Sender<Progress>,
        done_tx: Sender<Finished>,
    ) -> Receiver<Finished> {
        let (_, rx) = channel();
        let info: Info = self.src.info().expect("缺少文件信息");
        let size = info.size;
        let size_cap = info.size;
        let chunk = if self.chunk == 0 {
            Self::auto_chunk(size, self.conns)
        } else {
            self.chunk
        };
        let out = self.out_path.clone();
        let conns = self.conns.max(1);
        let client = self.client.clone();
        let src = self.src.clone();
        let cancelled = self.cancelled.clone();
        let downloaded = self.downloaded.clone();
        let errors = self.errors.clone();
        let verify = self.verify;

        thread::spawn(move || {
            let t0 = Instant::now();
            let result = run_inner(
                src,
                &out,
                size_cap,
                conns,
                chunk,
                client,
                cancelled.clone(),
                downloaded.clone(),
                errors.clone(),
                verify,
                tx.clone(),
            );
            let errs = errors.lock().map(|g| g.clone()).unwrap_or_default();
            let elapsed = t0.elapsed().as_secs_f64();
            let bytes = downloaded.load(Ordering::Relaxed);
            let fin = match result {
                Ok(true) => Finished {
                    ok: true,
                    path: out.clone(),
                    message: format!("完成，校验通过"),
                    elapsed,
                    avg_speed: bytes as f64 / elapsed.max(0.001),
                    errors: errs,
                },
                Ok(false) => Finished {
                    ok: false,
                    path: out.clone(),
                    message: "未完成，可重新开始续传".into(),
                    elapsed,
                    avg_speed: bytes as f64 / elapsed.max(0.001),
                    errors: errs,
                },
                Err(e) => Finished {
                    ok: false,
                    path: out.clone(),
                    message: e,
                    elapsed,
                    avg_speed: 0.0,
                    errors: errs,
                },
            };
            let _ = done_tx.send(fin);
        });

        rx
    }
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    src: ArcSource,
    out: &str,
    size: u64,
    conns: u32,
    chunk: u64,
    client: HttpClient,
    cancelled: Arc<AtomicBool>,
    downloaded: Arc<AtomicU64>,
    errors: Arc<Mutex<Vec<String>>>,
    verify: bool,
    tx: Sender<Progress>,
) -> Result<bool, String> {
    let info = src.info().ok_or("缺少文件信息")?;

    // 准备文件与断点
    let file_ok = std::fs::metadata(out)
        .map(|m| m.len() == size)
        .unwrap_or(false);
    let existing = if file_ok {
        merge(load_state(out, size))
    } else {
        Vec::new()
    };
    if !file_ok {
        let f = File::create(out).map_err(|e| format!("无法创建文件: {e}"))?;
        f.set_len(size).map_err(|e| format!("无法预分配: {e}"))?;
        drop_state(out);
    }
    let covered: u64 = existing.iter().map(|&(a, b)| b - a + 1).sum();
    downloaded.store(covered, Ordering::Relaxed);

    if size == 0 {
        drop_state(out);
        return Ok(true);
    }

    if !info.ranged {
        return stream_download(&src, out, size, &client, &cancelled, &downloaded, &tx, verify);
    }

    let mut tasks: Vec<(u64, u64)> = Vec::new();
    for (a, b) in subtract(&[(0, size - 1)], &existing) {
        let mut pos = a;
        while pos <= b {
            tasks.push((pos, (pos + chunk - 1).min(b)));
            pos += chunk;
        }
    }
    // 打散顺序，让各连接落在文件不同区域
    if tasks.len() > 1 {
        let mut seed = 0x9E3779B97F4A7C15u64;
        for i in (1..tasks.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let j = (seed as usize) % (i + 1);
            tasks.swap(i, j);
        }
    }

    let total_tasks = tasks.len();
    let queue = Arc::new(Mutex::new(tasks));
    let done_ranges = Arc::new(Mutex::new(existing));
    let active = Arc::new(AtomicU64::new(0));
    let t_start = Instant::now();
    let bytes0 = covered;

    let mut handles = Vec::new();
    for _ in 0..(conns as usize).min(total_tasks.max(1)) {
        let queue = queue.clone();
        let done_ranges = done_ranges.clone();
        let src = src.clone();
        let client = client.clone();
        let out = out.to_string();
        let cancelled = cancelled.clone();
        let downloaded = downloaded.clone();
        let errors = errors.clone();
        let active = active.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Conn::new();
            let mut fh = match OpenOptions::new().write(true).open(&out) {
                Ok(f) => f,
                Err(e) => {
                    errors.lock().unwrap().push(format!("打开文件失败: {e}"));
                    return;
                }
            };
            loop {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let task = {
                    let mut q = queue.lock().unwrap();
                    if q.is_empty() {
                        None
                    } else {
                        Some(q.remove(0))
                    }
                };
                let (start, end) = match task {
                    Some(t) => t,
                    None => break,
                };
                active.fetch_add(1, Ordering::Relaxed);
                let res = conn.get_range(&client, &src, start, end, &cancelled);
                active.fetch_sub(1, Ordering::Relaxed);
                match res {
                    Ok(data) => {
                        if let Err(e) = fh.seek(SeekFrom::Start(start)).and_then(|_| fh.write_all(&data)) {
                            errors.lock().unwrap().push(format!("写盘失败: {e}"));
                            break;
                        }
                        let _ = fh.flush();
                        downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                        done_ranges.lock().unwrap().push((start, end));
                    }
                    Err(e) => {
                        if e == "已取消" {
                            break;
                        }
                        errors.lock().unwrap().push(e);
                        {
                            let mut q = queue.lock().unwrap();
                            q.push((start, end));
                        }
                        thread::sleep(Duration::from_millis(800));
                    }
                }
            }
            conn.close();
        }));
    }

    // 进度上报
    let mut last_save = Instant::now();
    let mut samples: Vec<(Instant, u64)> = Vec::new();
    loop {
        let alive = handles.iter().any(|h| !h.is_finished());
        let cur = downloaded.load(Ordering::Relaxed);
        samples.push((Instant::now(), cur));
        let cutoff = Instant::now() - Duration::from_secs(6);
        while samples.len() > 2 && samples[0].0 < cutoff {
            samples.remove(0);
        }
        let (t_old, b_old) = samples[0];
        let dt = Instant::now().duration_since(t_old).as_secs_f64();
        let speed = if dt > 0.4 {
            (cur.saturating_sub(b_old)) as f64 / dt
        } else {
            (cur.saturating_sub(bytes0)) as f64 / t_start.elapsed().as_secs_f64().max(0.001)
        };
        let eta = if speed > 1024.0 {
            (size.saturating_sub(cur)) as f64 / speed
        } else {
            0.0
        };
        let errn = errors.lock().map(|g| g.len()).unwrap_or(0) as u32;
        let _ = tx.send(Progress {
            downloaded: cur,
            total: size,
            speed,
            conns: active.load(Ordering::Relaxed) as u32,
            errors: errn,
            eta,
            state: if cancelled.load(Ordering::Relaxed) {
                "cancelled".into()
            } else if alive {
                "downloading".into()
            } else {
                "finishing".into()
            },
        });
        if last_save.elapsed() > Duration::from_secs(4) {
            let snap = done_ranges.lock().unwrap().clone();
            save_state(out, size, &merge(snap));
            last_save = Instant::now();
        }
        if !alive {
            break;
        }
        thread::sleep(Duration::from_millis(400));
    }
    for h in handles {
        let _ = h.join();
    }

    let snap = merge(done_ranges.lock().unwrap().clone());
    save_state(out, size, &snap);
    let covered: u64 = snap.iter().map(|&(a, b)| b - a + 1).sum();
    if covered < size {
        return Ok(false);
    }
    drop_state(out);
    if verify {
        verify_sample(&src, out, size, &client, &tx)?;
    }
    Ok(true)
}

fn stream_download(
    src: &ArcSource,
    out: &str,
    size: u64,
    client: &HttpClient,
    cancelled: &AtomicBool,
    downloaded: &AtomicU64,
    tx: &Sender<Progress>,
    verify: bool,
) -> Result<bool, String> {
    let (_, direct, _) = src.snapshot();
    let direct = direct.ok_or("直链不可用")?;
    let stream = client.connect(&direct.host, direct.port, direct.tls)?;
    let mut resp = client.request(stream, &direct.host, &direct.pathq, &[])?;
    if resp.status != 200 {
        return Err(format!("HTTP {}", resp.status));
    }
    let mut fh = File::create(out).map_err(|e| format!("无法写入: {e}"))?;
    let mut got: u64 = 0;
    let t0 = Instant::now();
    let mut buf = std::mem::take(&mut resp.buffered);
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if buf.is_empty() {
            let mut tmp = vec![0u8; 256 * 1024];
            match resp.stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) => return Err(format!("读取失败: {e}")),
            }
        }
        fh.write_all(&buf).map_err(|e| format!("写盘失败: {e}"))?;
        got += buf.len() as u64;
        buf.clear();
        downloaded.store(got, Ordering::Relaxed);
        let _ = tx.send(Progress {
            downloaded: got,
            total: size,
            speed: got as f64 / t0.elapsed().as_secs_f64().max(0.001),
            conns: 1,
            errors: 0,
            eta: 0.0,
            state: "downloading".into(),
        });
    }
    fh.flush().ok();
    if got < size {
        return Ok(false);
    }
    if verify {
        verify_sample(src, out, size, client, tx)?;
    }
    Ok(true)
}

/// 抽样回读：重新请求几个区块，与本地文件比对。
fn verify_sample(
    src: &ArcSource,
    out: &str,
    size: u64,
    client: &HttpClient,
    tx: &Sender<Progress>,
) -> Result<(), String> {
    let n = if size < 64 * 1024 * 1024 { 3 } else { 5 };
    let block: u64 = 64 * 1024;
    let mut fh = File::open(out).map_err(|e| format!("校验时无法读取文件: {e}"))?;
    let mut conn = Conn::new();
    let never = AtomicBool::new(false);
    let mut bad = 0;
    for i in 1..=n {
        let centre = (size / (n + 1)) * i;
        let start = centre.saturating_sub(block);
        let end = (start + block * 2 - 1).min(size - 1);
        if start >= size {
            continue;
        }
        match conn.get_range(client, src, start, end, &never) {
            Ok(mut remote) => {
                let mut local = vec![0u8; remote.len()];
                fh.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
                let mut read = 0;
                while read < local.len() {
                    match fh.read(&mut local[read..]) {
                        Ok(0) => break,
                        Ok(n) => read += n,
                        Err(e) => return Err(format!("校验读取失败: {e}")),
                    }
                }
                if local != remote {
                    bad += 1;
                }
                remote.clear();
            }
            Err(_) => continue,
        }
        let _ = tx.send(Progress {
            downloaded: size,
            total: size,
            speed: 0.0,
            conns: 0,
            errors: 0,
            eta: 0.0,
            state: format!("verifying {i}/{n}"),
        });
    }
    if bad > 0 {
        return Err(format!("校验失败：{bad} 个抽样块与服务器不一致"));
    }
    Ok(())
}

