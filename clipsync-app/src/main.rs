//! clipsync desktop app: egui window with two tabs —
//!   📋 剪贴板: live cross-device clipboard history (text + image), click to copy
//!   📥 收纳箱: a shared temporary inbox; drop/add files & images, other devices
//!             see them and download to their Downloads folder.
//! Plus a menu-bar tray icon (close hides to tray). Engine runs on a bg thread.

use clipsync_daemon::crypto;
use clipsync_daemon::platform::Clipboard;
use clipsync_daemon::sync::{CmdTx, EngineCmd, History, HistoryItem, Stash, StashEntry};
use clipsync_daemon::{config, model, sync};
use eframe::egui;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder, TrayIconEvent};

#[cfg(target_os = "macos")]
mod macos_glass;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn rel_time(ts_ms: u64) -> String {
    let secs = now_ms().saturating_sub(ts_ms) / 1000;
    if secs < 5 { "刚刚".into() }
    else if secs < 60 { format!("{secs}秒前") }
    else if secs < 3600 { format!("{}分钟前", secs / 60) }
    else { format!("{}小时前", secs / 3600) }
}

fn human_size(n: usize) -> String {
    if n < 1024 { format!("{n} B") }
    else if n < 1024 * 1024 { format!("{:.0} KB", n as f64 / 1024.0) }
    else { format!("{:.1} MB", n as f64 / (1024.0 * 1024.0)) }
}

fn mime_of(path: &Path) -> String {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn save_to_downloads(name: &str, bytes: &[u8]) -> Result<String, String> {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).map_err(|_| "no home".to_string())?;
    let dir = Path::new(&home).join("Downloads");
    std::fs::create_dir_all(&dir).ok();
    let mut target = dir.join(name);
    if target.exists() {
        target = dir.join(format!("clipsync-{}-{}", now_ms(), name));
    }
    std::fs::write(&target, bytes).map_err(|e| e.to_string())?;
    Ok(target.display().to_string())
}

fn build_engine_config(file: &config::FileConfig) -> Option<sync::EngineConfig> {
    let group_key: [u8; 32] = model::from_hex(&file.group_key.clone()?).ok()?.try_into().ok()?;
    Some(sync::EngineConfig {
        account: file.account.clone()?,
        device_label: file.device.clone().unwrap_or_else(config::hostname),
        relay_url: file.relay.clone()?,
        token: file.token.clone().unwrap_or_else(|| "testtoken".to_string()),
        group_key,
        epoch: file.epoch.unwrap_or(1),
    })
}

fn tray_image() -> tray_icon::Icon {
    let (w, h) = (18u32, 18u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let inside = x >= 2 && x <= 15 && y >= 2 && y <= 15;
            let corner = (x < 4 || x > 13) && (y < 4 || y > 13);
            if inside && !corner { rgba.extend_from_slice(&[0x2d, 0x9c, 0x8b, 0xff]); }
            else { rgba.extend_from_slice(&[0, 0, 0, 0]); }
        }
    }
    tray_icon::Icon::from_rgba(rgba, w, h).expect("tray icon")
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Clipboard,
    Stash,
}

struct ClipApp {
    history: History,
    stash: Stash,
    cmd_tx: CmdTx,
    clipboard: Arc<dyn Clipboard>,
    textures: HashMap<u64, egui::TextureHandle>,
    stash_textures: HashMap<String, egui::TextureHandle>,
    configured: bool,
    cfg_dir: String,
    tab: Tab,
    tray: Option<TrayIcon>,
    show_id: Option<MenuId>,
    quit_id: Option<MenuId>,
    search: String,
    copied: Option<(u64, f64)>,
    toast: Option<(String, f64)>,
    glass_applied: bool,
    always_on_top: bool,
}

fn show_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
}

impl ClipApp {
    fn ensure_tray(&mut self) {
        if self.tray.is_some() {
            return;
        }
        let menu = Menu::new();
        let show = MenuItem::new("显示窗口", true, None);
        let quit = MenuItem::new("退出 clipsync", true, None);
        let _ = menu.append_items(&[&show, &quit]);
        self.show_id = Some(show.id().clone());
        self.quit_id = Some(quit.id().clone());
        match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("clipsync — 跨设备剪贴板")
            .with_icon(tray_image())
            .build()
        {
            Ok(t) => self.tray = Some(t),
            Err(e) => eprintln!("tray icon error: {e}"),
        }
    }

    fn add_files(&mut self, paths: Vec<std::path::PathBuf>, ctx: &egui::Context) {
        for p in paths {
            match std::fs::read(&p) {
                Ok(bytes) => {
                    if bytes.len() > 8 * 1024 * 1024 {
                        self.toast = Some((format!("{} 太大(>8MB)，本轮先支持小文件", p.display()), ctx.input(|i| i.time)));
                        continue;
                    }
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
                    let mime = mime_of(&p);
                    let _ = self.cmd_tx.send(EngineCmd::AddStash { name: name.clone(), mime, bytes });
                    self.toast = Some((format!("已加入收纳箱：{name}（同步中）"), ctx.input(|i| i.time)));
                }
                Err(e) => self.toast = Some((format!("读取失败：{e}"), ctx.input(|i| i.time))),
            }
        }
    }
}

impl eframe::App for ClipApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // transparent so the macOS NSVisualEffectView (blur) shows through
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(300));
        self.ensure_tray();

        #[cfg(target_os = "macos")]
        if !self.glass_applied && macos_glass::apply() {
            self.glass_applied = true;
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if Some(&ev.id) == self.quit_id.as_ref() {
                std::process::exit(0);
            } else if Some(&ev.id) == self.show_id.as_ref() {
                show_window(ctx);
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click { button: tray_icon::MouseButton::Left, .. } = ev {
                show_window(ctx);
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // dropped files -> stash
        let dropped: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect()
        });
        if !dropped.is_empty() {
            self.tab = Tab::Stash;
            self.add_files(dropped, ctx);
        }

        let now_t = ctx.input(|i| i.time);
        let stash_count = self.stash.lock().map(|v| v.len()).unwrap_or(0);

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading("clipsync");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("打开配置").clicked() {
                        let _ = std::process::Command::new("open").arg(&self.cfg_dir).spawn();
                    }
                    let pin = if self.always_on_top { "📌 已置顶" } else { "📌 置顶" };
                    if ui.button(pin).clicked() {
                        self.always_on_top = !self.always_on_top;
                        let level = if self.always_on_top {
                            egui::WindowLevel::AlwaysOnTop
                        } else {
                            egui::WindowLevel::Normal
                        };
                        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
                    }
                });
            });
            if !self.configured {
                ui.colored_label(
                    egui::Color32::from_rgb(0xd0, 0x70, 0x30),
                    "未配置：点「打开配置」填 relay/account/token/group_key，保存后重启。",
                );
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Clipboard, "📋 剪贴板");
                ui.selectable_value(&mut self.tab, Tab::Stash, format!("📥 收纳箱 ({stash_count})"));
            });
            ui.add_space(6.0);
        });

        if let Some((msg, t)) = self.toast.clone() {
            if now_t - t < 3.0 {
                egui::TopBottomPanel::bottom("toast").show(ctx, |ui| {
                    ui.add_space(4.0);
                    ui.colored_label(egui::Color32::from_rgb(0x2d, 0x9c, 0x8b), &msg);
                    ui.add_space(4.0);
                });
            } else {
                self.toast = None;
            }
        }

        match self.tab {
            Tab::Clipboard => self.clipboard_view(ctx, now_t),
            Tab::Stash => self.stash_view(ctx, now_t),
        }
    }
}

impl ClipApp {
    fn clipboard_view(&mut self, ctx: &egui::Context, now_t: f64) {
        let items: Vec<HistoryItem> = self.history.lock().map(|v| v.clone()).unwrap_or_default();
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("{} 条", items.len())).weak());
                if ui.button("清空").clicked() {
                    if let Ok(mut v) = self.history.lock() { v.clear(); }
                    self.textures.clear();
                }
                ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("🔍 搜索文本…").desired_width(f32::INFINITY));
            });
            ui.add_space(4.0);

            let q = self.search.trim().to_lowercase();
            let filtered: Vec<&HistoryItem> = items.iter()
                .filter(|it| q.is_empty() || it.text.as_ref().map(|t| t.to_lowercase().contains(&q)).unwrap_or(false))
                .collect();
            if filtered.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| { ui.label("还没有内容。复制文字或图片就会同步到这里。"); });
                return;
            }
            let mut to_copy: Option<HistoryItem> = None;
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                for item in filtered.into_iter().rev() {
                    egui::Frame::none().fill(ui.visuals().faint_bg_color).rounding(8.0).inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let who = if item.from_self { "🖥 本机" } else { "🌐 远端" };
                            ui.label(egui::RichText::new(who).strong().size(12.0));
                            ui.label(egui::RichText::new(rel_time(item.ts_ms)).weak().size(12.0));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let just = self.copied.map(|(k, t)| k == item.ts_ms && now_t - t < 1.2).unwrap_or(false);
                                if ui.button(if just { "已复制 ✓" } else { "复制" }).clicked() {
                                    to_copy = Some(item.clone());
                                }
                            });
                        });
                        ui.add_space(4.0);
                        if let Some(t) = &item.text {
                            let preview: String = t.chars().take(800).collect();
                            ui.add(egui::Label::new(preview).wrap());
                        } else if let Some(img) = &item.image {
                            let tex = self.textures.entry(item.ts_ms).or_insert_with(|| load_texture(ctx, img));
                            let size = tex.size_vec2();
                            let scale = (280.0 / size.x.max(1.0)).min(1.0);
                            ui.image(egui::load::SizedTexture::new(tex.id(), size * scale));
                            ui.label(egui::RichText::new(format!("图片 · {}", human_size(img.len()))).weak());
                        }
                    });
                    ui.add_space(6.0);
                }
            });
            if let Some(item) = to_copy {
                let token = crypto::random_bytes::<16>();
                if let Some(t) = &item.text { self.clipboard.write_text(t, token); }
                else if let Some(img) = &item.image { self.clipboard.write_image(img, token); }
                self.copied = Some((item.ts_ms, now_t));
            }
        });
    }

    fn stash_view(&mut self, ctx: &egui::Context, now_t: f64) {
        let entries: Vec<StashEntry> = self.stash.lock().map(|v| v.clone()).unwrap_or_default();
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("➕ 添加文件").clicked() {
                    if let Some(paths) = rfd::FileDialog::new().pick_files() {
                        self.add_files(paths, ctx);
                    }
                }
                ui.label(egui::RichText::new("（或把文件拖进窗口）").weak());
            });
            ui.add_space(4.0);

            if entries.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.label("收纳箱是空的。添加文件/图片，所有设备都能看到并下载。");
                });
                return;
            }

            let mut to_download: Option<StashEntry> = None;
            let mut to_delete: Option<String> = None;
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                for e in entries.iter().rev() {
                    egui::Frame::none().fill(ui.visuals().faint_bg_color).rounding(8.0).inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let icon = if e.mime.starts_with("image/") { "🖼" } else { "📄" };
                            ui.label(egui::RichText::new(format!("{icon} {}", e.name)).strong());
                            ui.label(egui::RichText::new(format!("· {} · {}", human_size(e.bytes.len()), rel_time(e.ts_ms))).weak().size(12.0));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("🗑 删除").clicked() { to_delete = Some(e.id.clone()); }
                                if ui.button("⬇ 下载").clicked() { to_download = Some(e.clone()); }
                            });
                        });
                        if e.mime.starts_with("image/") {
                            let tex = self.stash_textures.entry(e.id.clone()).or_insert_with(|| load_texture(ctx, &e.bytes));
                            let size = tex.size_vec2();
                            let scale = (200.0 / size.x.max(1.0)).min(1.0);
                            ui.add_space(4.0);
                            ui.image(egui::load::SizedTexture::new(tex.id(), size * scale));
                        }
                    });
                    ui.add_space(6.0);
                }
            });

            if let Some(e) = to_download {
                match save_to_downloads(&e.name, &e.bytes) {
                    Ok(p) => self.toast = Some((format!("已保存到 {p}"), now_t)),
                    Err(err) => self.toast = Some((format!("保存失败：{err}"), now_t)),
                }
            }
            if let Some(id) = to_delete {
                let _ = self.cmd_tx.send(EngineCmd::DelStash { id: id.clone() });
                if let Ok(mut v) = self.stash.lock() { v.retain(|x| x.id != id); }
                self.stash_textures.remove(&id);
            }
        });
    }
}

fn load_texture(ctx: &egui::Context, bytes: &[u8]) -> egui::TextureHandle {
    let color = match image::load_from_memory(bytes) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba)
        }
        Err(_) => egui::ColorImage::new([1, 1], egui::Color32::GRAY),
    };
    ctx.load_texture("img", color, egui::TextureOptions::LINEAR)
}

fn install_cjk_font(ctx: &egui::Context) {
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        "/System/Library/Fonts/Supplemental/Songti.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
            fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "cjk".to_owned());
            fonts.families.entry(egui::FontFamily::Monospace).or_default().push("cjk".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()))
        .init();

    let cfg_path = config::default_path();
    let file = config::load(&cfg_path);
    let engine = build_engine_config(&file);
    let configured = engine.is_some();
    if !configured && !cfg_path.exists() {
        let _ = config::write_template(&cfg_path);
    }
    let cfg_dir = cfg_path.parent().map(|p| p.display().to_string()).unwrap_or_else(|| ".".into());

    let history: History = Arc::new(Mutex::new(Vec::new()));
    let stash: Stash = Arc::new(Mutex::new(Vec::new()));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let clipboard: Arc<dyn Clipboard> = backend();

    if let Some(cfg) = engine {
        let (h, s, cb) = (history.clone(), stash.clone(), clipboard.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("rt");
            rt.block_on(async move {
                if let Err(e) = sync::run(cfg, cb, Some(h), Some(s), Some(cmd_rx)).await {
                    eprintln!("clipsync engine stopped: {e}");
                }
            });
        });
    }

    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 620.0])
            .with_min_inner_size([340.0, 380.0])
            .with_transparent(true)
            .with_title("clipsync"),
        ..Default::default()
    };

    eframe::run_native(
        "clipsync",
        opts,
        Box::new(move |cc| {
            install_cjk_font(&cc.egui_ctx);
            // translucent "glass" visuals so the macOS blur shows through
            let mut v = egui::Visuals::dark();
            v.panel_fill = egui::Color32::from_rgba_unmultiplied(20, 22, 27, 140);
            v.faint_bg_color = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 20);
            v.extreme_bg_color = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 12);
            v.window_fill = egui::Color32::from_rgba_unmultiplied(20, 22, 27, 160);
            cc.egui_ctx.set_visuals(v);
            Ok(Box::new(ClipApp {
                history,
                stash,
                cmd_tx,
                clipboard,
                textures: HashMap::new(),
                stash_textures: HashMap::new(),
                configured,
                cfg_dir,
                tab: Tab::Clipboard,
                tray: None,
                show_id: None,
                quit_id: None,
                search: String::new(),
                copied: None,
                toast: None,
                glass_applied: false,
                always_on_top: false,
            }))
        }),
    )
}

#[cfg(target_os = "macos")]
fn backend() -> Arc<dyn Clipboard> {
    Arc::new(clipsync_daemon::platform::macos::MacosClipboard::new())
}
#[cfg(target_os = "windows")]
fn backend() -> Arc<dyn Clipboard> {
    Arc::new(clipsync_daemon::platform::windows::WindowsClipboard::new())
}
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn backend() -> Arc<dyn Clipboard> {
    Arc::new(clipsync_daemon::platform::mock::MockClipboard::new())
}
