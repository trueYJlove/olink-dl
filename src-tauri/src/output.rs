//! 唯一可写目标是锁定的同目录临时文件；最终文件只在完整、已落盘后以不覆盖方式发布。

use crate::source::Source;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

pub const MAX_BLOCKS: usize = 262_144;
const MAX_STATE: u64 = 40 * 1024 * 1024;
const CONFLICT: &str = "临时文件与断点不匹配。请另选保存位置或先备份原文件";

#[derive(Serialize, Deserialize, Debug)]
pub struct Block {
    pub start: u64,
    pub end: u64,
    pub sha256: String,
}

#[derive(Serialize, Deserialize)]
struct State {
    version: u8,
    source: String,
    validator: Option<String>,
    size: u64,
    blocks: Vec<Block>,
}

pub struct Output {
    path: String,
    part: String,
    state_path: String,
    file: Arc<Mutex<File>>,
    state: State,
}

fn regular(path: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err("目标或临时路径不是普通文件，请更换保存位置".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("检查保存路径失败：{e}")),
    }
}

impl State {
    fn load(path: &str) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("读取断点失败：{e}"))?;
        if file.metadata().map_err(|e| e.to_string())?.len() > MAX_STATE {
            return Err("断点文件过大".into());
        }
        let mut buf = Vec::new();
        file.take(MAX_STATE + 1)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        let state: Self = serde_json::from_slice(&buf).map_err(|_| CONFLICT)?;
        if state.version != 2 || state.blocks.len() > MAX_BLOCKS {
            return Err(CONFLICT.into());
        }
        Ok(state)
    }

    // 只信任文件内真实存在、互不重叠且摘要相符的块；不将区间长度之和当作完整性证明。
    fn validate(
        &mut self,
        file: &mut File,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        self.blocks.sort_unstable_by_key(|b| b.start);
        let mut next = 0;
        let mut buf = vec![0; 64 * 1024];
        for b in &self.blocks {
            if b.start < next
                || b.end < b.start
                || b.end >= self.size
                || b.end - b.start >= 16 * 1024 * 1024
            {
                return Err(CONFLICT.into());
            }
            next = b.end + 1;
            file.seek(SeekFrom::Start(b.start))
                .map_err(|e| e.to_string())?;
            let mut h = Sha256::new();
            let mut left = next - b.start;
            while left != 0 {
                check()?;
                let n = left.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n])
                    .map_err(|e| format!("读取断点数据失败：{e}"))?;
                h.update(&buf[..n]);
                left -= n as u64;
            }
            if b.sha256 != format!("{:x}", h.finalize()) {
                return Err("断点文件内容已变化，请使用新文件名重新下载".into());
            }
        }
        Ok(())
    }
}

impl Output {
    pub fn open(
        path: &str,
        src: &Source,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<Self, String> {
        if regular(path)? {
            return Err("目标文件已存在，不会覆盖。请更换文件名".into());
        }
        let part = format!("{path}.olinkpart");
        let state_path = format!("{path}.olinkstate");
        let existing = regular(&part)?;
        if existing != regular(&state_path)? {
            return Err(CONFLICT.into());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(!existing)
            .open(&part)
            .map_err(|e| format!("无法打开临时文件：{e}"))?;
        file.try_lock()
            .map_err(|e| format!("临时文件正被占用或不支持加锁：{e}"))?;
        let info = &src.info;
        let mut state = State {
            version: 2,
            source: src.identity(),
            // 未知长度从空文件开始，单连接中断后只记实际长度，不复用任何块。
            size: info.size.unwrap_or(0),
            validator: info
                .etag
                .as_ref()
                .filter(|_| info.ranged)
                .map(|s| format!("{:x}", Sha256::digest(s.as_bytes()))),
            blocks: Vec::new(),
        };
        if existing {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if file.metadata().map_err(|e| e.to_string())?.nlink() != 1 {
                    return Err(CONFLICT.into());
                }
            }
            let mut old = State::load(&state_path)?;
            if old.source != state.source
                || file.metadata().map_err(|e| e.to_string())?.len() != old.size
            {
                return Err(CONFLICT.into());
            }
            if state.validator.is_some()
                && state.validator == old.validator
                && state.size == old.size
            {
                old.validate(&mut file, &check)?;
                state.blocks = old.blocks;
            }
        }
        let output = Self {
            path: path.into(),
            part,
            state_path,
            file: Arc::new(Mutex::new(file)),
            state,
        };
        let init = output
            .file
            .lock()
            .unwrap()
            .set_len(output.state.size)
            .map_err(|e| format!("无法预分配临时文件：{e}"));
        if let Err(e) = init.and_then(|_| output.save(!existing)) {
            if !existing {
                let _ = fs::remove_file(&output.part);
            }
            return Err(e);
        }
        Ok(output)
    }

    pub fn blocks(&self) -> &[Block] {
        &self.state.blocks
    }
    pub fn record(&mut self, b: Block) {
        self.state.blocks.push(b);
    }
    pub fn invalidate(&mut self) -> Result<(), String> {
        self.state.blocks.clear();
        self.save(false)
    }

    pub fn writer(&self) -> Writer {
        Writer(self.file.clone())
    }
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))
            .and_then(|_| f.read_exact(buf))
            .map_err(|e| format!("校验读取失败：{e}"))
    }

    pub fn record_stream_length(&mut self, bytes: u64) -> Result<(), String> {
        debug_assert!(self.state.validator.is_none() && self.state.blocks.is_empty());
        self.state.size = bytes;
        self.checkpoint()
    }

    pub fn checkpoint(&self) -> Result<(), String> {
        self.save(false)
    }

    fn save(&self, new: bool) -> Result<(), String> {
        self.file
            .lock()
            .unwrap()
            .sync_data()
            .map_err(|e| format!("写入下载数据失败：{e}"))?;
        let tmp = format!("{}.{}.tmp", self.state_path, std::process::id());
        let target = if new { &self.state_path } else { &tmp };
        let f = File::create_new(target).map_err(|e| format!("无法创建断点：{e}"))?;
        let result = (|| -> std::io::Result<()> {
            let mut writer = BufWriter::new(f);
            serde_json::to_writer(&mut writer, &self.state)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            drop(writer);
            if !new {
                fs::rename(&tmp, &self.state_path)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(target);
            return Err(format!("保存断点失败：{e}"));
        }
        Ok(())
    }

    pub fn sync_before_publish(&self) -> Result<(), String> {
        let file = self.file.lock().unwrap();
        if file.metadata().map_err(|e| e.to_string())?.len() != self.state.size {
            return Err("发布前文件长度已变化".into());
        }
        file.sync_all()
            .map_err(|e| format!("保存下载数据失败：{e}"))?;
        Ok(())
    }

    pub fn publish(&self) -> Result<(), String> {
        // rename 在常用平台会覆盖目标；hard_link 在同目录原子创建且不覆盖，失败时保留可恢复文件。
        fs::hard_link(&self.part, &self.path).map_err(|e| {
            format!("发布失败（目标已存在或文件系统不支持硬链接），已保留临时文件：{e}")
        })?;
        let _ = fs::remove_file(&self.state_path);
        let _ = fs::remove_file(&self.part);
        Ok(())
    }
}

pub struct Writer(Arc<Mutex<File>>);
impl Writer {
    pub fn write(
        &self,
        offset: u64,
        buf: &[u8],
        check: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut f = self.0.lock().unwrap();
        check()?;
        f.seek(SeekFrom::Start(offset))
            .and_then(|_| f.write_all(buf))
            .map_err(|e| format!("写入临时文件失败：{e}"))
    }
}
