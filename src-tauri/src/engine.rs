//! 下载协调器：有界分段、可取消校验与最终发布。只有协调线程发送事件、更新断点。

use crate::net::{ConnectError, Interrupt, Response, Stream};
use crate::output::{Block, Output, Writer, MAX_BLOCKS};
use crate::source::Source;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed: f64,
    pub conns: u32,
    pub errors: u32,
    pub eta: f64,
    pub state: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Finished {
    pub ok: bool,
    pub cancelled: bool,
    pub path: String,
    pub message: String,
    pub elapsed: f64,
    pub avg_speed: f64,
    pub errors: Vec<String>,
}

// 取消请求与最终发布必须只能有一方胜出，不能在已承诺取消后再发布。
const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const FAILED: u8 = 2;
const PUBLISHING: u8 = 3;
#[derive(Default)]
pub struct Control {
    phase: AtomicU8,
    retries: AtomicU32,
    pub interrupt: Arc<Interrupt>,
}
impl Control {
    fn transition(&self, next: u8) -> bool {
        let changed = self
            .phase
            .compare_exchange(RUNNING, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if changed && matches!(next, CANCELLED | FAILED) {
            self.interrupt.stop();
        }
        changed
    }
    pub fn cancel(&self) -> bool {
        self.transition(CANCELLED)
    }
    pub fn cancelled(&self) -> bool {
        self.phase.load(Ordering::Acquire) == CANCELLED
    }
    pub fn check(&self) -> Result<(), String> {
        match self.phase.load(Ordering::Acquire) {
            RUNNING => Ok(()),
            CANCELLED => Err("已取消".into()),
            _ => Err("下载已停止".into()),
        }
    }
}

const MIB: u64 = 1024 * 1024;
pub fn validate_options(conns: u32, chunk: u64) -> Result<(), String> {
    if !(1..=64).contains(&conns) || (chunk != 0 && !(MIB..=16 * MIB).contains(&chunk)) {
        return Err("连接数须为 1–64，分段大小须为自动或 1–16 MiB".into());
    }
    Ok(())
}

pub struct Engine {
    pub src: Source,
    pub out_path: String,
    pub conns: u32,
    pub chunk: u64,
    pub control: Arc<Control>,
    pub verify: bool,
}

#[derive(Default)]
struct Conn {
    cached: Option<(Url, Stream)>,
}

impl Conn {
    // 仅在读取响应体前有限重试；拒绝错误区间，不对 200 进行前缀跳读或截断。
    fn range(&mut self, job: &Engine, a: u64, b: u64) -> Result<Response, String> {
        let src = &job.src;
        let tag = src.info.etag.as_deref().ok_or("分段下载缺少强 ETag")?;
        let range = format!("bytes={a}-{b}");
        let mut refreshed = false;
        for attempt in 0..3 {
            job.control.check()?;
            if attempt > 0 {
                job.control.retries.fetch_add(1, Ordering::Relaxed);
            }
            let url = src.direct();
            let stream = match self.cached.take() {
                Some((old, s)) if old == url => Ok(s),
                _ => match src.client.connect_range(&url, attempt) {
                    Ok(s) => Ok(s),
                    Err(ConnectError::Transient(e)) => Err(e),
                    Err(ConnectError::Fatal(e)) => return Err(e),
                },
            };
            let result = stream.and_then(|s| {
                src.client
                    .request(s, &url, &[("Range", &range), ("If-Match", tag)])
            });
            let resp = match result {
                Ok(r) => r,
                Err(_) if attempt < 2 => {
                    for _ in 0..10 {
                        job.control.check()?;
                        thread::sleep(Duration::from_millis(25));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            if matches!(resp.status, 401 | 403) && !refreshed && attempt < 2 {
                job.control.check()?;
                src.refresh(&url)?;
                refreshed = true;
                continue;
            }
            src.info.validate(&resp, Some((a, b)))?;
            return Ok(resp);
        }
        Err("分段请求重试已耗尽".into())
    }

    fn block(&mut self, job: &Engine, writer: &Writer, a: u64, b: u64) -> Result<Block, String> {
        let url = job.src.direct();
        let mut resp = self.range(job, a, b)?;
        let mut hash = Sha256::new();
        read_body(&mut resp, Some(b - a + 1), &job.control, |offset, data| {
            writer.write(a + offset, data, || job.control.check())?;
            hash.update(data);
            Ok(())
        })?;
        if !resp
            .header("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"))
            && job.src.direct() == url
        {
            self.cached = Some((url, resp.stream));
        }
        Ok(Block {
            start: a,
            end: b,
            sha256: format!("{:x}", hash.finalize()),
        })
    }
}

// 每条连接只需一个固定窗口。按声明长度结束，不等待持久连接 EOF。
fn read_body(
    resp: &mut Response,
    expected: Option<u64>,
    control: &Control,
    mut consume: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    if resp.header("transfer-encoding").is_some() {
        let input = resp.buffered.as_slice().chain(&mut resp.stream);
        return crate::chunked::decode(input, expected, |offset, bytes| {
            control.check()?;
            consume(offset, bytes)
        });
    }
    let len = expected.ok_or("响应缺少长度或分块结束标记")?;
    let mut read = 0;
    let mut buf = vec![0; 64 * 1024];
    let initial = std::mem::take(&mut resp.buffered);
    if initial.len() as u64 > len {
        return Err("响应超过预期长度".into());
    }
    if !initial.is_empty() {
        control.check()?;
        consume(0, &initial)?;
        read = initial.len() as u64;
    }
    while read < len {
        control.check()?;
        let want = (len - read).min(buf.len() as u64) as usize;
        let n = resp
            .stream
            .read(&mut buf[..want])
            .map_err(|e| format!("读取中断：{e}"))?;
        control.check()?;
        if n == 0 {
            return Err(format!("下载不完整：仅读取 {read}/{len} 字节"));
        }
        consume(read, &buf[..n])?;
        read += n as u64;
    }
    Ok(())
}

/// 输入是经 Output 校验、已排序的不相交闭区间；按空洞切块，工作队列每次取出 O(1)。
fn plan(size: u64, chunk: u64, blocks: &[Block]) -> Result<Vec<(u64, u64)>, String> {
    let mut tasks = Vec::new();
    let mut next = 0;
    for (a, b) in blocks
        .iter()
        .map(|r| (r.start, r.end))
        .chain([(size, size)])
    {
        while next < a {
            if tasks.len() + blocks.len() >= MAX_BLOCKS {
                return Err("分段数过多，请增大分段或使用其他下载方式".into());
            }
            let end = next.saturating_add(chunk).min(a) - 1;
            tasks.push((next, end));
            next = end + 1;
        }
        next = b.saturating_add(1);
    }
    Ok(tasks)
}

struct Meter<'a> {
    emit: &'a mut dyn FnMut(Progress),
    total: Option<u64>,
    retries: &'a AtomicU32,
    samples: std::collections::VecDeque<(Instant, u64)>,
    last: Instant,
    resumed: u64,
    bytes: u64,
}

impl Meter<'_> {
    fn update(&mut self, conns: u32, state: &str, force: bool) {
        if !force && self.last.elapsed() < Duration::from_millis(300) {
            return;
        }
        self.last = Instant::now();
        self.samples.push_back((self.last, self.bytes));
        while self.samples.len() > 2 && self.samples[0].0.elapsed() > Duration::from_secs(6) {
            self.samples.pop_front();
        }
        let (start, old) = self.samples[0];
        let speed = self.bytes.saturating_sub(old.max(self.resumed)) as f64
            / start.elapsed().as_secs_f64().max(0.001);
        (self.emit)(Progress {
            downloaded: self.bytes,
            total: self.total,
            speed,
            conns,
            errors: self.retries.load(Ordering::Relaxed),
            eta: if speed > 0.0 {
                self.total
                    .map_or(0.0, |n| n.saturating_sub(self.bytes) as f64 / speed)
            } else {
                0.0
            },
            state: state.into(),
        });
    }
}

impl Engine {
    pub fn run(mut self, mut emit: impl FnMut(Progress)) -> Finished {
        self.src.client.interrupt = self.control.interrupt.clone();
        let start = Instant::now();
        let mut meter = Meter {
            emit: &mut emit,
            total: self.src.info.size,
            retries: &self.control.retries,
            samples: std::collections::VecDeque::from([(start, 0)]),
            last: start,
            resumed: 0,
            bytes: 0,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let result = self.transfer(&mut meter);
            if result.is_err() {
                self.control.transition(FAILED);
                meter.update(
                    0,
                    if self.control.cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    },
                    true,
                );
            }
            result
        }))
        .unwrap_or_else(|_| Err("下载线程异常退出".into()));
        if result.is_err() {
            self.control.transition(FAILED);
        }
        let cancelled = self.control.cancelled();
        let elapsed = start.elapsed().as_secs_f64();
        let ok = result.is_ok();
        let message = if cancelled {
            "已取消，未发布目标文件".into()
        } else {
            result.unwrap_or_else(|e| e)
        };
        Finished {
            ok,
            cancelled,
            path: self.out_path,
            elapsed,
            avg_speed: meter.bytes.saturating_sub(meter.resumed) as f64 / elapsed.max(0.001),
            errors: if ok || cancelled {
                vec![]
            } else {
                vec![message.clone()]
            },
            message,
        }
    }

    fn transfer(&self, meter: &mut Meter) -> Result<String, String> {
        validate_options(self.conns, self.chunk)?;
        self.control.check()?;
        let info = &self.src.info;
        let size = info.size.unwrap_or(0);
        let chunk = if self.chunk == 0 {
            let suggested = (size / (self.conns as u64 * 3)).clamp(MIB, 16 * MIB);
            suggested / (MIB / 4) * (MIB / 4)
        } else {
            self.chunk
        };
        if info.ranged && size.div_ceil(chunk) > MAX_BLOCKS as u64 {
            return Err("分段数过多，请增大分段或使用其他下载方式".into());
        }
        let mut output = Output::open(&self.out_path, &self.src, || self.control.check())?;
        let message = if info.ranged {
            self.ranges(&mut output, meter, chunk)?;
            if self.verify {
                self.verify_sample(&mut output, meter)?;
                "下载完成，抽样校验通过"
            } else {
                "下载完成，未启用抽样校验"
            }
        } else {
            let transfer = self.stream(&output, meter);
            if info.size.is_none() {
                // 取消或失败也保存实际已写长度，以便同一来源重试时安全地从头下载。
                output.record_stream_length(meter.bytes)?;
            }
            transfer?
        };
        self.control.check()?;
        output.sync_before_publish()?;
        if !self.control.transition(PUBLISHING) {
            return Err("已停止".into());
        }
        output.publish()?;
        Ok(message.into())
    }

    fn stream(&self, output: &Output, meter: &mut Meter) -> Result<&'static str, String> {
        self.control.check()?;
        let src = &self.src;
        let url = src.direct();
        let mut resp = src.client.request(src.client.connect(&url)?, &url, &[])?;
        let expected = src.info.validate(&resp, None)?;
        meter.total = expected;
        if expected.is_none() {
            meter.update(1, "downloading", true);
        }
        let writer = output.writer();
        read_body(&mut resp, expected, &self.control, |offset, data| {
            writer.write(offset, data, || self.control.check())?;
            meter.bytes = offset + data.len() as u64;
            meter.update(1, "downloading", false);
            Ok(())
        })?;
        meter.total = Some(meter.bytes);
        meter.update(0, "finishing", true);
        Ok(if expected.is_none() {
            "下载完成，已核对传输结束标记；无预告总长度，未做抽样校验"
        } else {
            "下载完成，已核对长度；不支持可靠分段，未做抽样校验"
        })
    }

    fn ranges(&self, output: &mut Output, meter: &mut Meter, chunk: u64) -> Result<(), String> {
        let size = self.src.info.size.ok_or("分段下载需要已知文件长度")?;
        let tasks = plan(size, chunk, output.blocks())?;
        meter.resumed = output.blocks().iter().map(|b| b.end - b.start + 1).sum();
        meter.bytes = meter.resumed;
        let workers = tasks.len().min(self.conns as usize);
        let queue = Mutex::new(tasks.into_iter());
        let active = AtomicU64::new(0);
        let writer = output.writer();
        let mut failure = None;
        let mut updated = Instant::now();
        let mut dirty = false;
        thread::scope(|scope| {
            // 接收端必须在 scope 内析构，以便协调线程异常时唤醒阻塞的发送方。
            let (tx, rx) = mpsc::sync_channel(workers.max(1));
            for _ in 0..workers {
                let tx = tx.clone();
                let (queue, active, writer) = (&queue, &active, &writer);
                let worker = thread::Builder::new().spawn_scoped(scope, move || {
                    let mut conn = Conn::default();
                    while self.control.check().is_ok() {
                        let task = queue.lock().unwrap().next();
                        let Some((a, b)) = task else { break };
                        active.fetch_add(1, Ordering::Relaxed);
                        let result = conn.block(self, writer, a, b);
                        active.fetch_sub(1, Ordering::Relaxed);
                        let failed = result.is_err();
                        if tx.send(result).is_err() || failed {
                            break;
                        }
                    }
                });
                if let Err(e) = worker {
                    self.control.transition(FAILED);
                    failure = Some(format!("无法启动下载线程：{e}"));
                    break;
                }
            }
            drop(tx);
            // 断点失败也必须先等所有线程退出，然后才可交还会话。
            loop {
                match rx.recv_timeout(Duration::from_millis(300)) {
                    Ok(Ok(block)) => {
                        meter.bytes += block.end - block.start + 1;
                        output.record(block);
                        dirty = true;
                    }
                    Ok(Err(e)) => {
                        self.control.transition(FAILED);
                        failure.get_or_insert(e);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                meter.update(active.load(Ordering::Relaxed) as u32, "downloading", false);
                if dirty && updated.elapsed() >= Duration::from_secs(4) && failure.is_none() {
                    if let Err(e) = output.checkpoint() {
                        self.control.transition(FAILED);
                        failure = Some(e);
                    } else {
                        dirty = false;
                        updated = Instant::now();
                    }
                }
            }
        });
        if dirty {
            output.checkpoint()?;
        }
        if let Some(e) = failure {
            return Err(e);
        }
        self.control.check()?;
        if meter.bytes != size {
            return Err("下载未完成".into());
        }
        meter.update(0, "finishing", true);
        Ok(())
    }

    fn verify_sample(&self, output: &mut Output, meter: &mut Meter) -> Result<(), String> {
        let size = self.src.info.size.ok_or("分段下载需要已知文件长度")?;
        let window = 128 * 1024;
        let n = if size <= window {
            1
        } else if size < 64 * MIB {
            3
        } else {
            5
        };
        let mut conn = Conn::default();
        for i in 1..=n {
            self.control.check()?;
            meter.update(0, &format!("verifying {i}/{n}"), true);
            let centre = size / (n + 1) * i;
            let a = centre
                .saturating_sub(window / 2)
                .min(size.saturating_sub(window));
            let b = (a + window).min(size) - 1;
            let mut local = vec![0; (b - a + 1) as usize];
            output.read(a, &mut local)?;
            let mut resp = conn
                .range(self, a, b)
                .map_err(|e| format!("抽样校验未完成：{e}"))?;
            let mut matches = true;
            read_body(
                &mut resp,
                Some(b - a + 1),
                &self.control,
                |offset, bytes| {
                    let begin = offset as usize;
                    matches &= &local[begin..begin + bytes.len()] == bytes;
                    Ok(())
                },
            )?;
            if !matches {
                output.invalidate()?;
                return Err("抽样校验失败，已作废断点，未发布目标文件".into());
            }
        }
        Ok(())
    }
}
