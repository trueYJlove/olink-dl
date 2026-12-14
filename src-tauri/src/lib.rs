//! Tauri 命令层：探测链接、启动下载、取消、打开文件夹。

mod chunked;
#[cfg(test)]
mod download_tests;
mod engine;
mod net;
mod output;
mod session;
mod source;

use engine::Engine;
use net::HttpClient;
use serde::Serialize;
use session::Sessions;
use source::Source;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, State};

#[derive(Serialize, Clone)]
pub struct ProbeResult {
    filename: String,
    size: Option<u64>,
    ranged: bool,
    host: String,
    save_dir: String,
}

#[derive(Serialize, Clone)]
pub struct ProbeError {
    message: String,
}

fn default_dir() -> PathBuf {
    // 优先使用「下载」文件夹，否则退回当前目录
    if let Ok(home) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(&home).join("Downloads");
        if p.is_dir() {
            return p;
        }
        return PathBuf::from(home);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

async fn resolve(url: String, client: HttpClient) -> Result<Source, String> {
    tauri::async_runtime::spawn_blocking(move || Source::new(&url, client))
        .await
        .map_err(|_| "解析线程异常退出".to_string())?
}

#[tauri::command]
async fn probe(url: String, insecure: bool) -> Result<ProbeResult, ProbeError> {
    let info = resolve(url, HttpClient::new(insecure, 25))
        .await
        .map_err(|message| ProbeError { message })?
        .info;
    Ok(ProbeResult {
        filename: info.filename,
        size: info.size,
        ranged: info.ranged,
        host: info.direct_host,
        save_dir: default_dir().to_string_lossy().to_string(),
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn start(
    app: AppHandle,
    state: State<'_, Sessions>,
    url: String,
    out_path: String,
    conns: u32,
    chunk: u64,
    insecure: bool,
    verify: bool,
) -> Result<(), String> {
    engine::validate_options(conns, chunk)?;
    let path = PathBuf::from(&out_path);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("请指定文件名")?;
    if source::safe_filename(name) != name || out_path.ends_with(['/', '\\']) {
        return Err("保存文件名无效，请更换文件名".into());
    }
    let session = state.reserve()?;
    let mut client = HttpClient::new(insecure, 25);
    client.interrupt = session.control.interrupt.clone();
    let resolved = resolve(url, client).await;
    session.control.check()?;
    let src = resolved?;
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目录: {e}"))?;
    }
    let started = serde_json::json!({
        "path":out_path,
        "size":src.info.size,
        "ranged":src.info.ranged,
        "filename":src.info.filename,
    });
    let engine = Engine {
        src,
        out_path,
        conns,
        chunk,
        verify,
        control: session.control.clone(),
    };
    // 三类事件由同一线程顺序转发，不让尾部进度覆盖完成状态。
    std::thread::Builder::new()
        .name("download".into())
        .spawn(move || {
            let _ = app.emit("dl://started", started);
            let finished = engine.run(|progress| {
                let _ = app.emit("dl://progress", progress);
            });
            let _ = app.emit("dl://finished", finished);
            drop(session);
        })
        .map_err(|e| format!("无法启动下载线程：{e}"))?;
    Ok(())
}

#[tauri::command]
fn cancel(state: State<'_, Sessions>) -> bool {
    state.cancel()
}

#[tauri::command]
fn reveal(path: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let p = std::path::absolute(path).map_err(|e| format!("保存路径无效：{e}"))?;
        let arg = if p.is_file() {
            format!("/select,{}", p.display())
        } else if p.is_dir() {
            p.display().to_string()
        } else {
            return Err("文件或目录不存在".into());
        };
        let shell = std::env::var_os("SystemRoot").ok_or("找不到系统目录")?;
        std::process::Command::new(PathBuf::from(shell).join("explorer.exe"))
            .arg(arg)
            .spawn()
            .map_err(|e| format!("无法打开资源管理器: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Err("当前平台不支持".into())
    }
}

#[tauri::command]
fn open_dir() -> String {
    default_dir().to_string_lossy().to_string()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(Sessions::default())
        .invoke_handler(tauri::generate_handler![
            probe, start, cancel, reveal, open_dir
        ])
        .run(tauri::generate_context!())
        .expect("Tauri 启动失败");
}
