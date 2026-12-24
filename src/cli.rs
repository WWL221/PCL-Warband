//! 无界面命令行开关（与旧版 PCL 战团版保持一致）。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::download::{self, DownloadState};
use crate::settings::Settings;
use crate::util::format_size;
use crate::{warband, wse2};

pub const HELP_TEXT: &str = r#"PCL 战团版（Rust 重写）

用法：
  pcl-warband.exe                                打开图形界面
  pcl-warband.exe --warband-launch               按已保存设置无界面启动一次战团
  pcl-warband.exe --warband-download <url> [目录] 无界面下载（默认保存到 Modules）
  pcl-warband.exe --warband-install-wse2 [目录]   安装内置 WSE2（默认用已保存的游戏目录）
  pcl-warband.exe --version                      显示版本
  pcl-warband.exe --help                         显示本帮助

设置与旧版共用：%APPDATA%\PCL Warband\warband.txt
"#;

pub fn print_help() {
    print!("{HELP_TEXT}");
}

fn arg_strings(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// 处理命令行参数。返回 Some(exit_code) 表示已处理完；None 表示应打开 GUI。
pub fn run(args: &[OsString]) -> Option<i32> {
    if args.is_empty() {
        return None;
    }
    let s = arg_strings(args);
    match s[0].as_str() {
        "--help" | "-h" | "/?" => {
            print_help();
            Some(0)
        }
        "--version" | "-V" => {
            println!("PCL 战团版 {}（Rust 重写）", env!("CARGO_PKG_VERSION"));
            Some(0)
        }
        "--warband-install-wse2" => Some(cmd_install_wse2(&s)),
        "--warband-download" => Some(cmd_download(&s)),
        "--warband-launch" => Some(cmd_launch()),
        other => {
            eprintln!("未知参数：{other}\n");
            print_help();
            Some(2)
        }
    }
}

fn cmd_install_wse2(args: &[String]) -> i32 {
    let settings = Settings::load();
    let dir = if args.len() > 1 {
        args[1].clone()
    } else {
        settings.game_path.clone()
    };
    let path = Path::new(dir.trim());
    let report = wse2::install_bundled_wse2(path);
    println!("{report}");
    if wse2::wse2_missing(path).is_empty() && path.is_dir() {
        0
    } else {
        1
    }
}

fn cmd_download(args: &[String]) -> i32 {
    let Some(url) = args.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        eprintln!("用法：--warband-download <url> [保存目录]");
        return 2;
    };
    let settings = Settings::load();
    let dir = if args.len() > 2 {
        PathBuf::from(&args[2])
    } else if settings.game_path.trim().is_empty() {
        PathBuf::from("Modules")
    } else {
        Path::new(settings.game_path.trim()).join("Modules")
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("创建保存目录失败：{e}");
        return 1;
    }
    let mut name = download::guess_file_name(url);
    if name.is_empty() {
        name = format!("download-{}", crate::util::now_stamp_dash());
    }
    let save_path = dir.join(&name);
    println!("开始下载：{url}\n保存到：{}", save_path.display());
    let task =
        download::DownloadTask::new(0, url.to_string(), name, save_path.clone(), 8, false, None);
    task.start();
    let mut last_report = Instant::now();
    loop {
        let snap = task.snapshot();
        if matches!(
            snap.state,
            DownloadState::Completed | DownloadState::Failed | DownloadState::Canceled
        ) {
            match snap.state {
                DownloadState::Completed => {
                    println!("下载完成：{}", save_path.display());
                    return 0;
                }
                _ => {
                    let msg = if snap.error.is_empty() {
                        snap.message
                    } else {
                        snap.error
                    };
                    eprintln!("下载失败：{msg}");
                    return 1;
                }
            }
        }
        if last_report.elapsed() >= Duration::from_secs(2) {
            last_report = Instant::now();
            if snap.total_bytes > 0 {
                println!(
                    "  {} / {} ({:.1}%)",
                    format_size(snap.downloaded_bytes),
                    format_size(snap.total_bytes),
                    snap.downloaded_bytes as f64 * 100.0 / snap.total_bytes as f64
                );
            } else {
                println!("  {}", format_size(snap.downloaded_bytes));
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn cmd_launch() -> i32 {
    let settings = Settings::load();
    let game_path = Path::new(settings.game_path.trim());
    let module = warband::find_module(game_path, &settings.module);
    match warband::launch(
        game_path,
        module.as_ref(),
        settings.runtime,
        settings.no_intro,
        &settings.extra_args,
    ) {
        Ok(pid) => {
            println!("已启动战团（PID {pid}）");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
