// 隐藏控制台窗口（release 下无窗口）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    olink_dl_lib::run()
}
