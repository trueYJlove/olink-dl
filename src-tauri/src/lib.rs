//! Tauri 命令层：探测链接、启动下载、取消、打开文件夹。

mod engine;
mod net;
mod source;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use engine::{Engine, Finished, Progress};
use net::HttpClient;
use source::{safe_filename, ArcSource, Source};

#[derive(Serialize, Clone)]
pub struct ProbeResult {
    filename: String,
    size: u64,
    ranged: bool,
    host: String,
    save_dir: String,
}

#[derive(Serialize, Clone)]
pub struct ProbeError {
    message: String,
}

struct Session {
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct AppState {
    session: Arc<Mutex<Option<Session>>>,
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

#[tauri::command]
async fn probe(url: String, insecure: bool) -> Result<ProbeResult, ProbeError> {
    let client = HttpClient::new(insecure, 25);
    let src = Source::new(&url, client).map_err(|e| ProbeError { message: e })?;
    let info = src.info().ok_or(ProbeError {
        message: "未能获取文件信息".into(),
    })?;
    Ok(ProbeResult {
        filename: safe_filename(&info.filename),
        size: info.size,
        ranged: info.ranged,
        host: info.direct_host,
        save_dir: default_dir().to_string_lossy().to_string(),
    })
}

#[tauri::command]
async fn start(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    out_path: String,
    conns: u32,
    chunk: u64,
    insecure: bool,
    verify: bool,
) -> Result<(), String> {
    {
        let guard = state.session.lock().unwrap();
        if let Some(s) = guard.as_ref() {
            if !s.cancelled.load(Ordering::Relaxed) {
                return Err("已有下载任务在进行".into());
            }
        }
    }

    let client = HttpClient::new(insecure, 25);
    let src: ArcSource = Arc::new(Source::new(&url, client.clone()).map_err(|e| e)?);
    let info = src.info().ok_or("未能获取文件信息")?;

    if let Some(parent) = PathBuf::from(&out_path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目录: {e}"))?;
        }
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let downloaded = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(Mutex::new(Vec::new()));

    {
        let mut guard = state.session.lock().unwrap();
        *guard = Some(Session {
            cancelled: cancelled.clone(),
        });
    }

    let engine = Engine {
        src,
        out_path: out_path.clone(),
        conns,
        chunk,
        client,
        cancelled: cancelled.clone(),
        downloaded,
        errors,
        verify,
    };

    let (tx, rx) = std::sync::mpsc::channel::<Progress>();
    let (dtx, drx) = std::sync::mpsc::channel::<Finished>();

    // 进度转发到前端
    let app_progress = app.clone();
    std::thread::spawn(move || {
        for p in rx {
            let _ = app_progress.emit("dl://progress", p);
        }
    });

    let app_done = app.clone();
    let session_ref = state.session.clone();
    std::thread::spawn(move || {
        for f in drx {
            if let Ok(mut guard) = session_ref.lock() {
                *guard = None;
            }
            let _ = app_done.emit("dl://finished", f);
        }
    });

    engine.start(tx, dtx);

    // 记录文件信息，供前端展示
    let _ = app.emit(
        "dl://started",
        serde_json::json!({
            "path": out_path,
            "size": info.size,
            "ranged": info.ranged,
            "filename": info.filename,
        }),
    );
    Ok(())
}

#[tauri::command]
fn cancel(state: State<'_, AppState>) -> bool {
    let mut guard = state.session.lock().unwrap();
    match guard.as_mut() {
        Some(s) => {
            s.cancelled.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

#[tauri::command]
fn reveal(path: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let p = PathBuf::from(&path);
        let arg = if p.is_file() {
            format!("/select,{}", p.display())
        } else {
            p.display().to_string()
        };
        std::process::Command::new("explorer")
            .arg(arg)
            .spawn()
            .map_err(|e| format!("无法打开资源管理器: {e}"))?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err("当前平台不支持".into())
}

#[tauri::command]
fn open_dir() -> String {
    default_dir().to_string_lossy().to_string()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            probe, start, cancel, reveal, open_dir
        ])
        .run(tauri::generate_context!())
        .expect("Tauri 启动失败");
}
