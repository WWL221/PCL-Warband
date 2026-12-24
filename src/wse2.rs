//! 内置 WSE2 运行时：从内嵌 zip 载荷或本地 zip 安装运行库到游戏目录。
//!
//! 在旧版 `ModWarbandRuntime.vb` 的 6 个核心文件之上，补充实际启动 WSE2 所需的
//! Lua / VC / FMOD / Steam 运行库、FXAA 着色器、`steam_appid.txt` 和
//! `CommonRes\core_physics_materials.brf`（共 15 项），否则 GDI 干净的游戏目录
//! 会在启动时依次报 `lua5164.dll` 缺失和 `Failed to load core resource
//! core_physics_materials`。
//!
//! - 载荷 `assets/wse2-payload.zip` 编译期内嵌（WSE2 1.1.4.8 运行库）；
//! - 只安装白名单里的文件，zip 里的其它文件（PDB、SDK、示例脚本等）一律忽略；
//! - 按文件名匹配，因此用户 zip 里文件放在子目录也能装；
//! - 目标已存在时先备份为 `<文件名>.bak_pwl_<yyyyMMdd_HHmmss>` 再覆盖。
//!
//! 安全说明：本模块从不按 zip 条目自带的路径落盘，只按白名单里的固定相对路径写到
//! `game_path` 下，因此不存在 zip-slip 路径穿越。

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use zip::ZipArchive;

/// 内置载荷及 WSE2 安装所需的文件，前 6 项为旧版核心文件，其余为实际启动必需的运行库。
pub const WSE2_FILES: [&str; 15] = [
    "mb_warband_wse2.exe",
    "mb_warband_wse2_x64.exe",
    "mb_warband_wse2_dedicated.exe",
    "mb_warband_wse2_dedicated_x64.exe",
    "steam_api_wse2.dll",
    "fmodex_wse2.dll",
    "lua51.dll",
    "lua5164.dll",
    "msvcr120.dll",
    "fmodex64.dll",
    "steam_api64.dll",
    "Fxaa3_11.h",
    "postFX_WSE2.fx",
    "steam_appid.txt",
    "CommonRes\\core_physics_materials.brf",
];

/// 编译期内嵌的 WSE2 载荷（zip，文件按相对路径位于根）。
static PAYLOAD: &[u8] = include_bytes!("../assets/wse2-payload.zip");

/// 启动器里是否带了 WSE2 载荷。
pub fn has_bundled_wse2() -> bool {
    !PAYLOAD.is_empty()
}

/// 返回游戏目录里缺失的 WSE2 文件（空列表 = 已齐全；空目录或不存在也返回空列表，与旧版一致）。
pub fn wse2_missing(game_path: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    if game_path.as_os_str().is_empty() || !game_path.is_dir() {
        return missing;
    }
    for name in WSE2_FILES {
        if !game_path.join(name).is_file() {
            missing.push(name.to_string());
        }
    }
    missing
}

/// WSE2 状态文案（与旧版 `WarbandWse2StatusText` 一致）。
pub fn wse2_status_text(game_path: &Path) -> String {
    if game_path.as_os_str().is_empty() || !game_path.is_dir() {
        return "未设置游戏目录".to_string();
    }
    let missing = wse2_missing(game_path);
    if missing.is_empty() {
        return format!("WSE2 已就绪（{} 个文件齐全）", WSE2_FILES.len());
    }
    format!("缺少 {} 个文件：{}", missing.len(), missing.join("、"))
}

/// 把内置载荷安装到游戏目录；返回给人看的中文报告。
pub fn install_bundled_wse2(game_path: &Path) -> String {
    if game_path.as_os_str().is_empty() || !game_path.is_dir() {
        return "游戏目录不存在。".to_string();
    }
    if !has_bundled_wse2() {
        return "这个启动器包里没有内置 WSE2，请用「从本地 zip 安装…」。".to_string();
    }
    install_wse2_from_bytes(PAYLOAD, game_path)
}

/// 从本地 zip 安装/覆盖 WSE2。
pub fn install_wse2_from_zip(zip_path: &Path, game_path: &Path) -> String {
    if zip_path.as_os_str().is_empty() || !zip_path.is_file() {
        return "找不到 zip 文件。".to_string();
    }
    if game_path.as_os_str().is_empty() || !game_path.is_dir() {
        return "游戏目录不存在。".to_string();
    }
    let payload = match fs::read(zip_path) {
        Ok(data) => data,
        Err(e) => return format!("安装失败：{e}"),
    };
    install_wse2_from_bytes(&payload, game_path)
}

/// 从内存中的 zip 字节安装 WSE2（便于测试，也供内置载荷与本地 zip 复用）。
pub fn install_wse2_from_bytes(payload: &[u8], game_path: &Path) -> String {
    if game_path.as_os_str().is_empty() || !game_path.is_dir() {
        return "游戏目录不存在。".to_string();
    }
    let mut archive = match ZipArchive::new(Cursor::new(payload)) {
        Ok(archive) => archive,
        Err(e) => return format!("安装失败：{e}"),
    };

    // 先把清单里所有文件的内容全部读进内存（同名条目以先出现的为准），
    // 避免压缩包损坏时把游戏目录写到一半。
    let mut contents: Vec<Option<Vec<u8>>> = vec![None; WSE2_FILES.len()];
    for index in 0..archive.len() {
        let mut entry = match archive.by_index(index) {
            Ok(entry) => entry,
            Err(e) => return format!("安装失败：{e}"),
        };
        if !entry.is_file() {
            continue;
        }
        let Some(slot) = expected_file_slot(entry.name_raw()) else {
            continue;
        };
        if contents[slot].is_some() {
            continue;
        }
        let mut data = Vec::new();
        if let Err(e) = entry.read_to_end(&mut data) {
            return format!("安装失败：{e}");
        }
        contents[slot] = Some(data);
    }

    let stamp = crate::util::now_stamp();
    let mut installed: Vec<&'static str> = Vec::new();
    let mut backed_up: Vec<&'static str> = Vec::new();

    for (slot, name) in WSE2_FILES.iter().enumerate() {
        let Some(data) = contents[slot].as_deref() else {
            continue;
        };
        let target = game_path.join(name);
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                if let Err(e) = fs::create_dir_all(parent) {
                    return format!("安装失败：创建目录 {} 失败：{e}", parent.display());
                }
            }
        }
        if target.is_file() {
            let mut backup_os = target.as_os_str().to_os_string();
            backup_os.push(format!(".bak_pwl_{stamp}"));
            let backup = PathBuf::from(backup_os);
            if let Err(e) = fs::copy(&target, &backup) {
                return format!("安装失败：备份 {name} 失败：{e}");
            }
            backed_up.push(name);
        }
        if let Err(e) = fs::write(&target, data) {
            return format!("安装失败：写入 {name} 失败：{e}");
        }
        installed.push(name);
    }

    let missing = wse2_missing(game_path);
    let mut report = String::new();
    report.push_str(&format!(
        "已安装 {} 个 WSE2 文件到：{}\n",
        installed.len(),
        game_path.display()
    ));
    if !backed_up.is_empty() {
        report.push_str(&format!(
            "原有文件已备份（{stamp}）：{}\n",
            backed_up.join("、")
        ));
    }
    let missing_text = if missing.is_empty() {
        "无".to_string()
    } else {
        missing.join("、")
    };
    report.push_str(&format!("仍然缺：{missing_text}\n"));
    report
}

/// 按条目完整路径（`/` 或 `\` 分隔）的最后一段匹配白名单文件名，返回在 [`WSE2_FILES`] 中的下标。
fn expected_file_slot(raw_name: &[u8]) -> Option<usize> {
    let base = raw_name
        .rsplit(|b| *b == b'/' || *b == b'\\')
        .next()
        .unwrap_or(raw_name);
    if base.is_empty() {
        return None;
    }
    WSE2_FILES.iter().position(|name| {
        let name_base = name
            .rsplit(|c| c == '/' || c == '\\')
            .next()
            .unwrap_or(*name);
        name_base.as_bytes().eq_ignore_ascii_case(base)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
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
                "pcl-warband-wse2-test-{tag}-{}-{nanos}-{n}",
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

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip").into_inner()
    }

    #[test]
    fn files_constant_extends_old_six_with_runtime_dependencies() {
        assert_eq!(
            WSE2_FILES[..6],
            [
                "mb_warband_wse2.exe",
                "mb_warband_wse2_x64.exe",
                "mb_warband_wse2_dedicated.exe",
                "mb_warband_wse2_dedicated_x64.exe",
                "steam_api_wse2.dll",
                "fmodex_wse2.dll",
            ]
        );
        for extra in [
            "lua51.dll",
            "lua5164.dll",
            "msvcr120.dll",
            "fmodex64.dll",
            "steam_api64.dll",
            "Fxaa3_11.h",
            "postFX_WSE2.fx",
            "steam_appid.txt",
            "CommonRes\\core_physics_materials.brf",
        ] {
            assert!(WSE2_FILES.contains(&extra), "missing {extra}");
        }
        assert_eq!(WSE2_FILES.len(), 15);
        assert!(has_bundled_wse2());
    }

    #[test]
    fn missing_and_status_when_unset_or_absent() {
        let root = TempDir::new("absent");
        let not_there = root.path().join("no-such-game-dir");
        let empty = Path::new("");

        assert!(wse2_missing(empty).is_empty());
        assert!(wse2_missing(&not_there).is_empty());
        assert_eq!(wse2_status_text(empty), "未设置游戏目录");
        assert_eq!(wse2_status_text(&not_there), "未设置游戏目录");
        assert_eq!(install_bundled_wse2(empty), "游戏目录不存在。");
        assert_eq!(install_bundled_wse2(&not_there), "游戏目录不存在。");
        assert_eq!(
            install_wse2_from_bytes(PAYLOAD, &not_there),
            "游戏目录不存在。"
        );
    }

    #[test]
    fn reports_partial_missing_files() {
        let game = TempDir::new("partial");
        fs::write(game.path().join("mb_warband_wse2.exe"), b"MZ").unwrap();
        let missing = wse2_missing(game.path());
        assert_eq!(missing.len(), WSE2_FILES.len() - 1);
        assert_eq!(
            missing,
            WSE2_FILES[1..]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );
        let status = wse2_status_text(game.path());
        assert_eq!(
            status,
            format!(
                "缺少 {} 个文件：{}",
                WSE2_FILES.len() - 1,
                WSE2_FILES[1..].join("、")
            )
        );
    }

    #[test]
    fn install_payload_installs_all_runtime_files() {
        let game = TempDir::new("payload");
        let report = install_wse2_from_bytes(PAYLOAD, game.path());
        assert!(
            report.contains(&format!(
                "已安装 {} 个 WSE2 文件到：{}",
                WSE2_FILES.len(),
                game.path().display()
            )),
            "{report}"
        );
        assert!(report.contains("仍然缺：无"), "{report}");
        assert!(!report.contains("原有文件已备份"), "{report}");
        assert_eq!(report.lines().count(), 2);

        assert!(wse2_missing(game.path()).is_empty());
        assert_eq!(
            wse2_status_text(game.path()),
            format!("WSE2 已就绪（{} 个文件齐全）", WSE2_FILES.len())
        );
        for name in WSE2_FILES {
            let path = game.path().join(name);
            assert!(path.is_file(), "missing {name}");
            let bytes = fs::read(&path).unwrap();
            assert!(!bytes.is_empty(), "{name} is empty");
            if name.ends_with(".exe") || name.ends_with(".dll") {
                assert!(bytes.len() > 100_000, "{name} too small: {}", bytes.len());
                assert_eq!(&bytes[..2], b"MZ", "{name} should be a PE file");
            }
        }
        assert_eq!(
            fs::read_to_string(game.path().join("steam_appid.txt")).unwrap(),
            "48700"
        );
        assert!(
            game.path()
                .join("CommonRes")
                .join("core_physics_materials.brf")
                .is_file()
        );
    }

    #[test]
    fn install_backs_up_existing_files() {
        let game = TempDir::new("backup");
        let existing = game.path().join("mb_warband_wse2.exe");
        fs::write(&existing, b"old-exe").unwrap();

        let report = install_bundled_wse2(game.path());
        assert!(
            report.contains(&format!("已安装 {} 个 WSE2 文件到：", WSE2_FILES.len())),
            "{report}"
        );
        assert!(report.contains("原有文件已备份（"), "{report}");
        assert!(report.contains("mb_warband_wse2.exe"), "{report}");
        assert!(report.contains("仍然缺：无"), "{report}");
        assert_eq!(report.lines().count(), 3);

        let backups: Vec<PathBuf> = fs::read_dir(game.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with("mb_warband_wse2.exe.bak_pwl_")
                })
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), b"old-exe");
        let stamp = backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .rsplit(".bak_pwl_")
            .next()
            .unwrap()
            .to_string();
        assert_eq!(stamp.len(), 15, "stamp should be yyyyMMdd_HHmmss: {stamp}");

        let installed = fs::read(&existing).unwrap();
        assert_ne!(installed, b"old-exe");
        assert_eq!(&installed[..2], b"MZ");
        assert!(wse2_missing(game.path()).is_empty());
    }

    #[test]
    fn install_from_zip_file_and_error_messages() {
        let root = TempDir::new("fromzip");
        let zip_bytes = build_zip(&[
            ("WSE2/mb_warband_wse2.exe", b"MZ-short-version"),
            ("WSE2/steam_api_wse2.dll", b"MZ-steam"),
            ("nested/CommonRes/core_physics_materials.brf", b"brf-v1"),
        ]);
        let zip_path = root.path().join("custom.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let missing_zip = root.path().join("not-there.zip");
        let game = root.path().join("game");
        fs::create_dir_all(&game).unwrap();
        assert_eq!(
            install_wse2_from_zip(&missing_zip, &game),
            "找不到 zip 文件。"
        );
        assert_eq!(
            install_wse2_from_zip(&zip_path, &root.path().join("no-game")),
            "游戏目录不存在。"
        );

        let report = install_wse2_from_zip(&zip_path, &game);
        assert!(report.contains("已安装 3 个 WSE2 文件到："), "{report}");
        assert!(
            report.contains("仍然缺：mb_warband_wse2_x64.exe、"),
            "{report}"
        );
        assert_eq!(
            fs::read(game.join("mb_warband_wse2.exe")).unwrap(),
            b"MZ-short-version"
        );
        assert_eq!(
            fs::read(game.join("steam_api_wse2.dll")).unwrap(),
            b"MZ-steam"
        );
        assert_eq!(
            fs::read(game.join("CommonRes").join("core_physics_materials.brf")).unwrap(),
            b"brf-v1"
        );
        assert!(
            !game.join("WSE2").exists(),
            "user zip path must not be created"
        );
        assert!(
            !game.join("nested").exists(),
            "user zip path must not be created"
        );
        assert_eq!(wse2_missing(&game).len(), WSE2_FILES.len() - 3);
        assert!(
            wse2_status_text(&game).starts_with(&format!("缺少 {} 个文件：", WSE2_FILES.len() - 3))
        );
    }

    #[test]
    fn install_from_bytes_matches_by_file_name_and_blocks_zip_slip() {
        let root = TempDir::new("slip");
        let game = root.path().join("game");
        fs::create_dir_all(&game).unwrap();
        let zip_bytes = build_zip(&[
            ("nested/dir/mb_warband_wse2.exe", b"MZ-nested"),
            ("fmodex_wse2.dll", b"MZ-root-fmod"),
            ("../escape_pcl_test.txt", b"should not be written"),
            ("readme.txt", b"unexpected file"),
            ("sub/notes/readme.txt", b"unexpected nested file"),
        ]);

        let report = install_wse2_from_bytes(&zip_bytes, &game);
        assert!(report.contains("已安装 2 个 WSE2 文件到："), "{report}");
        assert!(report.contains("仍然缺："), "{report}");
        assert_eq!(
            fs::read(game.join("mb_warband_wse2.exe")).unwrap(),
            b"MZ-nested"
        );
        assert_eq!(
            fs::read(game.join("fmodex_wse2.dll")).unwrap(),
            b"MZ-root-fmod"
        );

        let names: Vec<String> = fs::read_dir(&game)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "unexpected files written: {names:?}");
        assert!(!game.join("readme.txt").exists());
        assert!(!game.join("nested").exists());
        assert!(!game.join("sub").exists());
        assert!(!root.path().join("escape_pcl_test.txt").exists());
    }

    #[test]
    fn install_from_bytes_is_case_insensitive_and_ignores_duplicates() {
        let game = TempDir::new("case");
        let zip_bytes = build_zip(&[
            ("MB_WARBAND_WSE2.EXE", b"MZ-upper"),
            ("other/mb_warband_wse2.exe", b"MZ-later-duplicate"),
            ("dir/mb_warband_wse2_dedicated.exe/", b""),
        ]);
        let report = install_wse2_from_bytes(&zip_bytes, game.path());
        assert!(report.contains("已安装 1 个 WSE2 文件到："), "{report}");
        assert_eq!(
            fs::read(game.path().join("mb_warband_wse2.exe")).unwrap(),
            b"MZ-upper"
        );
        assert!(!game.path().join("mb_warband_wse2_dedicated.exe").exists());
    }

    #[test]
    fn invalid_payload_reports_failure_without_writing() {
        let game = TempDir::new("invalid");
        let report = install_wse2_from_bytes(b"this is not a zip", game.path());
        assert!(report.starts_with("安装失败："), "{report}");
        assert_eq!(fs::read_dir(game.path()).unwrap().count(), 0);
        assert_eq!(
            wse2_status_text(game.path()),
            format!(
                "缺少 {} 个文件：{}",
                WSE2_FILES.len(),
                WSE2_FILES.join("、")
            )
        );
    }
}
