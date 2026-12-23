//! 模块预览图：用户自定义图（`%APPDATA%\PCL Warband\previews`）优先，其次模块自带图。
//!
//! 对应旧版 `ModWarbandArt.vb`：
//! - 用户自定义：`previews/<模块文件夹名>.<png|jpg|jpeg|webp|bmp>`；
//! - 模块自带：`<游戏目录>/Modules/<模块>/{preview,module_preview,ModulePreview,art,logo,main}.<扩展名>`；
//! - 都没有时返回 `None`（界面显示占位卡片）。

use std::fs;
use std::path::{Path, PathBuf};

/// 支持的图片扩展名（顺序即查找优先级，与旧版一致）。
const IMAGE_EXTENSIONS: [&str; 5] = [".png", ".jpg", ".jpeg", ".webp", ".bmp"];

/// 模块自带预览图的文件名（不带扩展名；外层循环，顺序与旧版一致）。
const MODULE_IMAGE_NAMES: [&str; 6] = [
    "preview",
    "module_preview",
    "ModulePreview",
    "art",
    "logo",
    "main",
];

/// 用户自定义预览图目录。
pub fn preview_dir() -> PathBuf {
    crate::settings::data_dir().join("previews")
}

/// 找当前模块该显示哪张图；找不到返回 `None`。
///
/// 先找 `previews/<模块>.<扩展名>`，再找模块目录里自带的预览图。
pub fn find_module_art(mod_folder: &str, game_path: &Path) -> Option<PathBuf> {
    find_module_art_in(&preview_dir(), mod_folder, game_path)
}

fn find_module_art_in(previews: &Path, mod_folder: &str, game_path: &Path) -> Option<PathBuf> {
    if mod_folder.trim().is_empty() {
        return None;
    }

    // 1. 用户自定义（扩展名优先级固定）。
    for ext in IMAGE_EXTENSIONS {
        let custom = previews.join(format!("{mod_folder}{ext}"));
        if custom.is_file() {
            return Some(custom);
        }
    }

    // 2. 模块自带：先按文件名优先级，再按扩展名优先级。
    if game_path.as_os_str().is_empty() {
        return None;
    }
    let module_dir = game_path.join("Modules").join(mod_folder);
    if !module_dir.is_dir() {
        return None;
    }
    for base in MODULE_IMAGE_NAMES {
        for ext in IMAGE_EXTENSIONS {
            let candidate = module_dir.join(format!("{base}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 把用户选的图片复制进 `previews` 目录，返回提示文字。
pub fn set_module_art(mod_folder: &str, source_image: &Path) -> String {
    set_module_art_in(&preview_dir(), mod_folder, source_image)
}

fn set_module_art_in(previews: &Path, mod_folder: &str, source_image: &Path) -> String {
    if mod_folder.trim().is_empty() {
        return "先选一个模块。".to_string();
    }
    if source_image.as_os_str().is_empty() || !source_image.is_file() {
        return "找不到图片文件。".to_string();
    }

    let ext = match source_image.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!(".{}", ext.to_ascii_lowercase()),
        None => String::new(),
    };
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return "只支持 png / jpg / webp / bmp。".to_string();
    }

    if let Err(e) = fs::create_dir_all(previews) {
        return format!("设置失败：{e}");
    }

    // 源图本身就在预览图目录里时，先读入内存：清旧图会把源文件删掉。
    let source_in_previews = fs::canonicalize(source_image)
        .ok()
        .zip(fs::canonicalize(previews).ok())
        .is_some_and(|(source, dir)| source.parent() == Some(dir.as_path()));
    let saved_bytes = if source_in_previews {
        match fs::read(source_image) {
            Ok(bytes) => Some(bytes),
            Err(e) => return format!("设置失败：{e}"),
        }
    } else {
        None
    };

    // 先清掉旧图，避免多扩展名并存时取到旧图。
    clear_module_art_in(previews, mod_folder);

    let target = previews.join(format!("{mod_folder}{ext}"));
    let copied = match saved_bytes {
        Some(bytes) => fs::write(&target, bytes),
        None => fs::copy(source_image, &target).map(|_| ()),
    };
    if let Err(e) = copied {
        return format!("设置失败：{e}");
    }
    "预览图已更新".to_string()
}

/// 清掉某模块在 `previews` 目录下的五个扩展名自定义图（用于恢复模块自带预览图）。
pub fn clear_module_art(mod_folder: &str) {
    clear_module_art_in(&preview_dir(), mod_folder);
}

fn clear_module_art_in(previews: &Path, mod_folder: &str) {
    if mod_folder.trim().is_empty() || !previews.is_dir() {
        return;
    }
    for ext in IMAGE_EXTENSIONS {
        let target = previews.join(format!("{mod_folder}{ext}"));
        if target.is_file() {
            let _ = fs::remove_file(&target);
        }
    }
}

/// 测试与其它模块测试共用的「改 PCL_WARBAND_DATA_DIR」串行锁。
#[cfg(test)]
pub(crate) static DATA_DIR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
                "pcl-warband-art-test-{tag}-{}-{nanos}-{n}",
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

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn custom_art_beats_module_art_with_fixed_extension_order() {
        let root = TempDir::new("custom-priority");
        let previews = root.path().join("previews");
        let module_dir = root.path().join("game").join("Modules").join("MyMod");
        write_file(&module_dir.join("preview.png"), b"module-preview");
        write_file(&module_dir.join("logo.jpg"), b"module-logo");

        // 只有模块自带图时：找到 preview.png。
        assert_eq!(
            find_module_art_in(&previews, "MyMod", &root.path().join("game")),
            Some(module_dir.join("preview.png"))
        );

        // 自定义图优先于模块自带图——即使自定义的是优先级最低的 .bmp。
        write_file(&previews.join("MyMod.bmp"), b"custom-bmp");
        write_file(&previews.join("MyMod.webp"), b"custom-webp");
        assert_eq!(
            find_module_art_in(&previews, "MyMod", &root.path().join("game")),
            Some(previews.join("MyMod.webp"))
        );
        write_file(&previews.join("MyMod.jpg"), b"custom-jpg");
        assert_eq!(
            find_module_art_in(&previews, "MyMod", &root.path().join("game")),
            Some(previews.join("MyMod.jpg"))
        );
        write_file(&previews.join("MyMod.png"), b"custom-png");
        assert_eq!(
            find_module_art_in(&previews, "MyMod", &root.path().join("game")),
            Some(previews.join("MyMod.png"))
        );

        // 其它模块的预览图不会串台。
        write_file(&previews.join("OtherMod.png"), b"other");
        assert_eq!(
            find_module_art_in(&previews, "MyMod", &root.path().join("game")),
            Some(previews.join("MyMod.png"))
        );
        assert!(find_module_art_in(&previews, "UnknownMod", &root.path().join("game")).is_none());
    }

    #[test]
    fn module_art_search_order_matches_old() {
        let root = TempDir::new("module-order");
        let previews = root.path().join("previews");
        let game = root.path().join("game");
        let module_dir = game.join("Modules").join("OrderMod");

        write_file(&module_dir.join("main.bmp"), b"1");
        write_file(&module_dir.join("logo.jpg"), b"2");
        write_file(&module_dir.join("logo.png"), b"3");
        write_file(&module_dir.join("art.webp"), b"4");
        write_file(&module_dir.join("ModulePreview.jpg"), b"5");
        write_file(&module_dir.join("module_preview.bmp"), b"6");
        write_file(&module_dir.join("preview.jpg"), b"7");
        write_file(&module_dir.join("preview.bmp"), b"8");

        let find = || find_module_art_in(&previews, "OrderMod", &game);
        // 外层按基本名：preview.* 先于 module_preview.*；同组按扩展名：.png > .jpg > ... > .bmp。
        assert_eq!(find(), Some(module_dir.join("preview.jpg")));
        write_file(&module_dir.join("preview.png"), b"9");
        assert_eq!(find(), Some(module_dir.join("preview.png")));
        fs::remove_file(module_dir.join("preview.png")).unwrap();
        assert_eq!(find(), Some(module_dir.join("preview.jpg")));
        fs::remove_file(module_dir.join("preview.jpg")).unwrap();
        assert_eq!(find(), Some(module_dir.join("preview.bmp")));
        fs::remove_file(module_dir.join("preview.bmp")).unwrap();
        assert_eq!(find(), Some(module_dir.join("module_preview.bmp")));
        fs::remove_file(module_dir.join("module_preview.bmp")).unwrap();
        assert_eq!(find(), Some(module_dir.join("ModulePreview.jpg")));
        fs::remove_file(module_dir.join("ModulePreview.jpg")).unwrap();
        assert_eq!(find(), Some(module_dir.join("art.webp")));
        fs::remove_file(module_dir.join("art.webp")).unwrap();
        assert_eq!(find(), Some(module_dir.join("logo.png")));
        fs::remove_file(module_dir.join("logo.png")).unwrap();
        assert_eq!(find(), Some(module_dir.join("logo.jpg")));
        fs::remove_file(module_dir.join("logo.jpg")).unwrap();
        assert_eq!(find(), Some(module_dir.join("main.bmp")));
        fs::remove_file(module_dir.join("main.bmp")).unwrap();
        assert!(find().is_none());
    }

    #[test]
    fn find_returns_none_for_empty_inputs() {
        let root = TempDir::new("none");
        let previews = root.path().join("previews");
        let game = root.path().join("game");
        fs::create_dir_all(game.join("Modules").join("EmptyMod")).unwrap();

        assert!(find_module_art_in(&previews, "EmptyMod", &game).is_none());
        assert!(find_module_art_in(&previews, "MissingMod", &game).is_none());
        assert!(find_module_art_in(&previews, "", &game).is_none());
        assert!(find_module_art_in(&previews, "   ", &game).is_none());
        assert!(find_module_art_in(&previews, "EmptyMod", Path::new("")).is_none());
        // 游戏目录为空时，自定义图仍然能找到。
        write_file(&previews.join("EmptyMod.png"), b"custom");
        assert_eq!(
            find_module_art_in(&previews, "EmptyMod", Path::new("")),
            Some(previews.join("EmptyMod.png"))
        );
    }

    #[test]
    fn set_replaces_old_art_and_clear_removes_all_extensions() {
        let root = TempDir::new("set-clear");
        let previews = root.path().join("previews");
        let sources = root.path().join("sources");
        let png = sources.join("pick.png");
        let jpg = sources.join("pick.JPG");
        let jpeg = sources.join("pick.jpeg");
        let webp = sources.join("pick.webp");
        let bmp = sources.join("pick.bmp");
        let upper_png = sources.join("UPPER.PNG");
        let txt = sources.join("notes.txt");
        for (path, bytes) in [
            (&png, b"png-bytes".as_slice()),
            (&jpg, b"jpg-bytes".as_slice()),
            (&jpeg, b"jpeg-bytes".as_slice()),
            (&webp, b"webp-bytes".as_slice()),
            (&bmp, b"bmp-bytes".as_slice()),
            (&upper_png, b"upper-bytes".as_slice()),
            (&txt, b"text".as_slice()),
        ] {
            write_file(path, bytes);
        }

        // 其它模块的自定义图不应被波及。
        write_file(&previews.join("OtherMod.png"), b"other");

        assert_eq!(set_module_art_in(&previews, "MyMod", &png), "预览图已更新");
        assert_eq!(fs::read(previews.join("MyMod.png")).unwrap(), b"png-bytes");
        assert_eq!(
            find_module_art_in(&previews, "MyMod", Path::new("")),
            Some(previews.join("MyMod.png"))
        );

        assert_eq!(set_module_art_in(&previews, "MyMod", &jpg), "预览图已更新");
        assert!(!previews.join("MyMod.png").exists());
        assert_eq!(fs::read(previews.join("MyMod.jpg")).unwrap(), b"jpg-bytes");

        assert_eq!(set_module_art_in(&previews, "MyMod", &jpeg), "预览图已更新");
        assert!(!previews.join("MyMod.jpg").exists());
        assert_eq!(
            fs::read(previews.join("MyMod.jpeg")).unwrap(),
            b"jpeg-bytes"
        );

        assert_eq!(set_module_art_in(&previews, "MyMod", &webp), "预览图已更新");
        assert!(!previews.join("MyMod.jpeg").exists());
        assert!(previews.join("MyMod.webp").is_file());

        assert_eq!(set_module_art_in(&previews, "MyMod", &bmp), "预览图已更新");
        assert!(!previews.join("MyMod.webp").exists());
        assert!(previews.join("MyMod.bmp").is_file());

        // 大写扩展名会被规范化为小写。
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &upper_png),
            "预览图已更新"
        );
        assert!(!previews.join("MyMod.bmp").exists());
        assert_eq!(
            fs::read(previews.join("MyMod.png")).unwrap(),
            b"upper-bytes"
        );

        // 不支持的扩展名：报错，且不动已有自定义图。
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &txt),
            "只支持 png / jpg / webp / bmp。"
        );
        assert_eq!(
            fs::read(previews.join("MyMod.png")).unwrap(),
            b"upper-bytes"
        );
        assert!(!previews.join("MyMod.txt").exists());

        clear_module_art_in(&previews, "MyMod");
        assert!(!previews.join("MyMod.png").exists());
        assert!(
            previews.join("OtherMod.png").is_file(),
            "other modules untouched"
        );
        // 再次清空不 panic。
        clear_module_art_in(&previews, "MyMod");
        clear_module_art_in(&previews, "");
        clear_module_art_in(&root.path().join("no-such-previews"), "MyMod");
    }

    #[test]
    fn set_validates_inputs_and_supports_missing_previews_dir() {
        let root = TempDir::new("validate");
        let previews = root.path().join("not-yet").join("previews");
        let source = root.path().join("pick.png");
        write_file(&source, b"png");

        assert_eq!(set_module_art_in(&previews, "", &source), "先选一个模块。");
        assert_eq!(
            set_module_art_in(&previews, "  ", &source),
            "先选一个模块。"
        );
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &root.path().join("missing.png")),
            "找不到图片文件。"
        );
        write_file(&root.path().join("noext"), b"x");
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &root.path().join("noext")),
            "只支持 png / jpg / webp / bmp。"
        );
        write_file(&root.path().join("notes.txt"), b"x");
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &root.path().join("notes.txt")),
            "只支持 png / jpg / webp / bmp。"
        );
        assert!(
            !previews.exists(),
            "invalid inputs must not create the previews dir"
        );

        // previews 目录不存在时自动创建。
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &source),
            "预览图已更新"
        );
        assert!(previews.join("MyMod.png").is_file());
    }

    #[test]
    fn set_with_existing_custom_art_as_source_survives_the_clear() {
        let root = TempDir::new("self-source");
        let previews = root.path().join("previews");
        let existing = previews.join("MyMod.png");
        write_file(&existing, b"keep-me");
        assert_eq!(
            set_module_art_in(&previews, "MyMod", &existing),
            "预览图已更新"
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");
    }

    #[test]
    fn public_api_respects_data_dir_override() {
        let _lock = DATA_DIR_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = TempDir::new("env");
        let data = root.path().join("data");
        let game = root.path().join("game");
        fs::create_dir_all(game.join("Modules").join("EnvMod")).unwrap();
        let source = root.path().join("pick.png");
        write_file(&source, b"env-png");
        let guard = EnvGuard::set(&data);

        assert_eq!(preview_dir(), data.join("previews"));
        assert!(find_module_art("EnvMod", &game).is_none());

        assert_eq!(set_module_art("EnvMod", &source), "预览图已更新");
        let custom = data.join("previews").join("EnvMod.png");
        assert!(custom.is_file());
        assert_eq!(fs::read(&custom).unwrap(), b"env-png");
        assert_eq!(find_module_art("EnvMod", &game), Some(custom.clone()));

        clear_module_art("EnvMod");
        assert!(!custom.exists());
        assert!(find_module_art("EnvMod", &game).is_none());

        drop(guard);
    }
}
