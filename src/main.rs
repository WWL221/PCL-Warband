// 发布版为 Windows GUI 子系统（不闪黑框）；命令行调用时由 console::attach_parent_console 附着父控制台。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if !args.is_empty() {
        pcl_warband::console::attach_parent_console();
        if let Some(code) = pcl_warband::cli::run(&args) {
            std::process::exit(code);
        }
    }

    if let Err(err) = pcl_warband::app::run_gui() {
        eprintln!("启动图形界面失败：{err}");
        std::process::exit(1);
    }
}
