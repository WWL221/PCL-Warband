//! MOD 链接库：`%APPDATA%\PCL Warband\mods.json`（或 `PCL_WARBAND_DATA_DIR` 指定的目录）。
//!
//! 对应旧版 `ModWarband.vb` 的 `WarbandModEntry` / `ModWarbandLibrary`：
//! - 文件存在且能解析出非空列表时直接使用；
//! - 否则用已安装的模块生成条目（`Name` / `Note` / `ChineseSearchUrl`），没有模块时用经典 mod 名单；
//! - 生成结果写回 `mods.json`。字段名保持旧版的 PascalCase，同时兼容 snake_case 输入。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util::{atomic_replace, percent_encode};

/// 骑马与砍杀中文站（bbs.mountblade.com.cn）首页。
pub const CHINESE_SITE: &str = "https://bbs.mountblade.com.cn/";

const BAIDU_SEARCH_PREFIX: &str = "https://www.baidu.com/s?wd=";
const CHINESE_SITE_HOST: &str = "site:bbs.mountblade.com.cn";

/// 没有任何已安装模块时使用的经典 mod 名单（顺序与旧版一致）。
const CLASSIC_MODS: [&str; 8] = [
    "Native",
    "Prophesy of Pendor",
    "In the Name of Jerusalem",
    "The Last Days of the Third Age",
    "Viking Conquest",
    "Napoleonic Wars",
    "Solid and Shade",
    "1257 AD",
];

/// 下载库里的一条 mod 记录。
///
/// 序列化/反序列化使用旧版 `mods.json` 的 PascalCase 字段名
/// （`Name` / `Note` / `ChineseSearchUrl` / `PanUrl` / `PanCode`），
/// 同时用 alias 兼容 snake_case 与 camelCase；缺失字段默认为空字符串。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct ModEntry {
    #[serde(alias = "name")]
    pub name: String,
    #[serde(alias = "note")]
    pub note: String,
    #[serde(alias = "chinese_search_url", alias = "chineseSearchUrl")]
    pub chinese_search_url: String,
    #[serde(alias = "pan_url", alias = "panUrl")]
    pub pan_url: String,
    #[serde(alias = "pan_code", alias = "panCode")]
    pub pan_code: String,
}

/// 链接库文件路径：`<数据目录>/mods.json`。
pub fn library_file() -> PathBuf {
    crate::settings::data_dir().join("mods.json")
}

/// 中文站站内搜索链接（经百度）：`site:bbs.mountblade.com.cn <模块名>`。
pub fn chinese_search_url(name: &str) -> String {
    let query = format!("{CHINESE_SITE_HOST} {name}");
    format!("{BAIDU_SEARCH_PREFIX}{}", percent_encode(&query))
}

/// 用已安装模块生成默认库；一个模块都没有时返回经典 mod 名单（均标注「未安装」）。
pub fn build_default_mod_library(game_path: &Path) -> Vec<ModEntry> {
    let mut entries: Vec<ModEntry> = Vec::new();
    for info in crate::warband::scan_modules(game_path) {
        let note = if info.compatible.is_empty() {
            format!("已安装 · {}", info.resource_text())
        } else {
            format!(
                "已安装 · 兼容 {} · {}",
                info.compatible,
                info.resource_text()
            )
        };
        entries.push(ModEntry {
            name: info.folder.clone(),
            note,
            chinese_search_url: chinese_search_url(&info.folder),
            pan_url: String::new(),
            pan_code: String::new(),
        });
    }

    if entries.is_empty() {
        for mod_name in CLASSIC_MODS {
            entries.push(ModEntry {
                name: mod_name.to_string(),
                note: "未安装".to_string(),
                chinese_search_url: chinese_search_url(mod_name),
                pan_url: String::new(),
                pan_code: String::new(),
            });
        }
    }
    entries
}

/// 读取下载库；文件不存在/为空/解析失败/列表为空时重新生成、保存并返回。
///
/// 读取或保存失败都静默忽略（与旧版一致），保证不会 panic。
pub fn load_mod_library(game_path: &Path) -> Vec<ModEntry> {
    load_mod_library_from(game_path, &library_file())
}

fn load_mod_library_from(game_path: &Path, library_path: &Path) -> Vec<ModEntry> {
    if let Ok(text) = fs::read_to_string(library_path) {
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if !text.trim().is_empty()
            && let Ok(entries) = serde_json::from_str::<Vec<ModEntry>>(text)
            && !entries.is_empty()
        {
            return entries;
        }
    }

    let generated = build_default_mod_library(game_path);
    let _ = save_mod_library_to(library_path, &generated);
    generated
}

/// 保存下载库到 `mods.json`；失败返回错误而不 panic。
pub fn save_mod_library(entries: &[ModEntry]) -> io::Result<()> {
    save_mod_library_to(&library_file(), entries)
}

fn save_mod_library_to(path: &Path, entries: &[ModEntry]) -> io::Result<()> {
    let json = serde_json::to_string_pretty(entries).map_err(io::Error::other)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut temp_os = path.as_os_str().to_os_string();
    temp_os.push(".tmp");
    let temp = PathBuf::from(temp_os);
    fs::write(&temp, json)?;
    atomic_replace(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "pcl-warband-modlib-test-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 临时设置 `PCL_WARBAND_DATA_DIR`，Drop 时恢复原值。
    struct EnvGuard {
        old: Option<OsString>,
    }

    impl EnvGuard {
        fn set(value: &Path) -> Self {
            let old = std::env::var_os(crate::settings::DATA_DIR_ENV);
            // SAFETY: 调用方持有 DATA_DIR_TEST_LOCK，测试期间不会有别的测试线程读写该变量。
            unsafe { std::env::set_var(crate::settings::DATA_DIR_ENV, value) };
            Self { old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: 同 EnvGuard::set，仍在锁的保护范围内。
            unsafe {
                match &self.old {
                    Some(value) => std::env::set_var(crate::settings::DATA_DIR_ENV, value),
                    None => std::env::remove_var(crate::settings::DATA_DIR_ENV),
                }
            }
        }
    }

    fn entry(name: &str, note: &str, url: &str) -> ModEntry {
        ModEntry {
            name: name.to_string(),
            note: note.to_string(),
            chinese_search_url: url.to_string(),
            pan_url: String::new(),
            pan_code: String::new(),
        }
    }

    #[test]
    fn chinese_search_url_matches_old_format() {
        assert_eq!(CHINESE_SITE, "https://bbs.mountblade.com.cn/");
        assert_eq!(
            chinese_search_url("Native"),
            "https://www.baidu.com/s?wd=site%3Abbs.mountblade.com.cn%20Native"
        );
        assert_eq!(
            chinese_search_url("Prophesy of Pendor"),
            "https://www.baidu.com/s?wd=site%3Abbs.mountblade.com.cn%20Prophesy%20of%20Pendor"
        );
        // 中文按 UTF-8 字节百分号编码；空格编码为 %20 而不是 +。
        assert_eq!(
            chinese_search_url("战团"),
            "https://www.baidu.com/s?wd=site%3Abbs.mountblade.com.cn%20%E6%88%98%E5%9B%A2"
        );
        assert!(!chinese_search_url("a b").contains('+'));
        assert_eq!(
            chinese_search_url(""),
            "https://www.baidu.com/s?wd=site%3Abbs.mountblade.com.cn%20"
        );
    }

    #[test]
    fn default_library_without_modules_uses_classics() {
        let root = TempDir::new("classics");
        let no_game = root.path().join("no-such-game");
        let entries = build_default_mod_library(&no_game);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Native",
                "Prophesy of Pendor",
                "In the Name of Jerusalem",
                "The Last Days of the Third Age",
                "Viking Conquest",
                "Napoleonic Wars",
                "Solid and Shade",
                "1257 AD",
            ]
        );
        for entry in &entries {
            assert_eq!(entry.note, "未安装");
            assert_eq!(entry.chinese_search_url, chinese_search_url(&entry.name));
            assert!(
                entry
                    .chinese_search_url
                    .starts_with("https://www.baidu.com/s?wd=site%3Abbs.mountblade.com.cn%20")
            );
            assert!(entry.pan_url.is_empty());
            assert!(entry.pan_code.is_empty());
        }
        // 空路径与不存在的路径行为一致。
        assert_eq!(build_default_mod_library(Path::new("")), entries);
    }

    #[test]
    fn default_library_uses_installed_modules() {
        let root = TempDir::new("modules");
        let game = root.path().join("game");
        let modules = game.join("Modules");
        let calradia = modules.join("Calradia");
        fs::create_dir_all(calradia.join("Resource")).unwrap();
        fs::write(
            calradia.join("module.ini"),
            "module_name = Calradia\r\ncompatible_with_warband = 1.171\r\n",
        )
        .unwrap();
        fs::write(calradia.join("Resource").join("data.bin"), vec![0u8; 1024]).unwrap();

        // 没有 module.ini 也没有 Resource 的模块：0 B、不标兼容版本。
        let alpha = modules.join("AlphaMod");
        fs::create_dir_all(&alpha).unwrap();
        // Modules 下的普通文件不算模块。
        fs::write(modules.join("readme.txt"), b"not a module").unwrap();

        let entries = build_default_mod_library(&game);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["AlphaMod", "Calradia"]);

        assert_eq!(entries[0].note, "已安装 · 0 B");
        assert_eq!(
            entries[0].chinese_search_url,
            chinese_search_url("AlphaMod")
        );
        assert!(entries[0].pan_url.is_empty());
        assert!(entries[0].pan_code.is_empty());

        assert_eq!(entries[1].note, "已安装 · 兼容 1.171 · 1 KB");
        assert_eq!(
            entries[1].chinese_search_url,
            chinese_search_url("Calradia")
        );
        assert!(entries[1].pan_url.is_empty());
        assert!(entries[1].pan_code.is_empty());
    }

    #[test]
    fn json_uses_pascal_case_and_accepts_aliases() {
        let full = ModEntry {
            name: "Native".into(),
            note: "未安装".into(),
            chinese_search_url: "https://example.test/search".into(),
            pan_url: "https://pan.example.test/s/abc".into(),
            pan_code: "abcd".into(),
        };
        let json = serde_json::to_string(&vec![full.clone()]).unwrap();
        assert!(json.contains("\"Name\":\"Native\""), "{json}");
        assert!(json.contains("\"Note\":\"未安装\""), "{json}");
        assert!(
            json.contains("\"ChineseSearchUrl\":\"https://example.test/search\""),
            "{json}"
        );
        assert!(
            json.contains("\"PanUrl\":\"https://pan.example.test/s/abc\""),
            "{json}"
        );
        assert!(json.contains("\"PanCode\":\"abcd\""), "{json}");
        assert!(!json.contains("chinese_search_url"));
        let round_trip: Vec<ModEntry> = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip, vec![full.clone()]);

        // 旧版 PascalCase（带缩进/换行）。
        let old_json = r#"[
            {
                "Name": "Old Mod",
                "Note": "旧版备注",
                "ChineseSearchUrl": "https://old/search",
                "PanUrl": "https://old/pan",
                "PanCode": "9876"
            }
        ]"#;
        let old_entries: Vec<ModEntry> = serde_json::from_str(old_json).unwrap();
        assert_eq!(
            old_entries,
            vec![ModEntry {
                name: "Old Mod".into(),
                note: "旧版备注".into(),
                chinese_search_url: "https://old/search".into(),
                pan_url: "https://old/pan".into(),
                pan_code: "9876".into(),
            }]
        );

        // snake_case 输入。
        let snake_json = r#"[{"name":"Snake","note":"n","chinese_search_url":"u","pan_url":"p","pan_code":"c"}]"#;
        let snake: Vec<ModEntry> = serde_json::from_str(snake_json).unwrap();
        assert_eq!(
            snake,
            vec![ModEntry {
                name: "Snake".into(),
                note: "n".into(),
                chinese_search_url: "u".into(),
                pan_url: "p".into(),
                pan_code: "c".into(),
            }]
        );

        // camelCase 输入（JSON.NET 旧行为兼容）。
        let camel_json = r#"[{"name":"Camel","chineseSearchUrl":"u","panUrl":"p","panCode":"c"}]"#;
        assert_eq!(
            serde_json::from_str::<Vec<ModEntry>>(camel_json).unwrap(),
            vec![ModEntry {
                name: "Camel".into(),
                note: String::new(),
                chinese_search_url: "u".into(),
                pan_url: "p".into(),
                pan_code: "c".into(),
            }]
        );

        // 缺失字段与未知字段：缺失补空串，未知忽略。
        let partial: Vec<ModEntry> =
            serde_json::from_str(r#"[{"Name":"Only","Extra":123}, {}]"#).unwrap();
        assert_eq!(partial, vec![entry("Only", "", ""), ModEntry::default()]);
        assert_eq!(ModEntry::default(), entry("", "", ""));
    }

    #[test]
    fn save_and_load_internal_helpers_round_trip() {
        let root = TempDir::new("roundtrip");
        let lib_path = root.path().join("data").join("mods.json");
        let no_game = root.path().join("no-game");

        let entries = vec![
            ModEntry {
                name: "My Mod".into(),
                note: "已安装 · 兼容 1.171 · 2 KB".into(),
                chinese_search_url: chinese_search_url("My Mod"),
                pan_url: "https://pan.example.test/s/xyz".into(),
                pan_code: "xyz1".into(),
            },
            entry("Another", "未安装", &chinese_search_url("Another")),
        ];
        save_mod_library_to(&lib_path, &entries).unwrap();
        assert!(lib_path.is_file());
        let raw = fs::read_to_string(&lib_path).unwrap();
        assert!(raw.contains("\"ChineseSearchUrl\""));
        assert!(raw.contains("\"PanCode\": \"xyz1\""), "{raw}");
        assert!(!raw.starts_with('\u{feff}'), "no BOM");
        assert!(!lib_path.with_extension("json.tmp").exists());

        // 已有合法库文件时优先读取文件，不重新生成。
        assert_eq!(load_mod_library_from(&no_game, &lib_path), entries);

        // 覆盖写：旧内容更长时也不能残留。
        let smaller = vec![entry("Only", "未安装", "https://x")];
        save_mod_library_to(&lib_path, &smaller).unwrap();
        let raw = fs::read_to_string(&lib_path).unwrap();
        assert!(!raw.contains("Another"));
        assert_eq!(load_mod_library_from(&no_game, &lib_path), smaller);
        // 再次保存后仍能解析。
        save_mod_library_to(&lib_path, &entries).unwrap();
        assert_eq!(load_mod_library_from(&no_game, &lib_path), entries);
    }

    #[test]
    fn load_accepts_existing_snake_case_file_untouched() {
        let root = TempDir::new("existing");
        let lib_path = root.path().join("mods.json");
        let game = root.path().join("game");
        fs::create_dir_all(game.join("Modules").join("Installed")).unwrap();
        let snake = r#"[{"name":"手写条目","note":"备注","chinese_search_url":"https://u","pan_url":"https://p","pan_code":"c"}]"#;
        fs::write(&lib_path, snake).unwrap();
        let loaded = load_mod_library_from(&game, &lib_path);
        assert_eq!(
            loaded,
            vec![ModEntry {
                name: "手写条目".into(),
                note: "备注".into(),
                chinese_search_url: "https://u".into(),
                pan_url: "https://p".into(),
                pan_code: "c".into(),
            }]
        );
        // 命中已有文件时不回写、不改变用户手写内容。
        assert_eq!(fs::read_to_string(&lib_path).unwrap(), snake);
    }

    #[test]
    fn load_generates_and_saves_when_missing_then_reuses_file() {
        let root = TempDir::new("generate");
        let lib_path = root.path().join("nested").join("data").join("mods.json");
        let no_game = root.path().join("no-game");
        assert!(!lib_path.exists());

        let generated = load_mod_library_from(&no_game, &lib_path);
        assert_eq!(generated.len(), 8);
        assert_eq!(generated[0].name, "Native");
        assert!(lib_path.is_file(), "defaults must be saved");
        let raw = fs::read_to_string(&lib_path).unwrap();
        assert!(raw.contains("\"Name\": \"Native\""), "{raw}");
        assert!(raw.contains("\"ChineseSearchUrl\""));
        let saved: Vec<ModEntry> = serde_json::from_str(&raw).unwrap();
        assert_eq!(saved, generated);

        // 再次加载：文件已存在且合法，即使游戏目录有模块也不重新生成。
        let game = root.path().join("game");
        fs::create_dir_all(game.join("Modules").join("NewMod")).unwrap();
        let again = load_mod_library_from(&game, &lib_path);
        assert_eq!(again, generated);

        // 即使文件里是空数组，也按旧版重新生成。
        fs::write(&lib_path, "[]").unwrap();
        let regenerated = load_mod_library_from(&game, &lib_path);
        let names: Vec<&str> = regenerated.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["NewMod"]);
        assert_eq!(regenerated[0].note, "已安装 · 0 B");
        assert_eq!(
            serde_json::from_str::<Vec<ModEntry>>(&fs::read_to_string(&lib_path).unwrap()).unwrap(),
            regenerated
        );
    }

    #[test]
    fn load_regenerates_on_empty_or_invalid_files() {
        let root = TempDir::new("invalid");
        let lib_path = root.path().join("mods.json");
        let no_game = root.path().join("no-game");
        for bad in [
            "",
            "   \r\n",
            "not json at all",
            "{}",
            "[\"Native\"]",
            "[{\"Name\": 123}]",
            "[]",
            "null",
        ] {
            fs::write(&lib_path, bad).unwrap();
            let loaded = load_mod_library_from(&no_game, &lib_path);
            assert_eq!(loaded.len(), 8, "bad content should regenerate: {bad:?}");
            assert_eq!(loaded[0].name, "Native");
            let raw = fs::read_to_string(&lib_path).unwrap();
            let reparsed: Vec<ModEntry> = serde_json::from_str(&raw).unwrap();
            assert_eq!(reparsed, loaded, "file should be rewritten for: {bad:?}");
        }

        // 旧版只要求「解析出的列表非空」：`[{}]` 算一条空记录，不重新生成。
        fs::write(&lib_path, "[{}]").unwrap();
        assert_eq!(
            load_mod_library_from(&no_game, &lib_path),
            vec![ModEntry::default()]
        );
        assert_eq!(fs::read_to_string(&lib_path).unwrap(), "[{}]");
    }

    #[test]
    fn load_handles_utf8_bom() {
        let root = TempDir::new("bom");
        let lib_path = root.path().join("mods.json");
        let no_game = root.path().join("no-game");
        let text = "\u{feff}[{\"Name\":\"BomMod\",\"Note\":\"n\"}]";
        fs::write(&lib_path, text).unwrap();
        let loaded = load_mod_library_from(&no_game, &lib_path);
        assert_eq!(loaded, vec![entry("BomMod", "n", "")]);
    }

    #[test]
    fn save_and_load_failures_do_not_panic() {
        let root = TempDir::new("errors");
        let blocker = root.path().join("blocker");
        fs::write(&blocker, b"i am a file").unwrap();
        let bad_lib = blocker.join("mods.json");
        let no_game = root.path().join("no-game");

        let err = save_mod_library_to(&bad_lib, &[entry("X", "", "")]);
        assert!(err.is_err(), "saving under a file path must fail");

        // 保存失败时仍返回生成的默认库，不 panic。
        let loaded = load_mod_library_from(&no_game, &bad_lib);
        assert_eq!(loaded.len(), 8);
        assert_eq!(loaded[0].name, "Native");
    }

    #[test]
    fn public_api_respects_data_dir_override() {
        let _lock = crate::art::DATA_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let root = TempDir::new("env");
        let data = root.path().join("data");
        let game = root.path().join("no-game");
        let guard = EnvGuard::set(&data);

        assert_eq!(library_file(), data.join("mods.json"));
        let entries = load_mod_library(&game);
        assert_eq!(entries.len(), 8);
        let written = data.join("mods.json");
        assert!(
            written.is_file(),
            "library should be saved under redirected data dir"
        );
        let raw = fs::read_to_string(&written).unwrap();
        assert!(raw.contains("\"Name\": \"Native\""));
        assert!(raw.contains("\"ChineseSearchUrl\""));
        assert!(!raw.contains("chinese_search_url"));

        let custom = vec![ModEntry {
            name: "My Custom".into(),
            note: "自定义".into(),
            chinese_search_url: "https://example.test/q".into(),
            pan_url: "https://pan.example.test/s/1".into(),
            pan_code: "4char".into(),
        }];
        assert!(save_mod_library(&custom).is_ok());
        assert_eq!(load_mod_library(&game), custom);

        drop(guard);
    }
}
