//! eframe/egui 图形界面：战团主页 + 下载页（对应原 PCL 战团版的 3 个页面）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, RichText, Stroke, Vec2};

use crate::config::{self, KNOB_DEFS, MISSING_VALUE};
use crate::download::{self, DownloadState, DownloadTask};
use crate::settings::Settings;
use crate::theme;
use crate::util::{self, format_size};
use crate::warband::{self, CheckItem, CheckLevel, ModuleInfo, WarbandRuntime};
use crate::{art, mod_library, wse2};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Warband,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone)]
struct Toast {
    text: String,
    kind: ToastKind,
    created: Instant,
}

#[derive(Debug, Clone, Copy)]
struct RateSample {
    at: Instant,
    bytes: u64,
    speed: f64,
}

pub struct WarbandApp {
    settings: Settings,
    tab: Tab,
    // --- 战团页数据 ---
    modules: Vec<ModuleInfo>,
    module_status: String,
    checks: Vec<CheckItem>,
    diagnosis: String,
    log_text: String,
    knobs: Vec<String>,
    config_status: String,
    wse2_status: String,
    game_path_input: String,
    launch_status: String,
    art_path: Option<PathBuf>,
    art_loaded_from: Option<PathBuf>,
    art_texture: Option<egui::TextureHandle>,
    art_texture_size: [u32; 2],
    show_checks: bool,
    show_log: bool,
    show_config: bool,
    toast: Option<Toast>,
    // --- 下载页状态 ---
    dl_url: String,
    dl_dir: String,
    dl_file_name: String,
    dl_threads: usize,
    dl_unzip: bool,
    dl_hint: String,
    dl_tasks: Vec<Arc<DownloadTask>>,
    dl_next_id: u64,
    dl_rates: HashMap<u64, RateSample>,
    dl_resume_pending: Vec<u64>,
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl WarbandApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);

        let mut settings = Settings::load();
        let saved_path = settings.game_path.trim().to_string();
        if saved_path.is_empty() || !Path::new(&saved_path).is_dir() {
            if let Some(detected) = warband::detect_game_path() {
                settings.game_path = path_string(&detected);
            }
        }
        if settings.runtime.is_dedicated() {
            // 界面与原版一样只暴露 x86/x64 两档。
            settings.runtime = WarbandRuntime::X64;
        }

        let game_path = settings.game_path.clone();
        let start_tab = if std::env::var("PCL_WARBAND_START_TAB")
            .map(|v| v.eq_ignore_ascii_case("download"))
            .unwrap_or(false)
        {
            Tab::Download
        } else {
            Tab::Warband
        };
        let mut app = Self {
            settings,
            tab: start_tab,
            modules: Vec::new(),
            module_status: String::new(),
            checks: Vec::new(),
            diagnosis: String::new(),
            log_text: String::new(),
            knobs: vec![MISSING_VALUE.to_string(); KNOB_DEFS.len()],
            config_status: String::new(),
            wse2_status: String::new(),
            game_path_input: game_path,
            launch_status: String::new(),
            art_path: None,
            art_loaded_from: None,
            art_texture: None,
            art_texture_size: [0, 0],
            show_checks: true,
            show_log: false,
            show_config: false,
            toast: None,
            dl_url: String::new(),
            dl_dir: String::new(),
            dl_file_name: String::new(),
            dl_threads: 8,
            dl_unzip: false,
            dl_hint: String::new(),
            dl_tasks: Vec::new(),
            dl_next_id: 1,
            dl_rates: HashMap::new(),
            dl_resume_pending: Vec::new(),
        };
        app.dl_dir = path_string(&app.default_download_dir());
        app.reload_after_game_change();
        if app.settings.game_path != app.game_path_input {
            // 自动检测到的路径只影响当前显示，等用户点击「加载」时才写设置。
        }
        app
    }

    fn default_download_dir(&self) -> PathBuf {
        let gp = self.settings.game_path.trim();
        if !gp.is_empty() {
            Path::new(gp).join("Modules")
        } else {
            dirs::document_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("PCL Warband Downloads")
        }
    }

    fn game_path(&self) -> &Path {
        Path::new(self.settings.game_path.trim())
    }

    fn effective_runtime(&self) -> WarbandRuntime {
        if self.settings.runtime.is_dedicated() {
            WarbandRuntime::X64
        } else {
            self.settings.runtime
        }
    }

    fn selected_module_index(&self) -> Option<usize> {
        let wanted = self.settings.module.to_lowercase();
        if wanted.is_empty() {
            return None;
        }
        self.modules
            .iter()
            .position(|m| m.folder.to_lowercase() == wanted)
    }

    fn selected_module(&self) -> Option<&ModuleInfo> {
        self.selected_module_index().map(|i| &self.modules[i])
    }

    fn persist_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            self.toast_kind(format!("保存设置失败：{e}"), ToastKind::Error);
        }
    }

    fn toast_kind(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            text: text.into(),
            kind,
            created: Instant::now(),
        });
    }

    fn toast_ok(&mut self, text: impl Into<String>) {
        self.toast_kind(text, ToastKind::Success);
    }

    fn toast_err(&mut self, text: impl Into<String>) {
        self.toast_kind(text, ToastKind::Error);
    }

    fn toast_info(&mut self, text: impl Into<String>) {
        self.toast_kind(text, ToastKind::Info);
    }

    /// 换游戏目录 / 首次加载后刷新战团页所有数据。
    fn reload_after_game_change(&mut self) {
        self.scan_modules_only();
        self.load_knobs();
        self.refresh_wse2();
        self.refresh_checks();
        self.refresh_log();
        self.diagnosis.clear();
        self.refresh_art();
    }

    fn scan_modules_only(&mut self) {
        self.modules = warband::scan_modules(self.game_path());
        self.ensure_module_selection();
        self.refresh_module_status();
    }

    fn ensure_module_selection(&mut self) {
        if self.modules.is_empty() {
            return;
        }
        if self.selected_module_index().is_some() {
            return;
        }
        let fallback = self
            .modules
            .iter()
            .position(|m| m.folder.eq_ignore_ascii_case("Native"))
            .unwrap_or(0);
        let folder = self.modules[fallback].folder.clone();
        let old = self.settings.module.trim().to_string();
        self.settings.module = folder.clone();
        if !old.is_empty() {
            self.toast_info(format!(
                "上次选的模块「{old}」没找到，本次临时用 {folder}（选择后会记住）"
            ));
        }
    }

    fn refresh_module_status(&mut self) {
        let game_path = self.game_path();
        if self.settings.game_path.trim().is_empty() || !game_path.is_dir() {
            self.module_status = "尚未设置有效的游戏目录。".to_string();
            return;
        }
        if self.modules.is_empty() {
            self.module_status = format!(
                "没有找到模块：请确认 {}\\Modules 存在。",
                game_path.display()
            );
            return;
        }
        let x86 = warband::exe_path(game_path, WarbandRuntime::X86).is_some();
        let x64 = warband::exe_path(game_path, WarbandRuntime::X64).is_some();
        let ded = warband::exe_path(game_path, WarbandRuntime::Dedicated).is_some();
        self.module_status = format!(
            "已识别：x86 {} · x64 {} · 专用服务器 {}　共 {} 个模块",
            if x86 { "✓" } else { "缺失" },
            if x64 { "✓" } else { "缺失" },
            if ded { "✓" } else { "缺失" },
            self.modules.len()
        );
    }

    fn refresh_checks(&mut self) {
        self.checks = warband::preflight(
            self.game_path(),
            self.selected_module(),
            self.effective_runtime(),
        );
    }

    fn refresh_wse2(&mut self) {
        self.wse2_status = wse2::wse2_status_text(self.game_path());
    }

    fn refresh_log(&mut self) {
        self.log_text = if self.settings.game_path.trim().is_empty() {
            "尚未设置游戏目录。".to_string()
        } else {
            warband::read_log_tail(self.game_path(), 120)
        };
    }

    fn load_knobs(&mut self) {
        let lines = config::read_config_lines();
        self.knobs = KNOB_DEFS
            .iter()
            .map(|d| config::get_config(&lines, d.section, d.key, MISSING_VALUE))
            .collect();
        let path = config::config_path();
        self.config_status = if path.is_file() {
            format!("已加载 {}", path.display())
        } else {
            "未找到 rgl_config.ini，保存时会新建（先运行一次游戏可生成完整默认值）。".to_string()
        };
    }

    fn refresh_art(&mut self) {
        self.art_path = art::find_module_art(&self.settings.module, self.game_path());
    }

    fn sync_art_texture(&mut self, ctx: &egui::Context) {
        if self.art_loaded_from == self.art_path {
            return;
        }
        self.art_loaded_from = self.art_path.clone();
        self.art_texture = None;
        let Some(path) = &self.art_path else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(image) = image::load_from_memory(&bytes) else {
            return;
        };
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let color_image =
            egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        self.art_texture =
            Some(ctx.load_texture("module-art", color_image, egui::TextureOptions::LINEAR));
        self.art_texture_size = [w, h];
    }

    fn select_module(&mut self, index: usize) {
        let Some(folder) = self.modules.get(index).map(|m| m.folder.clone()) else {
            return;
        };
        self.settings.module = folder.clone();
        self.persist_settings();
        self.refresh_checks();
        self.refresh_art();
        self.launch_status = format!("将启动：{folder}");
    }

    fn set_runtime(&mut self, runtime: WarbandRuntime) {
        self.settings.runtime = runtime;
        self.persist_settings();
        self.refresh_checks();
    }

    // ---------------- 战团页动作 ----------------

    fn apply_game_path(&mut self) {
        let path = self.game_path_input.trim().trim_matches('"').to_string();
        if path.is_empty() || !Path::new(&path).is_dir() {
            self.toast_err(format!("目录不存在：{path}"));
            return;
        }
        let old_default_dir = path_string(&self.default_download_dir());
        let changed = self.settings.game_path != path;
        self.settings.game_path = path;
        if changed {
            self.persist_settings();
        }
        self.reload_after_game_change();
        if self.dl_dir.trim().is_empty() || self.dl_dir == old_default_dir {
            self.dl_dir = path_string(&self.default_download_dir());
        }
        self.toast_ok("游戏目录已加载");
    }

    fn detect_game(&mut self) {
        match warband::detect_game_path() {
            Some(path) => {
                self.game_path_input = path_string(&path);
                self.apply_game_path();
                self.toast_ok(format!("已自动定位：{}", path.display()));
            }
            None => self.toast_err("未能自动定位 Warband，请手动选择游戏目录。"),
        }
    }

    fn browse_game(&mut self) {
        let current = PathBuf::from(self.game_path_input.trim());
        let mut dialog = rfd::FileDialog::new().set_title("选择 Mount & Blade Warband 安装目录");
        if current.is_dir() {
            dialog = dialog.set_directory(&current);
        }
        if let Some(folder) = dialog.pick_folder() {
            self.game_path_input = path_string(&folder);
            self.apply_game_path();
        }
    }

    fn install_wse2_bundled(&mut self) {
        if !self.game_path().is_dir() {
            self.toast_err("先设置游戏目录，才能安装 WSE2。");
            return;
        }
        let report = wse2::install_bundled_wse2(self.game_path());
        let ok = wse2::wse2_missing(self.game_path()).is_empty();
        self.launch_status = report.replace('\n', " ").trim().to_string();
        if ok {
            self.toast_ok("WSE2 安装完成");
        } else {
            self.toast_err(
                report
                    .lines()
                    .next()
                    .unwrap_or("WSE2 安装未完成")
                    .to_string(),
            );
        }
        self.after_wse2_change();
    }

    fn install_wse2_from_zip_dialog(&mut self) {
        if !self.game_path().is_dir() {
            self.toast_err("先设置游戏目录，才能安装 WSE2。");
            return;
        }
        let Some(zip) = rfd::FileDialog::new()
            .set_title("选择 WSE2 安装包（zip）")
            .add_filter("WSE2 压缩包", &["zip"])
            .add_filter("所有文件", &["*"])
            .pick_file()
        else {
            return;
        };
        let report = wse2::install_wse2_from_zip(&zip, self.game_path());
        self.launch_status = report.replace('\n', " ").trim().to_string();
        if wse2::wse2_missing(self.game_path()).is_empty() {
            self.toast_ok("WSE2 安装完成");
        } else {
            self.toast_err(
                report
                    .lines()
                    .next()
                    .unwrap_or("WSE2 安装未完成")
                    .to_string(),
            );
        }
        self.after_wse2_change();
    }

    fn after_wse2_change(&mut self) {
        self.refresh_wse2();
        self.refresh_checks();
        self.scan_modules_only();
    }

    fn do_launch(&mut self) {
        let game_path = self.game_path().to_path_buf();
        let module = self.selected_module().cloned();
        let runtime = self.effective_runtime();
        match warband::launch(
            &game_path,
            module.as_ref(),
            runtime,
            self.settings.no_intro,
            &self.settings.extra_args,
        ) {
            Ok(pid) => {
                self.launch_status = format!("已启动，等待游戏窗口出现…（PID {pid}）");
                self.toast_ok("已启动游戏");
            }
            Err(e) => {
                self.launch_status = e.clone();
                self.toast_err(e);
            }
        }
    }

    fn stop_warband(&mut self) {
        let killed = stop_warband_processes();
        self.launch_status = if killed > 0 {
            format!("已结束 {killed} 个进程。")
        } else {
            "没有发现正在运行的战团进程。".to_string()
        };
    }

    fn change_module_art_dialog(&mut self) {
        if self.settings.module.trim().is_empty() {
            self.toast_err("先选一个模块，再换图。");
            return;
        }
        let Some(image) = rfd::FileDialog::new()
            .set_title("选择模块预览图（png / jpg / webp / bmp）")
            .add_filter("图片", &["png", "jpg", "jpeg", "webp", "bmp"])
            .pick_file()
        else {
            return;
        };
        let msg = art::set_module_art(&self.settings.module, &image);
        if msg.contains("失败") || msg.contains("只支持") || msg.contains("找不到") {
            self.toast_err(msg);
        } else {
            self.toast_ok(msg);
        }
        self.refresh_art();
    }

    fn clear_module_art(&mut self) {
        art::clear_module_art(&self.settings.module);
        self.refresh_art();
        self.toast_info("已清除自定义图，回落到模块自带的 main.bmp");
    }

    fn apply_preset(&mut self, level: &str) {
        let label = match level {
            "low" => "低配",
            "high" => "高画质",
            _ => "均衡",
        };
        let mut lines = config::read_config_lines();
        let values = config::preset_values(level);
        let count = values.len();
        for (section, key, value) in values {
            config::set_config(&mut lines, section, key, value);
        }
        match config::save_config(&lines) {
            Ok(backup) => {
                self.load_knobs();
                self.config_status = match backup {
                    Some(b) => format!("已应用「{label}」预设并写入 {count} 项，原文件备份为 {b}"),
                    None => format!("已应用「{label}」预设并写入 {count} 项（新建配置）。"),
                };
                self.toast_ok(format!("已应用「{label}」预设"));
                self.refresh_checks();
            }
            Err(e) => {
                self.config_status = format!("保存失败：{e}");
                self.toast_err(format!("保存失败：{e}"));
            }
        }
    }

    fn save_knobs(&mut self) {
        let mut lines = config::read_config_lines();
        let mut changed = 0usize;
        for (i, def) in KNOB_DEFS.iter().enumerate() {
            let value = self.knobs.get(i).map(|s| s.trim()).unwrap_or("");
            if value.is_empty() || value == MISSING_VALUE {
                continue;
            }
            config::set_config(&mut lines, def.section, def.key, value);
            changed += 1;
        }
        match config::save_config(&lines) {
            Ok(backup) => {
                self.load_knobs();
                self.config_status = match backup {
                    Some(b) => format!("已写入 {changed} 项，原文件备份为 {b}"),
                    None => format!("已写入 {changed} 项（新建配置）。"),
                };
                self.toast_ok(format!("已保存 WSE2 配置（{changed} 项）"));
                self.refresh_checks();
            }
            Err(e) => {
                self.config_status = format!("保存失败：{e}");
                self.toast_err(format!("保存失败：{e}"));
            }
        }
    }

    fn diagnose_now(&mut self) {
        if self.settings.game_path.trim().is_empty() {
            self.toast_err("先设置游戏目录。");
            return;
        }
        self.diagnosis = warband::diagnose(self.game_path());
        self.refresh_log();
    }

    // ---------------- 下载页动作 ----------------

    fn start_download_from_form(&mut self) {
        let url = self.dl_url.trim().to_string();
        if url.is_empty() {
            self.dl_hint = "先粘贴一个下载链接。".to_string();
            return;
        }
        let lower = url.to_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            self.dl_hint = "只支持 http/https 链接。".to_string();
            return;
        }
        if let Some(name) = download::netdisk_name(&url) {
            if lower.contains("/s/") {
                self.dl_hint = format!(
                    "这是 {name} 的分享页，不是文件直链。请先转成直链再粘贴（或用客户端下好后手动放入 Modules）。"
                );
                return;
            }
        }
        let mut folder = self.dl_dir.trim().to_string();
        if folder.is_empty() {
            folder = path_string(&self.default_download_dir());
            self.dl_dir = folder.clone();
        }
        if let Err(e) = std::fs::create_dir_all(&folder) {
            self.dl_hint = format!("保存目录不可用：{e}");
            return;
        }
        let mut file_name = self.dl_file_name.trim().to_string();
        if file_name.is_empty() {
            file_name = download::guess_file_name(&url);
        }
        if file_name.is_empty() {
            file_name = format!("download-{}", util::now_stamp_dash());
        }
        file_name = util::sanitize_file_name(&file_name);
        let save_path = Path::new(&folder).join(&file_name);
        let threads = self.dl_threads.clamp(1, 16);
        let do_unzip = self.dl_unzip && file_name.to_lowercase().ends_with(".zip");
        let unzip_to = if do_unzip {
            Some(Path::new(&folder).join(Path::new(&file_name).file_stem().unwrap_or_default()))
        } else {
            None
        };
        let id = self.dl_next_id;
        self.dl_next_id += 1;
        let task = DownloadTask::new(
            id,
            url,
            file_name.clone(),
            save_path,
            threads,
            do_unzip,
            unzip_to,
        );
        task.start();
        self.dl_tasks.push(task);
        self.dl_hint = format!("已加入下载：{file_name}（{threads} 线程）");
        self.dl_url.clear();
        self.dl_file_name.clear();
    }

    fn paste_download_url(&mut self) {
        match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            Ok(text) => {
                self.dl_url = text.trim().to_string();
                if self.dl_file_name.trim().is_empty() {
                    let guess = download::guess_file_name(&self.dl_url);
                    if !guess.is_empty() {
                        self.dl_file_name = guess;
                    }
                }
            }
            Err(e) => self.dl_hint = format!("读取剪贴板失败：{e}"),
        }
    }

    fn update_download_rates(&mut self) {
        let now = Instant::now();
        let mut active_ids = Vec::new();
        for task in &self.dl_tasks {
            let snap = task.snapshot();
            active_ids.push(task.id);
            let entry = self.dl_rates.entry(task.id).or_insert(RateSample {
                at: now,
                bytes: snap.downloaded_bytes,
                speed: 0.0,
            });
            let dt = now.duration_since(entry.at).as_secs_f64();
            if dt >= 0.45 {
                let delta = snap.downloaded_bytes.saturating_sub(entry.bytes);
                entry.speed = delta as f64 / dt;
                entry.bytes = snap.downloaded_bytes;
                entry.at = now;
            }
            if snap.state != DownloadState::Running {
                entry.speed = 0.0;
            }
        }
        self.dl_rates.retain(|id, _| active_ids.contains(id));
    }
}

impl eframe::App for WarbandApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.sync_art_texture(&ctx);

        egui::Panel::top("wb_topbar")
            .exact_size(58.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::HEADER)
                    .inner_margin(egui::Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| self.topbar(ui));

        match self.tab {
            Tab::Warband => {
                egui::Panel::left("wb_sidebar")
                    .exact_size(286.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(
                        egui::Frame::new()
                            .fill(theme::SIDEBAR)
                            .inner_margin(egui::Margin::symmetric(18, 14)),
                    )
                    .show(ui, |ui| self.sidebar(ui));

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG)
                            .inner_margin(egui::Margin::symmetric(16, 14)),
                    )
                    .show(ui, |ui| self.warband_page(ui));
            }
            Tab::Download => {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG)
                            .inner_margin(egui::Margin::symmetric(24, 16)),
                    )
                    .show(ui, |ui| self.download_page(ui));
            }
        }

        self.draw_toast(&ctx);
        if self.toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

impl WarbandApp {
    fn topbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            ui.label(
                RichText::new("PCL")
                    .size(22.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.label(
                RichText::new("战团版")
                    .size(17.0)
                    .strong()
                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 215)),
            );
            ui.add_space(28.0);
            let mut new_tab = self.tab;
            if tab_button(ui, "战团", self.tab == Tab::Warband).clicked() {
                new_tab = Tab::Warband;
            }
            if tab_button(ui, "下载", self.tab == Tab::Download).clicked() {
                new_tab = Tab::Download;
            }
            self.tab = new_tab;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("Rust 重写版  ·  v{APP_VERSION}"))
                        .size(12.0)
                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
                );
            });
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("wb_sidebar_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(2.0);
                ui.label(
                    RichText::new("战团")
                        .size(30.0)
                        .strong()
                        .color(theme::HEADER_DEEP),
                );
                ui.label(
                    RichText::new("Mount & Blade Warband · WSE2")
                        .size(12.0)
                        .color(theme::SUBTEXT),
                );
                ui.add_space(12.0);
                self.draw_art_card(ui);
                ui.add_space(12.0);
                self.draw_sidebar_info(ui);
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(4.0);
                if full_width_button(ui, "启动游戏").clicked() {
                    self.do_launch();
                }
                ui.add_space(4.0);
                if full_width_button(ui, "打开游戏目录").clicked() {
                    let p = self.game_path().to_path_buf();
                    if p.is_dir() {
                        util::open_folder(&p);
                    } else {
                        self.toast_info("还没有设置有效的游戏目录。");
                    }
                }
                if full_width_button(ui, "打开配置目录").clicked() {
                    let dir = config::config_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    util::open_folder(&dir);
                }
                ui.add_space(10.0);
                ui.label(
                    RichText::new("基于 PCL2 的第三方二次创作\nWSE2 官方构建 · 不修改游戏文件")
                        .size(11.0)
                        .color(theme::SUBTEXT),
                );
            });
    }

    fn draw_art_card(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let height = (width * 0.70).clamp(150.0, 210.0);
        let (rect, _response) =
            ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(
            rect,
            egui::CornerRadius::same(10),
            Color32::from_rgb(228, 238, 251),
        );
        if let (Some(texture), [w, h]) = (&self.art_texture, self.art_texture_size) {
            if w > 0 && h > 0 {
                let src_aspect = w as f32 / h as f32;
                let dst_aspect = rect.width() / rect.height();
                let uv = if src_aspect > dst_aspect {
                    let uw = dst_aspect / src_aspect;
                    let x = (1.0 - uw) / 2.0;
                    egui::Rect::from_min_max(egui::pos2(x, 0.0), egui::pos2(x + uw, 1.0))
                } else {
                    let uh = src_aspect / dst_aspect;
                    let y = (1.0 - uh) / 2.0;
                    egui::Rect::from_min_max(egui::pos2(0.0, y), egui::pos2(1.0, y + uh))
                };
                painter.image(texture.id(), rect, uv, Color32::WHITE);
            }
        } else {
            let text = if self.settings.module.trim().is_empty() {
                "（未选择模块）"
            } else {
                "模块预览图\n点下方「更换图片」选一张"
            };
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                text,
                FontId::new(13.0, egui::FontFamily::Proportional),
                theme::SUBTEXT,
            );
        }
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(10),
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let gap = 8.0;
            let button_width = ((ui.available_width() - gap) / 2.0).max(60.0);
            if ui
                .add_sized(
                    [button_width, 28.0],
                    egui::Button::new(RichText::new("更换图片").size(12.5))
                        .fill(Color32::WHITE)
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .corner_radius(6),
                )
                .clicked()
            {
                self.change_module_art_dialog();
            }
            if ui
                .add_sized(
                    [button_width, 28.0],
                    egui::Button::new(RichText::new("清除").size(12.5))
                        .fill(Color32::WHITE)
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .corner_radius(6),
                )
                .clicked()
            {
                self.clear_module_art();
            }
        });
    }

    fn draw_sidebar_info(&self, ui: &mut egui::Ui) {
        let module_name = self
            .selected_module()
            .map(|m| m.folder.clone())
            .unwrap_or_else(|| "（未选择）".to_string());
        sidebar_field(ui, "当前模块", &module_name);
        sidebar_field(ui, "运行目标", self.effective_runtime().display_name());
        let path = if self.settings.game_path.trim().is_empty() {
            "未设置"
        } else {
            self.settings.game_path.trim()
        };
        sidebar_field(ui, "游戏目录", path);
    }

    fn warband_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("wb_main_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.draw_game_card(ui);
                self.draw_launch_card(ui);
                self.draw_checks_card(ui);
                self.draw_diagnostic_card(ui);
                self.draw_config_card(ui);
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "PCL 战团版（Rust 重写）· 界面与设置体系来自 PCL2（© 龙腾猫跃）· 本作是第三方修改版，与 PCL 官方、TaleWorlds、WSE2 作者均无关联。",
                    )
                    .size(11.0)
                    .color(theme::SUBTEXT),
                );
                ui.add_space(12.0);
            });
    }

    fn draw_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = self.toast.clone() else {
            return;
        };
        if toast.created.elapsed() > Duration::from_secs(5) {
            self.toast = None;
            return;
        }
        let bg = match toast.kind {
            ToastKind::Info => Color32::from_rgb(31, 47, 66),
            ToastKind::Success => Color32::from_rgb(26, 105, 73),
            ToastKind::Error => Color32::from_rgb(143, 46, 46),
        };
        egui::Area::new(egui::Id::unique("pcl_toast"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, egui::vec2(-24.0, -22.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(bg)
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&toast.text).size(13.0).color(Color32::WHITE),
                            )
                            .wrap(),
                        );
                    });
            });
    }
}

fn tab_button<'a>(ui: &mut egui::Ui, label: &'a str, selected: bool) -> egui::Response {
    let fill = if selected {
        Color32::WHITE
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 34)
    };
    let fg = if selected {
        theme::ACCENT_DARK
    } else {
        Color32::WHITE
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(14.5).strong().color(fg))
            .fill(fill)
            .stroke(Stroke::NONE)
            .corner_radius(17)
            .min_size(Vec2::new(86.0, 34.0)),
    )
}

fn sidebar_field(ui: &mut egui::Ui, title: &str, value: &str) {
    ui.label(RichText::new(title).size(11.5).color(theme::ACCENT));
    ui.add(
        egui::Label::new(RichText::new(value).size(13.0).color(theme::TEXT))
            .wrap()
            .selectable(false),
    );
    ui.add_space(4.0);
}

fn full_width_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let width = ui.available_width();
    ui.add_sized(
        [width, 30.0],
        egui::Button::new(RichText::new(text).size(13.0).color(theme::TEXT))
            .fill(Color32::WHITE)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(7),
    )
}

const WSE2_OFFICIAL_URL: &str =
    "https://forums.taleworlds.com/index.php?threads/warband-script-enhancer-2.384882/";

impl WarbandApp {
    fn command_preview(&self) -> String {
        let runtime = self.effective_runtime();
        let Some(module) = self.selected_module() else {
            return "（选择游戏目录与模块后显示将要执行的命令行）".to_string();
        };
        if self.settings.game_path.trim().is_empty() {
            return "（选择游戏目录与模块后显示将要执行的命令行）".to_string();
        }
        let exe = self.game_path().join(runtime.exe_name());
        format!(
            "{} {}",
            exe.display(),
            warband::build_arguments(
                &module.folder,
                runtime,
                self.settings.no_intro,
                &self.settings.extra_args,
            )
        )
    }

    fn draw_game_card(&mut self, ui: &mut egui::Ui) {
        let mut action: Option<&'static str> = None;
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("游戏环境")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_secondary_button(ui, "重新检测").clicked() {
                        action = Some("detect");
                    }
                    ui.label(
                        RichText::new("Steam 注册表 + libraryfolders.vdf")
                            .size(11.5)
                            .color(theme::SUBTEXT),
                    );
                });
            });
            ui.add_space(5.0);

            ui.horizontal(|ui| {
                let field_width = (ui.available_width() - 252.0).max(200.0);
                let response = ui.add_sized(
                    [field_width, 31.0],
                    egui::TextEdit::singleline(&mut self.game_path_input)
                        .hint_text("例如 D:\\SteamLibrary\\steamapps\\common\\MountBlade Warband"),
                );
                let enter_pressed =
                    response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if secondary_button(ui, "自动检测").clicked() {
                    action = Some("detect");
                }
                if secondary_button(ui, "浏览…").clicked() {
                    action = Some("browse");
                }
                if primary_small_button(ui, "加载").clicked() || enter_pressed {
                    action = Some("apply");
                }
            });
            ui.add_space(3.0);

            let status_color = if self.module_status.starts_with("没有找到") {
                theme::ERROR
            } else {
                theme::SUBTEXT
            };
            ui.add(
                egui::Label::new(
                    RichText::new(&self.module_status)
                        .size(12.5)
                        .color(status_color),
                )
                .wrap(),
            );
            ui.add_space(4.0);

            let missing = wse2::wse2_missing(self.game_path());
            let wse2_color = if !self.game_path().is_dir() {
                theme::SUBTEXT
            } else if missing.is_empty() {
                theme::OK
            } else {
                theme::WARN
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(&self.wse2_status)
                        .size(12.5)
                        .color(wse2_color),
                );
                ui.add_space(2.0);
                let install_btn = ui.add_enabled(
                    wse2::has_bundled_wse2(),
                    egui::Button::new(
                        RichText::new("一键安装 WSE2")
                            .size(12.5)
                            .color(theme::ACCENT),
                    )
                    .fill(theme::ACCENT_LIGHT)
                    .stroke(Stroke::new(1.0, Color32::from_rgb(183, 211, 251)))
                    .corner_radius(6),
                );
                if install_btn.clicked() {
                    action = Some("install_wse2");
                }
                if secondary_button(ui, "从 zip 安装…").clicked() {
                    action = Some("install_zip");
                }
                if secondary_button(ui, "WSE2 官方页").clicked() {
                    action = Some("wse2_site");
                }
            });
        });
        match action {
            Some("detect") => self.detect_game(),
            Some("browse") => self.browse_game(),
            Some("apply") => self.apply_game_path(),
            Some("install_wse2") => self.install_wse2_bundled(),
            Some("install_zip") => self.install_wse2_from_zip_dialog(),
            Some("wse2_site") => {
                util::open_url(WSE2_OFFICIAL_URL);
            }
            _ => {}
        }
        ui.add_space(12.0);
    }

    fn draw_launch_card(&mut self, ui: &mut egui::Ui) {
        let mut chosen = self.selected_module_index();
        let original_choice = chosen;
        let mut runtime_changed: Option<WarbandRuntime> = None;
        let mut refresh_modules = false;
        let mut settings_changed = false;
        let mut launch_clicked = false;
        let mut stop_clicked = false;
        let mut search_module = false;
        let mut runtime = self.effective_runtime();

        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("启动设置")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("模块名裸传 · --module 放最后 · 工作目录 = 游戏根目录")
                            .size(11.5)
                            .color(theme::SUBTEXT),
                    );
                });
            });
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.add_sized(
                    [56.0, 22.0],
                    egui::Label::new(RichText::new("模块").size(13.0).color(theme::SUBTEXT)),
                );
                let selected_text = chosen
                    .and_then(|i| self.modules.get(i))
                    .map(|m| m.folder.clone())
                    .unwrap_or_else(|| "（未选择）".to_string());
                let combo_width = (ui.available_width() - 70.0).max(180.0);
                egui::ComboBox::from_id_salt("wb_module_combo")
                    .width(combo_width)
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        if self.modules.is_empty() {
                            ui.label("没有找到模块");
                        }
                        for (i, m) in self.modules.iter().enumerate() {
                            let text = format!("{}   ·   {}", m.folder, m.detail_text());
                            if ui.selectable_label(chosen == Some(i), text).clicked() {
                                chosen = Some(i);
                            }
                        }
                    });
                if secondary_button(ui, "刷新").clicked() {
                    refresh_modules = true;
                }
            });

            if let Some(m) = chosen.and_then(|i| self.modules.get(i)) {
                let detail = m.detail_text();
                let folder = m.folder.clone();
                ui.horizontal(|ui| {
                    ui.add_space(58.0);
                    ui.label(RichText::new(detail).size(11.5).color(theme::SUBTEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("在中文站搜索本模块")
                                        .size(11.5)
                                        .color(theme::ACCENT),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            search_module = true;
                        }
                    });
                });
                let _ = folder;
            }

            ui.horizontal(|ui| {
                ui.add_sized(
                    [56.0, 22.0],
                    egui::Label::new(RichText::new("运行时").size(13.0).color(theme::SUBTEXT)),
                );
                ui.radio_value(&mut runtime, WarbandRuntime::X86, " 32 位（x86）");
                ui.radio_value(&mut runtime, WarbandRuntime::X64, " 64 位（x64）");
                ui.add_space(8.0);
                ui.label(
                    RichText::new("与 WSE2 官方启动器一致")
                        .size(11.5)
                        .color(theme::SUBTEXT),
                );
            });

            ui.horizontal(|ui| {
                ui.add_sized(
                    [56.0, 22.0],
                    egui::Label::new(RichText::new("选项").size(13.0).color(theme::SUBTEXT)),
                );
                if ui
                    .checkbox(&mut self.settings.no_intro, "跳过开场动画")
                    .changed()
                {
                    settings_changed = true;
                }
                ui.add_space(8.0);
                ui.label(RichText::new("附加参数").size(12.5).color(theme::SUBTEXT));
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.settings.extra_args)
                        .hint_text("按原样追加到命令行（可留空）")
                        .desired_width(ui.available_width()),
                );
                if edit.changed() {
                    settings_changed = true;
                }
            });
            ui.add_space(5.0);

            let preview = self.command_preview();
            egui::Frame::new()
                .fill(Color32::from_rgb(247, 250, 255))
                .stroke(Stroke::new(1.0, Color32::from_rgb(227, 235, 246)))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(preview)
                                .size(12.0)
                                .monospace()
                                .color(theme::HEADER_DEEP),
                        )
                        .wrap(),
                    );
                });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                if primary_button(ui, "启动游戏").clicked() {
                    launch_clicked = true;
                }
                if secondary_button(ui, "结束进程").clicked() {
                    stop_clicked = true;
                }
                if self.settings.game_path.trim().is_empty() {
                    ui.label(
                        RichText::new("先在上方设置游戏目录")
                            .size(12.0)
                            .color(theme::WARN),
                    );
                }
            });
            if !self.launch_status.is_empty() {
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&self.launch_status)
                            .size(12.0)
                            .color(theme::SUBTEXT),
                    )
                    .wrap(),
                );
            }
        });

        if runtime != self.effective_runtime() {
            runtime_changed = Some(runtime);
        }
        if let Some(rt) = runtime_changed {
            self.set_runtime(rt);
        }
        if let Some(index) = chosen {
            if original_choice != Some(index) {
                self.select_module(index);
            }
        }
        if refresh_modules {
            self.scan_modules_only();
            self.refresh_wse2();
            self.refresh_checks();
            self.refresh_art();
            self.refresh_log();
        }
        if settings_changed {
            self.persist_settings();
        }
        if search_module {
            if let Some(m) = self.selected_module() {
                util::open_url(&mod_library::chinese_search_url(&m.folder));
            }
        }
        if launch_clicked {
            self.do_launch();
        }
        if stop_clicked {
            self.stop_warband();
        }
        ui.add_space(12.0);
    }
}

fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(12.5).color(theme::TEXT))
            .fill(Color32::from_rgb(250, 252, 255))
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(7)
            .min_size(Vec2::new(0.0, 30.0)),
    )
}

fn small_secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(12.0).color(theme::ACCENT))
            .fill(Color32::WHITE)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(6)
            .min_size(Vec2::new(0.0, 25.0)),
    )
}

fn primary_small_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .size(12.5)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(theme::ACCENT)
        .stroke(Stroke::NONE)
        .corner_radius(6)
        .min_size(Vec2::new(0.0, 30.0)),
    )
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .size(14.0)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(theme::ACCENT)
        .stroke(Stroke::NONE)
        .corner_radius(8)
        .min_size(Vec2::new(118.0, 36.0)),
    )
}

impl WarbandApp {
    fn draw_checks_card(&mut self, ui: &mut egui::Ui) {
        let ok = self
            .checks
            .iter()
            .filter(|c| c.level == CheckLevel::Ok)
            .count();
        let warn = self
            .checks
            .iter()
            .filter(|c| c.level == CheckLevel::Warn)
            .count();
        let fail = self
            .checks
            .iter()
            .filter(|c| c.level == CheckLevel::Fail)
            .count();
        let mut toggle = false;
        let mut recheck = false;
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("启动前体检")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.label(
                    RichText::new(format!("通过 {ok} · 提醒 {warn} · 失败 {fail}"))
                        .size(12.0)
                        .color(if fail > 0 {
                            theme::ERROR
                        } else if warn > 0 {
                            theme::WARN
                        } else {
                            theme::OK
                        }),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_secondary_button(ui, if self.show_checks { "收起" } else { "展开" })
                        .clicked()
                    {
                        toggle = true;
                    }
                    if small_secondary_button(ui, "重新检查").clicked() {
                        recheck = true;
                    }
                });
            });

            if self.show_checks {
                ui.add_space(4.0);
                for item in &self.checks {
                    check_row(ui, item);
                }
            } else if let Some(worst) = self
                .checks
                .iter()
                .find(|c| c.level == CheckLevel::Fail)
                .or_else(|| self.checks.iter().find(|c| c.level == CheckLevel::Warn))
            {
                ui.add_space(4.0);
                check_row(ui, worst);
                ui.label(
                    RichText::new("还有更多结果，点「展开」查看全部。")
                        .size(11.5)
                        .color(theme::SUBTEXT),
                );
            }
        });
        if toggle {
            self.show_checks = !self.show_checks;
        }
        if recheck {
            self.refresh_checks();
            self.toast_info("已重新检查");
        }
        ui.add_space(12.0);
    }

    fn draw_diagnostic_card(&mut self, ui: &mut egui::Ui) {
        let mut toggle_log = false;
        let mut refresh_log = false;
        let mut diagnose = false;
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("崩溃速诊")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_secondary_button(
                        ui,
                        if self.show_log {
                            "收起日志"
                        } else {
                            "查看日志"
                        },
                    )
                    .clicked()
                    {
                        toggle_log = true;
                    }
                    if small_secondary_button(ui, "读取日志并诊断").clicked() {
                        diagnose = true;
                    }
                });
            });
            if self.diagnosis.is_empty() {
                ui.label(
                    RichText::new("读取 rgl_log.txt 末尾 400 行，按已知崩溃特征给出人话结论。")
                        .size(12.0)
                        .color(theme::SUBTEXT),
                );
            } else {
                ui.add_space(4.0);
                egui::Frame::new()
                    .fill(Color32::from_rgb(247, 250, 255))
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&self.diagnosis).size(13.0).color(theme::TEXT),
                            )
                            .wrap(),
                        );
                    });
            }
            if self.show_log {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if small_secondary_button(ui, "刷新日志").clicked() {
                        refresh_log = true;
                    }
                    ui.label(
                        RichText::new("日志末尾（最后 120 行）")
                            .size(11.5)
                            .color(theme::SUBTEXT),
                    );
                });
                egui::Frame::new()
                    .fill(Color32::from_rgb(244, 247, 252))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("wb_log_scroll")
                            .max_height(170.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&self.log_text)
                                            .monospace()
                                            .size(11.5)
                                            .color(theme::TEXT),
                                    )
                                    .wrap(),
                                );
                            });
                    });
            }
        });
        if toggle_log {
            self.show_log = !self.show_log;
            if self.show_log {
                self.refresh_log();
            }
        }
        if refresh_log {
            self.refresh_log();
        }
        if diagnose {
            self.diagnose_now();
        }
        ui.add_space(12.0);
    }

    fn draw_config_card(&mut self, ui: &mut egui::Ui) {
        let mut toggle = false;
        let mut open_dir = false;
        let mut preset: Option<&'static str> = None;
        let mut save = false;
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("WSE2 性能配置")
                        .size(17.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_secondary_button(ui, if self.show_config { "收起" } else { "展开" })
                        .clicked()
                    {
                        toggle = true;
                    }
                    if small_secondary_button(ui, "打开配置目录").clicked() {
                        open_dir = true;
                    }
                });
            });
            ui.add(
                egui::Label::new(
                    RichText::new(&self.config_status)
                        .size(12.0)
                        .color(theme::SUBTEXT),
                )
                .wrap(),
            );
            if self.show_config {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("一键预设").size(12.5).color(theme::SUBTEXT));
                    if small_secondary_button(ui, "低配").clicked() {
                        preset = Some("low");
                    }
                    if small_secondary_button(ui, "均衡").clicked() {
                        preset = Some("mid");
                    }
                    if small_secondary_button(ui, "高画质").clicked() {
                        preset = Some("high");
                    }
                    ui.label(
                        RichText::new("（立即写入并备份原文件）")
                            .size(11.5)
                            .color(theme::SUBTEXT),
                    );
                });
                ui.add_space(4.0);
                egui::Grid::new("knobs_grid")
                    .num_columns(3)
                    .spacing([10.0, 5.0])
                    .show(ui, |ui| {
                        for (i, def) in KNOB_DEFS.iter().enumerate() {
                            let label =
                                ui.label(RichText::new(def.label).size(13.0).color(theme::TEXT));
                            label.on_hover_text(format!("[{}] {}", def.section, def.hint));
                            let edit = ui.add_sized(
                                [110.0, 25.0],
                                egui::TextEdit::singleline(&mut self.knobs[i])
                                    .hint_text(MISSING_VALUE),
                            );
                            edit.on_hover_text(format!("[{}] {}", def.section, def.hint));
                            ui.label(
                                RichText::new(format!("[{}] {}", def.section, def.hint))
                                    .size(11.5)
                                    .color(theme::SUBTEXT),
                            );
                            ui.end_row();
                        }
                    });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if primary_small_button(ui, "保存配置").clicked() {
                        save = true;
                    }
                    ui.label(
                        RichText::new("写入前自动备份（保留最近 10 份），再用临时文件原子替换。")
                            .size(11.5)
                            .color(theme::SUBTEXT),
                    );
                });
            }
        });
        if toggle {
            self.show_config = !self.show_config;
            if self.show_config {
                self.load_knobs();
            }
        }
        if open_dir {
            let dir = config::config_dir();
            let _ = std::fs::create_dir_all(&dir);
            util::open_folder(&dir);
        }
        if let Some(level) = preset {
            self.apply_preset(level);
        }
        if save {
            self.save_knobs();
        }
        ui.add_space(12.0);
    }
}

fn check_row(ui: &mut egui::Ui, item: &CheckItem) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(item.prefix())
                .size(14.0)
                .strong()
                .color(theme::level_color(item.level)),
        );
        ui.add(egui::Label::new(RichText::new(&item.message).size(13.0).color(theme::TEXT)).wrap());
    });
}

impl WarbandApp {
    fn download_page(&mut self, ui: &mut egui::Ui) {
        // 若用户点了「继续」但上次 worker 还没退干净，则稍后自动重试。
        if !self.dl_resume_pending.is_empty() {
            let pending = std::mem::take(&mut self.dl_resume_pending);
            for id in pending {
                if let Some(task) = self.dl_tasks.iter().find(|t| t.id == id) {
                    let snap = task.snapshot();
                    if snap.state == DownloadState::Paused || snap.state == DownloadState::Failed {
                        if snap.active || !task.resume() {
                            self.dl_resume_pending.push(id);
                        }
                    }
                }
            }
        }
        self.update_download_rates();

        let mut clicked: Option<&'static str> = None;
        let mut resume_requests: Vec<u64> = Vec::new();
        let mut clear_finished = false;

        egui::ScrollArea::vertical()
            .id_salt("dl_main_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(RichText::new("下载").size(28.0).strong().color(theme::HEADER_DEEP));
                ui.label(
                    RichText::new("Warband 模块下载 · 多线程分片 · 暂停退出后仍可从断点继续")
                        .size(12.5)
                        .color(theme::SUBTEXT),
                );
                ui.add_space(6.0);

                // -------- 新建下载 --------
                theme::card_frame().show(ui, |ui| {
                    ui.label(RichText::new("新建下载").size(17.0).strong().color(theme::TEXT));
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "粘贴下载链接即可（HTTP/HTTPS 直链、GitHub、ModDB、中文站附件、网盘直链都行）。支持多线程分片与断点续传：暂停、退出启动器后再继续，都从断点接着下。",
                            )
                            .size(12.5)
                            .color(theme::SUBTEXT),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [58.0, 24.0],
                            egui::Label::new(RichText::new("链接").size(13.0).color(theme::SUBTEXT)),
                        );
                        let width = (ui.available_width() - 72.0).max(160.0);
                        let changed = ui
                            .add_sized(
                                [width, 31.0],
                                egui::TextEdit::singleline(&mut self.dl_url).hint_text(
                                    "例如 https://github.com/xxx/yyy/releases/download/v1/mod.zip",
                                ),
                            )
                            .changed();
                        if changed && self.dl_file_name.trim().is_empty() {
                            let guess = download::guess_file_name(&self.dl_url);
                            if !guess.is_empty() {
                                self.dl_file_name = guess;
                            }
                        }
                        if secondary_button(ui, "粘贴").clicked() {
                            clicked = Some("paste");
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [58.0, 24.0],
                            egui::Label::new(RichText::new("保存到").size(13.0).color(theme::SUBTEXT)),
                        );
                        let width = (ui.available_width() - 160.0).max(140.0);
                        ui.add_sized(
                            [width, 31.0],
                            egui::TextEdit::singleline(&mut self.dl_dir),
                        );
                        if secondary_button(ui, "浏览…").clicked() {
                            clicked = Some("browse_dir");
                        }
                        if secondary_button(ui, "模块目录").clicked() {
                            clicked = Some("default_dir");
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [58.0, 24.0],
                            egui::Label::new(RichText::new("文件名").size(13.0).color(theme::SUBTEXT)),
                        );
                        let width = (ui.available_width() - 270.0).max(140.0);
                        ui.add_sized(
                            [width, 31.0],
                            egui::TextEdit::singleline(&mut self.dl_file_name)
                                .hint_text("留空则用链接里的文件名"),
                        );
                        ui.checkbox(&mut self.dl_unzip, "完成后解压到模块目录");
                    });

                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [58.0, 24.0],
                            egui::Label::new(RichText::new("线程").size(13.0).color(theme::SUBTEXT)),
                        );
                        egui::ComboBox::from_id_salt("dl_threads_combo")
                            .width(64.0)
                            .selected_text(self.dl_threads.to_string())
                            .show_ui(ui, |ui| {
                                for n in [1usize, 4, 8, 16] {
                                    ui.selectable_value(&mut self.dl_threads, n, n.to_string());
                                }
                            });
                        if primary_button(ui, "开始下载").clicked() {
                            clicked = Some("start");
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(&self.dl_hint).size(12.0).color(theme::SUBTEXT),
                            )
                            .wrap(),
                        );
                    });

                    let lower_url = self.dl_url.to_lowercase();
                    if let Some(name) = download::netdisk_name(&lower_url) {
                        if lower_url.contains("/s/") {
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "这是 {name} 的分享页，不是文件直链。请先转成直链再粘贴（或用客户端下好后手动放入 Modules）。"
                                    ))
                                    .size(12.0)
                                    .color(theme::WARN),
                                )
                                .wrap(),
                            );
                        }
                    }
                });
                ui.add_space(12.0);

                // -------- 下载任务 --------
                if self.dl_tasks.is_empty() {
                    theme::card_frame().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(RichText::new("下载任务").size(17.0).strong().color(theme::TEXT));
                        ui.label(
                            RichText::new("还没有任务。粘贴链接、点「开始下载」就会出现在这里。")
                                .size(12.5)
                                .color(theme::SUBTEXT),
                        );
                    });
                } else {
                    theme::card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("下载任务").size(17.0).strong().color(theme::TEXT));
                            let finished = self
                                .dl_tasks
                                .iter()
                                .filter(|t| {
                                    let s = t.snapshot();
                                    matches!(
                                        s.state,
                                        DownloadState::Completed | DownloadState::Failed | DownloadState::Canceled
                                    )
                                })
                                .count();
                            ui.label(
                                RichText::new(format!("共 {} 个，{} 个已结束", self.dl_tasks.len(), finished))
                                    .size(12.0)
                                    .color(theme::SUBTEXT),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add_enabled(
                                        finished > 0,
                                        egui::Button::new(RichText::new("清除已结束").size(12.0).color(theme::ACCENT))
                                            .fill(Color32::WHITE)
                                            .stroke(Stroke::new(1.0, theme::BORDER))
                                            .corner_radius(6),
                                    )
                                    .clicked()
                                {
                                    clear_finished = true;
                                }
                            });
                        });
                        ui.add_space(4.0);

                        for i in 0..self.dl_tasks.len() {
                            let task = self.dl_tasks[i].clone();
                            let snap = task.snapshot();
                            let speed = self.dl_rates.get(&task.id).map(|r| r.speed).unwrap_or(0.0);
                            if task_row(ui, &task, &snap, speed) {
                                resume_requests.push(task.id);
                            }
                        }
                    });
                }
                ui.add_space(12.0);

                // -------- 关于网盘 --------
                theme::card_frame().show(ui, |ui| {
                    ui.label(RichText::new("关于网盘").size(17.0).strong().color(theme::TEXT));
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "网盘「分享页」（pan.baidu.com/s/…、123pan.com/s/…、pan.quark.cn/s/… 这类）本身不是文件地址，必须先转成直链才能交给下载器。两种做法：① 用网盘客户端下载到本地后，手动放进 Modules；② 用浏览器里的直链解析工具转出真实地址，再粘贴到上面的「链接」框。",
                            )
                            .size(12.5)
                            .color(theme::SUBTEXT),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        if secondary_button(ui, "打开百度网盘").clicked() {
                            clicked = Some("baidu");
                        }
                        if secondary_button(ui, "打开 123 网盘").clicked() {
                            clicked = Some("123pan");
                        }
                        if secondary_button(ui, "打开夸克网盘").clicked() {
                            clicked = Some("quark");
                        }
                        if secondary_button(ui, "打开骑砍中文站").clicked() {
                            clicked = Some("chinese_site");
                        }
                    });
                });

                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "本页只做下载，不托管、不转存任何文件；请自行确认资源来源与授权。界面与设置体系来自 PCL2（© 龙腾猫跃），本作是基于 PCL 的第三方修改版。",
                        )
                        .size(11.0)
                        .color(theme::SUBTEXT),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
            });

        if let Some(action) = clicked {
            match action {
                "paste" => self.paste_download_url(),
                "browse_dir" => {
                    let current = PathBuf::from(self.dl_dir.trim());
                    let mut dialog = rfd::FileDialog::new().set_title("选择下载保存目录");
                    if current.is_dir() {
                        dialog = dialog.set_directory(&current);
                    }
                    if let Some(folder) = dialog.pick_folder() {
                        self.dl_dir = path_string(&folder);
                    }
                }
                "default_dir" => {
                    self.dl_dir = path_string(&self.default_download_dir());
                }
                "start" => self.start_download_from_form(),
                "baidu" => {
                    util::open_url("https://pan.baidu.com/");
                }
                "123pan" => {
                    util::open_url("https://www.123pan.com/");
                }
                "quark" => {
                    util::open_url("https://pan.quark.cn/");
                }
                "chinese_site" => {
                    util::open_url(mod_library::CHINESE_SITE);
                }
                _ => {}
            }
        }
        for id in resume_requests {
            if let Some(task) = self.dl_tasks.iter().find(|t| t.id == id) {
                if !task.resume() {
                    self.dl_resume_pending.push(id);
                }
            }
        }
        if clear_finished {
            self.dl_tasks.retain(|t| {
                let s = t.snapshot();
                !matches!(
                    s.state,
                    DownloadState::Completed | DownloadState::Failed | DownloadState::Canceled
                )
            });
        }

        let any_active = self.dl_tasks.iter().any(|t| {
            let s = t.snapshot();
            !matches!(
                s.state,
                DownloadState::Completed | DownloadState::Failed | DownloadState::Canceled
            )
        });
        if any_active {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
    }
}

fn download_state_text(snap: &download::DownloadSnapshot) -> String {
    match snap.state {
        DownloadState::Waiting => "等待中".to_string(),
        DownloadState::Running => "下载中".to_string(),
        DownloadState::Paused => "已暂停".to_string(),
        DownloadState::Merging => "合并分片…".to_string(),
        DownloadState::Completed => "已完成".to_string(),
        DownloadState::Failed => format!("失败：{}", snap.error),
        DownloadState::Canceled => "已取消".to_string(),
    }
}

fn format_eta(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// 返回 true 表示用户请求「继续」而 worker 可能尚未退出（由调用方排队重试）。
fn task_row(
    ui: &mut egui::Ui,
    task: &Arc<DownloadTask>,
    snap: &download::DownloadSnapshot,
    speed: f64,
) -> bool {
    let mut resume_clicked = false;
    let finished = matches!(
        snap.state,
        DownloadState::Completed | DownloadState::Failed | DownloadState::Canceled
    );
    let can_pause = matches!(
        snap.state,
        DownloadState::Running | DownloadState::Waiting | DownloadState::Merging
    );
    let can_resume = matches!(snap.state, DownloadState::Paused | DownloadState::Failed);

    egui::Frame::new()
        .fill(Color32::from_rgb(249, 251, 255))
        .stroke(Stroke::new(1.0, Color32::from_rgb(228, 236, 248)))
        .corner_radius(8)
        .inner_margin(egui::Margin::same(11))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&task.file_name)
                            .size(13.5)
                            .strong()
                            .color(theme::TEXT),
                    )
                    .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_secondary_button(ui, "打开位置").clicked() {
                        if snap.state == DownloadState::Completed && task.save_path.is_file() {
                            util::reveal_path(&task.save_path);
                        } else if let Some(parent) = task.save_path.parent() {
                            if parent.is_dir() {
                                util::open_folder(parent);
                            }
                        }
                    }
                    if ui
                        .add_enabled(
                            !finished,
                            egui::Button::new(RichText::new("取消").size(12.0).color(theme::TEXT))
                                .fill(Color32::WHITE)
                                .stroke(Stroke::new(1.0, theme::BORDER))
                                .corner_radius(6),
                        )
                        .clicked()
                    {
                        task.cancel();
                    }
                    if can_resume {
                        if small_secondary_button(ui, "继续").clicked() {
                            resume_clicked = true;
                        }
                    } else if ui
                        .add_enabled(
                            can_pause,
                            egui::Button::new(RichText::new("暂停").size(12.0).color(theme::TEXT))
                                .fill(Color32::WHITE)
                                .stroke(Stroke::new(1.0, theme::BORDER))
                                .corner_radius(6),
                        )
                        .clicked()
                    {
                        task.pause();
                    }
                });
            });

            let mut parts: Vec<String> = vec![download_state_text(snap)];
            if snap.total_bytes > 0 {
                parts.push(format!(
                    "{} / {}",
                    format_size(snap.downloaded_bytes),
                    format_size(snap.total_bytes)
                ));
            } else if snap.downloaded_bytes > 0 {
                parts.push(format_size(snap.downloaded_bytes));
            }
            if snap.state == DownloadState::Running && speed > 0.0 {
                parts.push(format!("{}/s", format_size(speed as u64)));
                if snap.total_bytes > snap.downloaded_bytes {
                    let remain = (snap.total_bytes - snap.downloaded_bytes) as f64 / speed;
                    parts.push(format!("剩余 {}", format_eta(remain)));
                }
            }
            if snap.state == DownloadState::Completed && !snap.message.is_empty() {
                parts.push(snap.message.clone());
            }
            let info_color = if snap.state == DownloadState::Failed {
                theme::ERROR
            } else if snap.state == DownloadState::Completed {
                theme::OK
            } else {
                theme::SUBTEXT
            };
            ui.add(
                egui::Label::new(
                    RichText::new(parts.join("  ·  "))
                        .size(12.0)
                        .color(info_color),
                )
                .wrap(),
            );

            let progress = if snap.state == DownloadState::Completed {
                1.0
            } else if snap.total_bytes > 0 {
                (snap.downloaded_bytes as f32 / snap.total_bytes as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bar_width = ui.available_width();
            let (rect, _resp) =
                ui.allocate_exact_size(Vec2::new(bar_width, 8.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 4.0, Color32::from_rgb(226, 234, 246));
            if progress > 0.0 {
                let fill = egui::Rect::from_min_size(
                    rect.min,
                    Vec2::new(
                        (rect.width() * progress).clamp(0.0, rect.width()),
                        rect.height(),
                    ),
                );
                let fill_color = if snap.state == DownloadState::Failed {
                    theme::ERROR
                } else {
                    theme::ACCENT
                };
                painter.rect_filled(fill, 4.0, fill_color);
            }
        });
    resume_clicked
}

fn load_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}

pub fn run_gui() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1200.0, 820.0])
        .with_min_inner_size([980.0, 640.0])
        .with_title("PCL 战团版");
    if let Some(icon) = load_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "PCL 战团版",
        options,
        Box::new(|cc| Ok(Box::new(WarbandApp::new(cc)))),
    )
}

/// 结束四个 WSE2 可执行文件的所有进程，返回结束的进程数。
fn stop_warband_processes() -> usize {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command as ProcessCommand;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const NAMES: [&str; 4] = [
            "mb_warband_wse2.exe",
            "mb_warband_wse2_x64.exe",
            "mb_warband_wse2_dedicated.exe",
            "mb_warband_wse2_dedicated_x64.exe",
        ];
        let mut total = 0usize;
        for name in NAMES {
            let filter = format!("IMAGENAME eq {name}");
            let Ok(out) = ProcessCommand::new("tasklist")
                .args(["/FI", &filter, "/NH", "/FO", "CSV"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
            else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
            let wanted = name.to_lowercase();
            let count = text.lines().filter(|l| l.contains(&wanted)).count();
            if count == 0 {
                continue;
            }
            let killed = ProcessCommand::new("taskkill")
                .args(["/F", "/T", "/IM", name])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if killed {
                total += count;
            }
        }
        total
    }
    #[cfg(not(windows))]
    {
        0
    }
}
