//! 启动器自己的设置：`%APPDATA%\PCL Warband\warband.txt`，格式与旧版完全一致。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::util::atomic_replace;
use crate::warband::WarbandRuntime;

pub const APP_DATA_NAME: &str = "PCL Warband";
pub const SETTINGS_FILE: &str = "warband.txt";

/// 可通过该环境变量重定向数据目录（测试与便携模式用）。
pub const DATA_DIR_ENV: &str = "PCL_WARBAND_DATA_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub game_path: String,
    pub module: String,
    pub runtime: WarbandRuntime,
    pub no_intro: bool,
    pub extra_args: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            game_path: String::new(),
            module: String::new(),
            runtime: WarbandRuntime::X64,
            no_intro: true,
            extra_args: String::new(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        match fs::read_to_string(settings_path()) {
            Ok(text) => parse_settings(&text),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        save_settings_to(&settings_path(), self)
    }
}

/// `%APPDATA%\PCL Warband`（或 PCL_WARBAND_DATA_DIR 指定的目录）。
pub fn data_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os(DATA_DIR_ENV) {
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_DATA_NAME)
}

pub fn settings_path() -> PathBuf {
    data_dir().join(SETTINGS_FILE)
}

pub fn parse_settings(text: &str) -> Settings {
    let mut s = Settings::default();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "GamePath" => s.game_path = value.to_string(),
            "Module" => s.module = value.to_string(),
            "Runtime" => {
                s.runtime = match value.parse::<u8>().unwrap_or(1) {
                    0 => WarbandRuntime::X86,
                    2 => WarbandRuntime::Dedicated,
                    3 => WarbandRuntime::DedicatedX64,
                    _ => WarbandRuntime::X64,
                };
            }
            "NoIntro" => s.no_intro = value == "1",
            "ExtraArgs" => s.extra_args = value.to_string(),
            _ => {}
        }
    }
    s
}

pub fn serialize_settings(s: &Settings) -> String {
    let mut out = String::new();
    out.push_str("GamePath=");
    out.push_str(&s.game_path);
    out.push_str("\r\nModule=");
    out.push_str(&s.module);
    out.push_str("\r\nRuntime=");
    out.push_str(&s.runtime.index().to_string());
    out.push_str("\r\nNoIntro=");
    out.push_str(if s.no_intro { "1" } else { "0" });
    out.push_str("\r\nExtraArgs=");
    out.push_str(&s.extra_args);
    out.push_str("\r\n");
    out
}

pub fn save_settings_to(path: &Path, s: &Settings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    let temp = PathBuf::from(os);
    fs::write(&temp, serialize_settings(s))?;
    atomic_replace(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_settings() {
        let s = Settings {
            game_path: r"D:\game\MountBlade Warband".into(),
            module: "Native".into(),
            runtime: WarbandRuntime::X86,
            no_intro: false,
            extra_args: "-x 1".into(),
        };
        let text = serialize_settings(&s);
        assert_eq!(parse_settings(&text), s);
    }

    #[test]
    fn defaults() {
        let s = parse_settings("GamePath=X\nModule=Native\n");
        assert_eq!(s.runtime, WarbandRuntime::X64);
        assert!(s.no_intro);
        assert_eq!(s.game_path, "X");
    }
}
