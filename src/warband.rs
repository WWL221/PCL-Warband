//! 战团 / WSE2 的定位、模块扫描、命令行拼装、启动、体检与崩溃速诊。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use regex::Regex;

use crate::config;
use crate::util::{format_size, read_to_string_lossy};

pub const WARBAND_EXE_X86: &str = "mb_warband_wse2.exe";
pub const WARBAND_EXE_X64: &str = "mb_warband_wse2_x64.exe";
pub const WARBAND_EXE_DEDICATED: &str = "mb_warband_wse2_dedicated.exe";
pub const WARBAND_EXE_DEDICATED_X64: &str = "mb_warband_wse2_dedicated_x64.exe";
pub const WARBAND_STEAM_APPID: &str = "48700";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WarbandRuntime {
    X86,
    #[default]
    X64,
    Dedicated,
    DedicatedX64,
}

impl WarbandRuntime {
    pub const ALL: [WarbandRuntime; 4] = [
        WarbandRuntime::X86,
        WarbandRuntime::X64,
        WarbandRuntime::Dedicated,
        WarbandRuntime::DedicatedX64,
    ];

    pub fn index(self) -> u8 {
        match self {
            WarbandRuntime::X86 => 0,
            WarbandRuntime::X64 => 1,
            WarbandRuntime::Dedicated => 2,
            WarbandRuntime::DedicatedX64 => 3,
        }
    }

    pub fn from_index(value: u8) -> Self {
        match value {
            0 => WarbandRuntime::X86,
            2 => WarbandRuntime::Dedicated,
            3 => WarbandRuntime::DedicatedX64,
            _ => WarbandRuntime::X64,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            WarbandRuntime::X86 => "x86 客户端（32 位，2GB 地址空间）",
            WarbandRuntime::X64 => "x64 客户端（64 位，推荐）",
            WarbandRuntime::Dedicated => "专用服务器 x86",
            WarbandRuntime::DedicatedX64 => "专用服务器 x64",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            WarbandRuntime::X86 => "32 位（x86）",
            WarbandRuntime::X64 => "64 位（x64）",
            WarbandRuntime::Dedicated => "专用服务器 x86",
            WarbandRuntime::DedicatedX64 => "专用服务器 x64",
        }
    }

    pub fn exe_name(self) -> &'static str {
        match self {
            WarbandRuntime::X86 => WARBAND_EXE_X86,
            WarbandRuntime::X64 => WARBAND_EXE_X64,
            WarbandRuntime::Dedicated => WARBAND_EXE_DEDICATED,
            WarbandRuntime::DedicatedX64 => WARBAND_EXE_DEDICATED_X64,
        }
    }

    pub fn is_dedicated(self) -> bool {
        matches!(
            self,
            WarbandRuntime::Dedicated | WarbandRuntime::DedicatedX64
        )
    }

    pub fn is_32_bit(self) -> bool {
        matches!(self, WarbandRuntime::X86 | WarbandRuntime::Dedicated)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModuleInfo {
    pub folder: String,
    pub full_path: PathBuf,
    pub internal_name: String,
    pub compatible: String,
    pub has_module_ini: bool,
    pub resource_size: u64,
    pub big_files: Vec<String>,
}

impl ModuleInfo {
    pub fn resource_text(&self) -> String {
        format_size(self.resource_size)
    }

    pub fn detail_text(&self) -> String {
        let mut parts = Vec::new();
        if !self.internal_name.is_empty() {
            parts.push(self.internal_name.clone());
        }
        if !self.compatible.is_empty() {
            parts.push(format!("兼容 {}", self.compatible));
        }
        parts.push(self.resource_text());
        if !self.has_module_ini {
            parts.push("无 module.ini".to_string());
        }
        parts.join(" · ")
    }
}

/// 去掉 INI 值后面的 `#` / `;` 行内注释（只有前面是空白时才视为注释）。
pub fn strip_inline_comment(raw: &str) -> String {
    for (i, c) in raw.char_indices() {
        if c == '#' || c == ';' {
            let at_start = i == 0;
            let after_space = raw[..i].chars().last().is_some_and(|p| p.is_whitespace());
            if at_start || after_space {
                return raw[..i].trim().to_string();
            }
        }
    }
    raw.trim().to_string()
}

fn apply_module_ini_text(text: &str, info: &mut ModuleInfo) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = strip_inline_comment(value);
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "module_name" => info.internal_name = value,
            "compatible_with_warband" | "compatible_mb" | "compatible_module_version" => {
                info.compatible = value
            }
            _ => {}
        }
    }
}

fn measure_resources(module_directory: &Path, info: &mut ModuleInfo) {
    let resource_directory = module_directory.join("Resource");
    if !resource_directory.is_dir() {
        return;
    }
    let mut count = 0usize;
    let mut stack = vec![resource_directory];
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            count += 1;
            if count > 20_000 {
                return;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let size = meta.len();
                info.resource_size = info.resource_size.saturating_add(size);
                let is_brf = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("brf"));
                if is_brf && size >= 512 * 1024 * 1024 {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    info.big_files
                        .push(format!("{} {}", name, format_size(size)));
                }
            }
        }
    }
}

/// 扫描 `<游戏目录>\Modules\*`。
pub fn scan_modules(game_path: &Path) -> Vec<ModuleInfo> {
    let mut result = Vec::new();
    if game_path.as_os_str().is_empty() {
        return result;
    }
    let modules_path = game_path.join("Modules");
    let Ok(read_dir) = fs::read_dir(&modules_path) else {
        return result;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().into_owned();
        let mut info = ModuleInfo {
            folder: folder.clone(),
            full_path: path.clone(),
            ..Default::default()
        };
        let ini_path = path.join("module.ini");
        if ini_path.is_file() {
            info.has_module_ini = true;
            if let Ok(text) = read_to_string_lossy(&ini_path) {
                apply_module_ini_text(&text, &mut info);
            }
        }
        measure_resources(&path, &mut info);
        result.push(info);
    }
    result.sort_by(|a, b| {
        a.folder
            .to_lowercase()
            .cmp(&b.folder.to_lowercase())
            .then_with(|| a.folder.cmp(&b.folder))
    });
    result
}

/// 在扫描结果中按文件夹名查找模块（大小写不敏感）。
pub fn find_module(game_path: &Path, folder_name: &str) -> Option<ModuleInfo> {
    if folder_name.trim().is_empty() {
        return None;
    }
    let lower = folder_name.to_lowercase();
    scan_modules(game_path)
        .into_iter()
        .find(|m| m.folder.to_lowercase() == lower)
}

/// 自动定位 Warband：Steam 注册表 → libraryfolders.vdf → 固定盘符兜底。
pub fn detect_game_path() -> Option<PathBuf> {
    let mut libraries: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    #[cfg(windows)]
    {
        let sources: [(&winreg::RegKey, &str); 3] = [
            (&winreg::HKCU, "Software\\Valve\\Steam"),
            (&winreg::HKLM, "SOFTWARE\\WOW6432Node\\Valve\\Steam"),
            (&winreg::HKLM, "SOFTWARE\\Valve\\Steam"),
        ];
        for (root, key_path) in sources {
            let key = root.open_subkey(key_path).ok();
            if let Some(key) = key {
                for value_name in ["SteamPath", "InstallPath"] {
                    if let Ok(raw) = key.get_value::<String, _>(value_name) {
                        add_library(&mut libraries, &mut seen, &raw);
                    }
                }
            }
        }
    }

    let mut candidates: Vec<String> = libraries.clone();
    for library in &libraries {
        let vdf = Path::new(library)
            .join("steamapps")
            .join("libraryfolders.vdf");
        if let Ok(text) = fs::read_to_string(&vdf) {
            candidates.extend(parse_library_folders_vdf(&text));
        } else if let Ok(text) = read_to_string_lossy(&vdf) {
            candidates.extend(parse_library_folders_vdf(&text));
        }
    }

    let mut seen_candidate: HashSet<String> = HashSet::new();
    for candidate in candidates {
        let key = candidate.to_lowercase();
        if !seen_candidate.insert(key) {
            continue;
        }
        let warband = Path::new(&candidate)
            .join("steamapps")
            .join("common")
            .join("MountBlade Warband");
        if warband.is_dir() {
            return Some(warband);
        }
    }

    // 兜底：常见盘符根目录下的 steamapps\common\MountBlade Warband
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        if !Path::new(&root).is_dir() {
            continue;
        }
        let warband = Path::new(&root)
            .join("steamapps")
            .join("common")
            .join("MountBlade Warband");
        if warband.is_dir() {
            return Some(warband);
        }
    }
    None
}

fn add_library(libraries: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    let path = raw.trim().trim_matches('"').trim();
    if path.is_empty() {
        return;
    }
    let key = path.to_lowercase();
    if seen.insert(key) {
        libraries.push(path.to_string());
    }
}

/// 从 `libraryfolders.vdf` 中提取所有 steam 库根目录（新旧两种格式都认）。
pub fn parse_library_folders_vdf(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(re_path) = Regex::new(r#"(?i)"path"\s*"([^"]+)""#) {
        for cap in re_path.captures_iter(text) {
            out.push(cap[1].replace("\\\\", "\\"));
        }
    }
    if let Ok(re_old) = Regex::new(r#"(?m)^\s*"\d+"\s*"([^"]+)""#) {
        for cap in re_old.captures_iter(text) {
            let value = cap[1].replace("\\\\", "\\");
            if !out.iter().any(|p| p.eq_ignore_ascii_case(&value)) {
                out.push(value);
            }
        }
    }
    out
}

/// 空闲（或指定）运行时 exe 的绝对路径；不存在时返回 None。
pub fn exe_path(game_path: &Path, runtime: WarbandRuntime) -> Option<PathBuf> {
    if game_path.as_os_str().is_empty() {
        return None;
    }
    let candidate = game_path.join(runtime.exe_name());
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

pub fn has_any_exe(game_path: &Path) -> bool {
    exe_path(game_path, WarbandRuntime::X86).is_some()
        || exe_path(game_path, WarbandRuntime::X64).is_some()
}

/// 生成传给 WSE2 的参数字符串。
///
/// 重要：WSE2 的解析器不剥引号，且会把 `--module` 之后的非 `-` token 都吃进模块名，
/// 所以模块名不加引号、且 `--module` 必须放最后。调用方必须用 `raw_arg` 传整串参数。
pub fn build_arguments(
    module_folder: &str,
    runtime: WarbandRuntime,
    no_intro: bool,
    extra_args: &str,
) -> String {
    let mut args: Vec<String> = Vec::new();
    if runtime.is_dedicated() {
        args.push("--config-path".to_string());
        args.push("server_config.ini".to_string());
        args.push("-r".to_string());
        args.push(format!("{module_folder}.txt"));
    }
    if no_intro && !runtime.is_dedicated() {
        args.push("--no-intro".to_string());
    }
    if !extra_args.trim().is_empty() {
        args.push(extra_args.trim().to_string());
    }
    args.push("--module".to_string());
    args.push(module_folder.to_string());
    args.join(" ")
}

/// 启动游戏，成功返回子进程 PID；失败返回可直接展示的中文信息。
pub fn launch(
    game_path: &Path,
    module: Option<&ModuleInfo>,
    runtime: WarbandRuntime,
    no_intro: bool,
    extra_args: &str,
) -> Result<u32, String> {
    if game_path.as_os_str().is_empty() {
        return Err("请先选择 Warband 游戏目录。".to_string());
    }
    let Some(module) = module else {
        return Err("请先选择一个模块。".to_string());
    };
    let Some(exe) = exe_path(game_path, runtime) else {
        return Err(format!(
            "游戏目录里没有 {}，请确认 WSE2 已安装。",
            runtime.exe_name()
        ));
    };
    let args = build_arguments(&module.folder, runtime, no_intro, extra_args);
    let mut cmd = Command::new(&exe);
    cmd.current_dir(game_path);
    #[cfg(windows)]
    {
        // 整串原样传入，避免 Rust/系统自动给模块名套引号。
        cmd.raw_arg(&args);
    }
    #[cfg(not(windows))]
    {
        for a in args.split_whitespace() {
            cmd.arg(a);
        }
    }
    match cmd.spawn() {
        Ok(child) => Ok(child.id()),
        Err(e) => Err(format!("启动失败：{e}")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckLevel {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct CheckItem {
    pub level: CheckLevel,
    pub message: String,
}

impl CheckItem {
    pub fn prefix(&self) -> &'static str {
        match self.level {
            CheckLevel::Ok => "✓",
            CheckLevel::Warn => "!",
            CheckLevel::Fail => "×",
        }
    }

    pub fn line(&self) -> String {
        format!("{} {}", self.prefix(), self.message)
    }
}

fn check(level: CheckLevel, message: impl Into<String>) -> CheckItem {
    CheckItem {
        level,
        message: message.into(),
    }
}

/// 启动前体检（对应旧版 `WarbandPreflight`）。
pub fn preflight(
    game_path: &Path,
    module: Option<&ModuleInfo>,
    runtime: WarbandRuntime,
) -> Vec<CheckItem> {
    let mut items = Vec::new();
    if game_path.as_os_str().is_empty() || !game_path.is_dir() {
        items.push(check(CheckLevel::Fail, "游戏目录：未设置或不存在"));
        return items;
    }

    items.push(check(
        CheckLevel::Ok,
        format!("游戏目录：{}", game_path.display()),
    ));
    items.push(if exe_path(game_path, runtime).is_some() {
        check(
            CheckLevel::Ok,
            format!("运行时：{} 已就绪", runtime.exe_name()),
        )
    } else {
        check(
            CheckLevel::Fail,
            format!("运行时：缺少 {}", runtime.exe_name()),
        )
    });

    let app_id_file = game_path.join("steam_appid.txt");
    let app_id = fs::read_to_string(&app_id_file)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    items.push(if app_id == WARBAND_STEAM_APPID {
        check(CheckLevel::Ok, "steam_appid.txt：48700")
    } else {
        check(
            CheckLevel::Warn,
            format!(
                "steam_appid.txt：{}（Warband 应为 48700）",
                if app_id.is_empty() {
                    "缺失"
                } else {
                    app_id.as_str()
                }
            ),
        )
    });

    let has_steam = game_path.join("steam_api_wse2.dll").is_file();
    let has_fmod = game_path.join("fmodex_wse2.dll").is_file();
    items.push(if has_steam && has_fmod {
        check(
            CheckLevel::Ok,
            "WSE2 依赖：steam_api_wse2.dll / fmodex_wse2.dll 均存在",
        )
    } else {
        let mut missing = Vec::new();
        if !has_steam {
            missing.push("steam_api_wse2.dll");
        }
        if !has_fmod {
            missing.push("fmodex_wse2.dll");
        }
        check(
            CheckLevel::Warn,
            format!("WSE2 依赖：缺少 {}", missing.join(" ")),
        )
    });

    if let Some(m) = module {
        items.push(if m.has_module_ini {
            check(
                CheckLevel::Ok,
                format!("模块：{}（{}）", m.folder, m.resource_text()),
            )
        } else {
            check(
                CheckLevel::Warn,
                format!("模块：{} 下没有 module.ini，可能不是有效模块", m.folder),
            )
        });
        if runtime.is_32_bit() && m.resource_size >= 1200 * 1024 * 1024 {
            items.push(check(
                CheckLevel::Warn,
                format!(
                    "32 位内存风险：该模块 Resource 已达 {}，2GB 地址空间下容易以 0xE0000006 崩溃，建议改用 x64",
                    m.resource_text()
                ),
            ));
        }
        if !m.big_files.is_empty() {
            items.push(check(
                CheckLevel::Warn,
                format!(
                    "可疑资源包（≥512MB，常见的打包错误）：{}",
                    m.big_files.join("，")
                ),
            ));
        }
    }

    let cfg = config::config_path();
    items.push(if cfg.is_file() {
        check(CheckLevel::Ok, format!("WSE2 配置：{}", cfg.display()))
    } else {
        check(
            CheckLevel::Warn,
            "WSE2 配置：未找到 rgl_config.ini（先运行一次游戏会生成）",
        )
    });
    items
}

/// 读取 `rgl_log.txt` 最后 max_lines 行；没有日志时返回旧版同样的话。
pub fn read_log_tail(game_path: &Path, max_lines: usize) -> String {
    let log_path = game_path.join("rgl_log.txt");
    if !log_path.is_file() {
        return "rgl_log.txt 还不存在（还没有运行过游戏）。".to_string();
    }
    match read_to_string_lossy(&log_path) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(max_lines);
            lines[start..].join("\n")
        }
        Err(e) => format!("读取日志失败：{e}"),
    }
}

/// 按已知崩溃特征给出结论（与旧版完全一致的规则）。
pub fn diagnose(game_path: &Path) -> String {
    let tail = read_log_tail(game_path, 400);
    if tail.contains("0xE0000006")
        || tail.contains("Unable to load resource file")
        || tail.contains("out of memory")
    {
        return "【致命】内存耗尽（32 位地址空间打满）\n建议：改用 x64 构建；把纹理质量/阴影贴图降到 2/1024 以下；排查模块 Resource 里的巨型 .brf。".to_string();
    }
    if tail.contains("Unable to find face mesh")
        || tail.contains("Unable to find LOD mesh")
        || tail.contains("male_head_new")
    {
        return "【致命】模块资源缺失（面部/头部网格）\n建议：用 Steam 验证文件完整性或重新解压该模块；WSE2 会把缺失网格直接升级成致命错误。".to_string();
    }
    if tail.contains("dispatchAllCollisionPairs") || tail.contains("btCollisionDispatcher") {
        return "【警告】物理多线程碰撞访问违例（x64 构建已知问题）\n建议：调低尸体/布娃娃上限，减少物理特效。".to_string();
    }
    if tail.contains("ui_module_newer_than_application") || tail.contains("Invalid operation code")
    {
        return "【警告】模块与 WSE2 版本不匹配\n建议：升级 WSE2 或换用与本体版本匹配的模块。"
            .to_string();
    }
    "未命中已知崩溃特征。可以把 Logs 目录下的 rgl_log_*_crash.txt 反馈给项目 issue。".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_match_wse2_quirk() {
        assert_eq!(
            build_arguments("Native", WarbandRuntime::X64, true, ""),
            "--no-intro --module Native"
        );
        assert_eq!(
            build_arguments("Some Mod", WarbandRuntime::X64, false, ""),
            "--module Some Mod"
        );
        assert_eq!(
            build_arguments("Native", WarbandRuntime::Dedicated, true, "-x"),
            "--config-path server_config.ini -r Native.txt -x --module Native"
        );
    }

    #[test]
    fn vdf_paths() {
        let text = r#"
            "libraryfolders"
            {
                "0" { "path" "C:\\Program Files (x86)\\Steam" }
                "1" { "path" "D:\\SteamLibrary" }
            }
        "#;
        let got = parse_library_folders_vdf(text);
        assert!(got.contains(&"D:\\SteamLibrary".to_string()));
    }

    #[test]
    fn comments_and_ini() {
        assert_eq!(strip_inline_comment("Calradia # name"), "Calradia");
        assert_eq!(strip_inline_comment("foo#bar"), "foo#bar");
        let mut m = ModuleInfo::default();
        apply_module_ini_text(
            "module_name = Calradia # comment\ncompatible_mb = 1.153\n",
            &mut m,
        );
        assert_eq!(m.internal_name, "Calradia");
        assert_eq!(m.compatible, "1.153");
    }

    #[test]
    fn diagnose_patterns() {
        let dir = std::env::temp_dir().join(format!("pclw-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("rgl_log.txt"), "... 0xE0000006 ...").unwrap();
        assert!(diagnose(&dir).contains("内存耗尽"));
        let _ = fs::remove_dir_all(&dir);
    }
}
