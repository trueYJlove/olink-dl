// Release 下不弹控制台；但启动失败时必须让用户看到原因，而不是"点了没反应"。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
fn show_error_box(msg: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: *mut u8, text: *const u16, caption: *const u16, utype: u32) -> i32;
    }
    const MB_ICONERROR: u32 = 0x0000_0010;
    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let text = wide(msg);
    let cap = wide("olink-dl 启动失败");
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            cap.as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn show_error_box(msg: &str) {
    eprintln!("{msg}");
}

fn main() {
    // 捕获 panic，转成可读的弹窗
    std::panic::set_hook(Box::new(|info| {
        let msg = info.to_string();
        let friendly = if msg.contains("拒绝访问") || msg.contains("os error 5") {
            "无法创建应用窗口（拒绝访问）。

可能原因：
· WebView2 运行时未安装或损坏 —— 请安装：
  https://developer.microsoft.com/microsoft-edge/webview2/
· WebView2 的用户数据目录没有写入权限
· 安全软件（如杀软 / 沙箱）阻止了 WebView2 子进程

详细错误：
"
        } else {
            "程序启动时发生错误：

"
        };
        show_error_box(&format!("{friendly}{msg}"));
    }));

    if let Err(e) = std::panic::catch_unwind(olink_dl_lib::run) {
        let msg = e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "未知错误".to_string());
        show_error_box(&format!("程序异常退出：\n{msg}"));
        std::process::exit(1);
    }
}
