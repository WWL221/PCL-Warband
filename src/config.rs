//! WSE2 的 `rgl_config.ini` 读写、备份，以及 16 个可调旋钮与三套预设。

use std::fs;
use std::path::{Path, PathBuf};

use crate::util::{atomic_replace, now_stamp};

pub const MISSING_VALUE: &str = "未设置";

#[derive(Debug, Clone, Copy)]
pub struct KnobDef {
    pub section: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
}

/// 与旧版 `PageWarbandRight.KnobDefs` 相同的 16 项。
pub const KNOB_DEFS: [KnobDef; 16] = [
    KnobDef {
        section: "Graphics",
        key: "bOnDemandTextures",
        label: "按需加载纹理",
        hint: "true / false，省显存",
    },
    KnobDef {
        section: "Graphics",
        key: "iTextureQuality",
        label: "纹理质量",
        hint: "0–3",
    },
    KnobDef {
        section: "Graphics",
        key: "iAnisotropicFiltering",
        label: "各向异性过滤",
        hint: "0–4",
    },
    KnobDef {
        section: "Graphics",
        key: "iMultisampleType",
        label: "多重采样 MSAA",
        hint: "0 / 2 / 4 / 8",
    },
    KnobDef {
        section: "General",
        key: "iMaxFrameRate",
        label: "帧率上限",
        hint: "整数，0 为不限制",
    },
    KnobDef {
        section: "General",
        key: "iNumHints",
        label: "界面提示数",
        hint: "0 可减少开销",
    },
    KnobDef {
        section: "ShadowMap",
        key: "bShadowMap",
        label: "动态阴影",
        hint: "true / false",
    },
    KnobDef {
        section: "ShadowMap",
        key: "iShadowMapTextureSize",
        label: "阴影贴图尺寸",
        hint: "512 / 1024 / 2048 / 4096",
    },
    KnobDef {
        section: "ShadowMap",
        key: "iShadowMapNumPasses",
        label: "阴影分级层数",
        hint: "1–4",
    },
    KnobDef {
        section: "Battle",
        key: "iMaxNumCorpses",
        label: "尸体上限",
        hint: "整数",
    },
    KnobDef {
        section: "Battle",
        key: "iMaxNumRagdolls",
        label: "布娃娃上限",
        hint: "整数",
    },
    KnobDef {
        section: "Threads",
        key: "iNumTaskThreads",
        label: "任务线程数",
        hint: "建议 = 物理核心数",
    },
    KnobDef {
        section: "PostFx",
        key: "iFxaa",
        label: "FXAA 抗锯齿",
        hint: "0 / 1",
    },
    KnobDef {
        section: "Sound",
        key: "bSound",
        label: "音效",
        hint: "true / false",
    },
    KnobDef {
        section: "Sound",
        key: "bMusic",
        label: "音乐",
        hint: "true / false",
    },
    KnobDef {
        section: "Sound",
        key: "bHrtfFilter",
        label: "HRTF 滤波",
        hint: "true / false，关掉更省 CPU",
    },
];

pub fn config_dir() -> PathBuf {
    // 测试 / 便携模式可通过环境变量重定向配置目录。
    if let Some(custom) = std::env::var_os("PCL_WARBAND_CONFIG_DIR") {
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    let docs = dirs::document_dir().unwrap_or_else(|| PathBuf::from("."));
    docs.join("Mount&Blade Warband WSE2")
}

pub fn config_path() -> PathBuf {
    config_dir().join("rgl_config.ini")
}

/// 读取配置行（文件不存在或读取失败时返回空列表，与旧版一致）。
pub fn read_config_lines() -> Vec<String> {
    read_config_lines_from(&config_path())
}

pub fn read_config_lines_from(path: &Path) -> Vec<String> {
    match crate::util::read_to_string_lossy(path) {
        Ok(text) => text
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn is_section_header(trimmed: &str) -> bool {
    trimmed.len() > 2 && trimmed.starts_with('[') && trimmed.ends_with(']')
}

fn header_matches(trimmed: &str, section: &str) -> bool {
    is_section_header(trimmed)
        && trimmed[1..trimmed.len() - 1]
            .trim()
            .eq_ignore_ascii_case(section)
}

/// 找 `[section]` 下的 `key` 值；找不到返回 fallback。
pub fn get_config(lines: &[String], section: &str, key: &str, fallback: &str) -> String {
    let mut in_section = false;
    for raw in lines {
        let line = raw.trim();
        if is_section_header(line) {
            in_section = header_matches(line, section);
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(key) {
            return v.trim().to_string();
        }
    }
    fallback.to_string()
}

/// 修改/插入一个配置项（保留其余行与注释）。与旧版 `WarbandSetConfig` 语义一致。
pub fn set_config(lines: &mut Vec<String>, section: &str, key: &str, value: &str) -> bool {
    let header_index = lines
        .iter()
        .position(|raw| header_matches(raw.trim(), section));

    let Some(header_index) = header_index else {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("[{section}]"));
        lines.push(format!("{key}={value}"));
        return true;
    };

    let mut insert_at = header_index + 1;
    let mut i = header_index + 1;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if is_section_header(trimmed) {
            break;
        }
        if let Some((k, _)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                lines[i] = format!("{key}={value}");
                return true;
            }
        }
        if !trimmed.is_empty() {
            insert_at = i + 1;
        }
        i += 1;
    }
    lines.insert(insert_at, format!("{key}={value}"));
    true
}

fn config_file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rgl_config.ini".to_string())
}

/// 保存到默认 rgl_config.ini；返回备份文件名（无备份返回 None）。
pub fn save_config(lines: &[String]) -> Result<Option<String>, String> {
    save_config_to(&config_path(), lines)
}

/// 写前备份原文件（同目录 `rgl_config.ini.bak_yyyyMMdd_HHmmss`），临时文件原子替换。
pub fn save_config_to(path: &Path, lines: &[String]) -> Result<Option<String>, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "配置路径无父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    let file_name = config_file_name(path);

    let mut backup_name: Option<String> = None;
    if path.exists() {
        let backup = format!("{file_name}.bak_{}", now_stamp());
        fs::copy(path, parent.join(&backup)).map_err(|e| format!("备份配置失败：{e}"))?;
        backup_name = Some(backup);
        prune_backups(parent, &file_name, 10);
    }

    let mut temp = path.as_os_str().to_os_string();
    temp.push(".pcl.tmp");
    let temp = PathBuf::from(temp);
    let mut text = lines.join("\r\n");
    if !lines.is_empty() {
        text.push_str("\r\n");
    }
    fs::write(&temp, text).map_err(|e| format!("写入临时配置失败：{e}"))?;
    atomic_replace(&temp, path).map_err(|e| format!("替换配置失败：{e}"))?;
    Ok(backup_name)
}

/// 只保留最近 `keep` 份 `.bak_yyyyMMdd_HHmmss` 备份。
pub fn prune_backups(dir: &Path, file_name: &str, keep: usize) {
    let prefix = format!("{file_name}.bak_");
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<PathBuf> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .collect();
    if backups.len() <= keep {
        return;
    }
    backups.sort();
    let remove_count = backups.len() - keep;
    for path in backups.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

/// 三套预设：低配 / 均衡 / 高画质。返回 (section, key, value)。
pub fn preset_values(level: &str) -> Vec<(&'static str, &'static str, &'static str)> {
    let values: Vec<(&str, &str, &str)> = match level {
        "low" => vec![
            ("Graphics", "bOnDemandTextures", "true"),
            ("Graphics", "iTextureQuality", "1"),
            ("Graphics", "iAnisotropicFiltering", "0"),
            ("Graphics", "iMultisampleType", "0"),
            ("General", "iMaxFrameRate", "60"),
            ("ShadowMap", "iShadowMapTextureSize", "512"),
            ("ShadowMap", "iShadowMapNumPasses", "2"),
            ("Battle", "iMaxNumCorpses", "500"),
            ("Battle", "iMaxNumRagdolls", "40"),
            ("Threads", "iNumTaskThreads", "2"),
            ("PostFx", "iFxaa", "0"),
        ],
        "high" => vec![
            ("Graphics", "bOnDemandTextures", "true"),
            ("Graphics", "iTextureQuality", "3"),
            ("Graphics", "iAnisotropicFiltering", "4"),
            ("Graphics", "iMultisampleType", "4"),
            ("General", "iMaxFrameRate", "144"),
            ("ShadowMap", "iShadowMapTextureSize", "2048"),
            ("ShadowMap", "iShadowMapNumPasses", "4"),
            ("Battle", "iMaxNumCorpses", "2000"),
            ("Battle", "iMaxNumRagdolls", "100"),
            ("Threads", "iNumTaskThreads", "4"),
            ("PostFx", "iFxaa", "1"),
        ],
        _ => vec![
            ("Graphics", "bOnDemandTextures", "true"),
            ("Graphics", "iTextureQuality", "2"),
            ("Graphics", "iAnisotropicFiltering", "2"),
            ("Graphics", "iMultisampleType", "0"),
            ("General", "iMaxFrameRate", "120"),
            ("ShadowMap", "iShadowMapTextureSize", "1024"),
            ("ShadowMap", "iShadowMapNumPasses", "3"),
            ("Battle", "iMaxNumCorpses", "2000"),
            ("Battle", "iMaxNumRagdolls", "100"),
            ("Threads", "iNumTaskThreads", "3"),
            ("PostFx", "iFxaa", "1"),
        ],
    };
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_set_sections() {
        let mut lines: Vec<String> = vec![
            "# comment".into(),
            "[Graphics]".into(),
            "iTextureQuality=2".into(),
            "".into(),
            "[Battle]".into(),
            "iMaxNumCorpses = 300".into(),
            "".into(),
        ];
        assert_eq!(get_config(&lines, "graphics", "ITextureQuality", "x"), "2");
        assert!(set_config(&mut lines, "Graphics", "iTextureQuality", "3"));
        assert_eq!(get_config(&lines, "Graphics", "iTextureQuality", "x"), "3");
        assert!(set_config(&mut lines, "General", "iMaxFrameRate", "60"));
        assert_eq!(get_config(&lines, "General", "iMaxFrameRate", "x"), "60");
        assert!(set_config(&mut lines, "Battle", "iMaxNumRagdolls", "40"));
        assert_eq!(get_config(&lines, "Battle", "iMaxNumRagdolls", "x"), "40");
    }

    #[test]
    fn save_creates_backup() {
        let dir = std::env::temp_dir().join(format!("pclw-cfg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rgl_config.ini");
        fs::write(&path, "[Graphics]\r\niTextureQuality=1\r\n").unwrap();
        let lines = vec!["[Graphics]".to_string(), "iTextureQuality=3".to_string()];
        let backup = save_config_to(&path, &lines).unwrap().unwrap();
        assert!(backup.starts_with("rgl_config.ini.bak_"));
        assert!(dir.join(&backup).is_file());
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("iTextureQuality=3")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn presets_have_eleven_items() {
        assert_eq!(preset_values("low").len(), 11);
        assert_eq!(preset_values("mid").len(), 11);
        assert_eq!(preset_values("high").len(), 11);
    }
}
