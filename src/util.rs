//! 小工具：尺寸格式化、时间戳、Windows 文件/URL 打开与原子替换等。

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

/// 与旧版 `WarbandUtil.FormatSize` 相同的输出风格。
pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit <= 1 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `yyyyMMdd_HHmmss`，用于备份文件名。
pub fn now_stamp() -> String {
    chrono::Local::now().format("%Y%m%d_%H%M%S").to_string()
}

/// `yyyyMMdd-HHmmss`，用于默认下载文件名。
pub fn now_stamp_dash() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// 读取文本文件，非法 UTF-8 用替换字符兜底（用于游戏日志 / INI）。
pub fn read_to_string_lossy(path: &Path) -> io::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 把临时文件替换到目标位置。Windows 上使用 MoveFileExW(REPLACE_EXISTING)。
pub fn atomic_replace(temp: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let src = wide_null(temp.as_os_str());
        let dst = wide_null(destination.as_os_str());
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(temp, destination)
    }
}

#[cfg(windows)]
pub fn wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// 用系统默认程序打开一个 URL。
pub fn open_url(url: &str) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let op = wide_null(OsStr::new("open"));
        let target = wide_null(OsStr::new(url));
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        result as isize > 32
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        false
    }
}

/// 在资源管理器中打开文件夹。
pub fn open_folder(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let op = wide_null(OsStr::new("open"));
        let target = wide_null(path.as_os_str());
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        result as isize > 32
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// 打开资源管理器并选中文件（`explorer /select,<path>`）。
pub fn reveal_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(path.as_os_str());
        Command::new("explorer.exe")
            .arg(arg)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// URL 百分号编码（空格编码为 %20），用于百度站内搜索链接。
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.as_bytes() {
        let c = *b;
        let unreserved = c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{:02X}", c));
        }
    }
    out
}

/// 将字符串安全地用作单个文件名（替换 Windows 非法字符）。
pub fn sanitize_file_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    if out.is_empty() {
        "download".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1 KB");
        assert_eq!(format_size(1536 * 1024), "1.5 MB");
    }

    #[test]
    fn encodes() {
        assert_eq!(percent_encode("site:bbs a"), "site%3Abbs%20a");
        assert_eq!(sanitize_file_name("a:b/c\\d"), "a_b_c_d");
    }
}
