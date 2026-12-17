use crate::config::{
    AppConfig, FileManagerEntry, FrecencyStore, RecentStore, Shortcut, ShortcutKind, ThemeMode,
    UiMetrics, WindowSizeTier,
};
use crate::icons;
use crate::index::{FileIndex, IndexBackend, ResultSource, SearchResult};
use crate::ui::extract_hwnd;
use crate::ui::text_input::{InputChanged, RightAtEnd, TextInput};
use crate::ui::theme::ThemePalette;
use crate::win32_bridge::{self, AppEvent};
use flume::Sender;
use gpui::{
    actions, div, img, point, prelude::*, px, App, Entity, FocusHandle, Focusable, FontWeight,
    HighlightStyle, MouseButton, ObjectFit, Pixels, Point, ScrollHandle, SharedString, StyledText,
    Subscription, Window,
};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

actions!(
    qj_launcher,
    [
        MoveUp,
        MoveDown,
        Confirm,
        ConfirmReveal,
        Dismiss,
        CopyPath,
        TogglePin,
        OpenActionMenu,
        CloseActionMenu,
        QuickSlot1,
        QuickSlot2,
        QuickSlot3,
        QuickSlot4,
        QuickSlot5,
        QuickSlot6,
        QuickSlot7,
        QuickSlot8,
        QuickSlot9,
        MenuDigit1,
        MenuDigit2,
        MenuDigit3,
        MenuDigit4,
        MenuDigit5,
        MenuDigit6,
        MenuDigit7,
        MenuDigit8,
        MenuDigit9,
    ]
);

#[derive(Debug, Clone)]
enum MenuActionKind {
    OpenDefault,
    OpenParentInDefault,
    RevealInExplorer,
    OpenInExplorer,
    RunAsAdmin,
    CopyFullPath,
    CopyParentDir,
    CopyName,
    OpenTerminal,
    TogglePin,
    Properties,
}

#[derive(Debug, Clone)]
struct ActionMenuItem {
    label: String,
    hint: Option<String>,
    kind: MenuActionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Search,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    FileManagers,
    IndexScope,
}

pub struct LauncherView {
    pub hwnd: isize,
    focus_handle: FocusHandle,
    mode: ViewMode,
    settings_tab: SettingsTab,
    input: Entity<TextInput>,
    _input_sub: Subscription,
    _right_sub: Subscription,
    new_name_input: Entity<TextInput>,
    new_target_input: Entity<TextInput>,
    new_fm_name_input: Entity<TextInput>,
    new_fm_exe_input: Entity<TextInput>,
    new_root_input: Entity<TextInput>,
    ntfs_drives: Vec<String>,
    autostart_enabled: bool,
    is_elevated: bool,
    config: Arc<RwLock<AppConfig>>,
    config_mtime: Option<SystemTime>,
    recent: Arc<RwLock<RecentStore>>,
    frecency: Arc<RwLock<FrecencyStore>>,
    index: FileIndex,
    event_tx: Sender<AppEvent>,
    results: Vec<SearchResult>,
    selected: usize,
    results_scroll: ScrollHandle,
    /// 按住结果行并拖动 >= 6px 时触发原生 Windows Shell 拖放的候选状态：(行索引, 按下坐标, 可拖拽本地路径)
    drag_candidate: Option<(usize, Point<Pixels>, String)>,
    /// Listary 风格向右箭头（→）弹出的选中行动作菜单状态
    action_menu_open: bool,
    action_selected: usize,
    action_items: Vec<ActionMenuItem>,
    action_scroll: ScrollHandle,
    toast_msg: Option<String>,
    toast_gen: u64,
    toast_is_scanning: bool,
    trim_gen: u64,
}

impl LauncherView {
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        config_mtime: Option<SystemTime>,
        recent: Arc<RwLock<RecentStore>>,
        frecency: Arc<RwLock<FrecencyStore>>,
        index: FileIndex,
        event_tx: Sender<AppEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hwnd = extract_hwnd(window);
        win32_bridge::register_launcher_hwnd(hwnd);
        win32_bridge::configure_gpui_hwnd(hwnd, false);

        let (palette, metrics) = config
            .read()
            .map(|c| (ThemePalette::resolve(c.theme), c.window_size.metrics()))
            .unwrap_or_else(|_| {
                (
                    ThemePalette::resolve(ThemeMode::System),
                    WindowSizeTier::default().metrics(),
                )
            });
        win32_bridge::set_hwnd_dark_mode(hwnd, palette.is_dark);
        win32_bridge::init_hide_hwnd(hwnd);

        let input = cx.new(|cx| {
            let mut ti =
                TextInput::new("搜索文件、目录或拼音…（支持 *.pdf / dir: / 路径\\）", cx)
                    .with_font_size(metrics.input_font);
            ti.set_colors(palette.text_primary, palette.placeholder, palette.selection_bg, cx);
            ti
        });
        let input_sub = cx.subscribe(&input, |this, _, ev: &InputChanged, cx| {
            this.action_menu_open = false;
            this.action_items.clear();
            this.refresh_results(&ev.0);
            cx.notify();
        });
        let right_sub = cx.subscribe_in(&input, window, |this, _, _: &RightAtEnd, window, cx| {
            this.open_action_menu_for_selected(window, cx);
        });

        let new_name_input = cx.new(|cx| {
            let mut ti = TextInput::new("名称", cx).with_font_size(metrics.settings_input_font);
            ti.set_colors(palette.text_primary, palette.placeholder, palette.selection_bg, cx);
            ti
        });
        let new_target_input = cx.new(|cx| {
            let mut ti = TextInput::new("文件夹路径、软件或网址", cx)
                .with_font_size(metrics.settings_input_font);
            ti.set_colors(palette.text_primary, palette.placeholder, palette.selection_bg, cx);
            ti
        });
        let new_fm_name_input = cx.new(|cx| {
            let mut ti =
                TextInput::new("名称(可留空)", cx).with_font_size(metrics.settings_input_font);
            ti.set_colors(palette.text_primary, palette.placeholder, palette.selection_bg, cx);
            ti
        });
        let new_fm_exe_input = cx.new(|cx| {
            let mut ti = TextInput::new("文件管理器 .exe 路径", cx)
                .with_font_size(metrics.settings_input_font);
            ti.set_colors(palette.text_primary, palette.placeholder, palette.selection_bg, cx);
            ti
        });
        let new_root_input = cx.new(|cx| {
            let mut ti = TextInput::new("输入目录或盘符（如 C:\\），或点「浏览」", cx)
                .with_font_size(metrics.settings_input_font);
            ti.set_colors(palette.text_primary, palette.placeholder, palette.selection_bg, cx);
            ti
        });
        let ntfs_drives = win32_bridge::list_fixed_ntfs_drives();
        let autostart_enabled = win32_bridge::is_autostart_enabled();
        let is_elevated = win32_bridge::is_current_process_elevated();

        let focus_handle = cx.focus_handle();
        let mut this = Self {
            hwnd,
            focus_handle,
            mode: ViewMode::Search,
            settings_tab: SettingsTab::General,
            input,
            _input_sub: input_sub,
            _right_sub: right_sub,
            new_name_input,
            new_target_input,
            new_fm_name_input,
            new_fm_exe_input,
            new_root_input,
            ntfs_drives,
            autostart_enabled,
            is_elevated,
            config,
            config_mtime,
            recent,
            frecency,
            index,
            event_tx,
            results: Vec::new(),
            selected: 0,
            results_scroll: ScrollHandle::new(),
            drag_candidate: None,
            action_menu_open: false,
            action_selected: 0,
            action_items: Vec::new(),
            action_scroll: ScrollHandle::new(),
            toast_msg: None,
            toast_gen: 0,
            toast_is_scanning: false,
            trim_gen: 0,
        };
        this.refresh_results("");
        this.schedule_idle_trim(cx);
        this
    }

    fn current_size_tier(&self) -> WindowSizeTier {
        self.config
            .read()
            .map(|c| c.window_size)
            .unwrap_or_default()
    }

    fn current_metrics(&self) -> UiMetrics {
        self.current_size_tier().metrics()
    }

    fn launcher_logical_size(&self) -> (f32, f32) {
        self.current_size_tier().launcher_size()
    }

    fn current_palette(&self) -> ThemePalette {
        let mode = self
            .config
            .read()
            .map(|c| c.theme)
            .unwrap_or(ThemeMode::System);
        ThemePalette::resolve(mode)
    }

    fn sync_theme_to_inputs_and_dwm(&self, cx: &mut Context<Self>) {
        let p = self.current_palette();
        let m = self.current_metrics();
        win32_bridge::set_hwnd_dark_mode(self.hwnd, p.is_dark);
        self.input.update(cx, |ti, cx| {
            ti.set_colors(p.text_primary, p.placeholder, p.selection_bg, cx);
            ti.set_font_size(m.input_font, cx);
        });
        for entity in [
            &self.new_name_input,
            &self.new_target_input,
            &self.new_fm_name_input,
            &self.new_fm_exe_input,
            &self.new_root_input,
        ] {
            entity.update(cx, |ti, cx| {
                ti.set_colors(p.text_primary, p.placeholder, p.selection_bg, cx);
                ti.set_font_size(m.settings_input_font, cx);
            });
        }
    }

    pub fn reload_config_if_modified(&mut self, cx: &mut Context<Self>) {
        let path = AppConfig::config_path();
        let mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        if mtime != self.config_mtime {
            let (new_cfg, new_mtime) = AppConfig::load_or_create();
            win32_bridge::set_double_ctrl_ms(new_cfg.double_ctrl_ms);
            win32_bridge::sync_auto_switch_config(&new_cfg);
            if let Ok(mut guard) = self.config.write() {
                *guard = new_cfg;
            }
            self.config_mtime = new_mtime;
        }
        self.sync_theme_to_inputs_and_dwm(cx);
    }

    fn save_and_broadcast_config(&mut self, cx: &mut Context<Self>) {
        if let Ok(cfg) = self.config.read() {
            let _ = cfg.save();
            win32_bridge::set_double_ctrl_ms(cfg.double_ctrl_ms);
            win32_bridge::sync_auto_switch_config(&cfg);
        }
        self.config_mtime = std::fs::metadata(AppConfig::config_path())
            .ok()
            .and_then(|m| m.modified().ok());
        self.sync_theme_to_inputs_and_dwm(cx);
        let _ = self.event_tx.send(AppEvent::ThemeOrConfigUpdated);
        let q = self.input.read(cx).text().to_string();
        self.refresh_results(&q);
        cx.notify();
    }

    fn set_scanning_toast(&mut self, msg: String) {
        self.toast_gen = self.toast_gen.wrapping_add(1);
        self.toast_msg = Some(msg);
        self.toast_is_scanning = true;
    }

    fn set_ephemeral_toast(&mut self, msg: String, secs: u64, cx: &mut Context<Self>) {
        self.toast_gen = self.toast_gen.wrapping_add(1);
        let gen = self.toast_gen;
        self.toast_msg = Some(msg);
        self.toast_is_scanning = false;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(secs))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.toast_gen == gen {
                    view.toast_msg = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn on_index_updated(&mut self, cx: &mut Context<Self>) {
        let q = self.input.read(cx).text().to_string();
        self.refresh_results(&q);
        if self.toast_is_scanning {
            let cnt = self.index.count();
            self.set_ephemeral_toast(format!("索引已更新（共 {} 项）", cnt), 3, cx);
        } else {
            cx.notify();
        }
    }

    /// 弹窗隐藏并静置 8 秒后把冷内存页归还给操作系统（再次双击 Ctrl 软缺页 <1ms 恢复，静置内存大幅降低）
    fn schedule_idle_trim(&mut self, cx: &mut Context<Self>) {
        self.trim_gen = self.trim_gen.wrapping_add(1);
        let gen = self.trim_gen;
        let hwnd = self.hwnd;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(8))
                .await;
            let still_idle = this
                .read_with(cx, |v, _| v.trim_gen == gen)
                .unwrap_or(false);
            if still_idle
                && !win32_bridge::is_hwnd_visible(hwnd)
                && win32_bridge::active_dialog_hwnd() == 0
            {
                crate::index::trim_working_set();
            }
        })
        .detach();
    }

    /// 极速弹出路径：main.rs 在进入 update 前已同步 ShowWindow（0 重入、0 异步跳拍），这里直接聚焦输入框并做最小刷新
    pub fn show_popup_already_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trim_gen = self.trim_gen.wrapping_add(1);
        self.mode = ViewMode::Search;
        self.action_menu_open = false;
        self.action_items.clear();
        self.drag_candidate = None;
        self.toast_msg = None;
        self.toast_is_scanning = false;

        if !self.input.read(cx).text().is_empty() {
            self.input.update(cx, |inp, cx| inp.reset(window, cx));
        }
        if self.results.is_empty() {
            self.refresh_results("");
        }

        let input_focus = self.input.read(cx).focus_handle.clone();
        window.focus(&input_focus, cx);
        cx.notify();
    }

    pub fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_settings_with_toast(None, window, cx);
    }

    pub fn show_settings_with_toast(
        &mut self,
        toast: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reload_config_if_modified(cx);
        self.trim_gen = self.trim_gen.wrapping_add(1);
        self.autostart_enabled = win32_bridge::is_autostart_enabled();
        self.is_elevated = win32_bridge::is_current_process_elevated();
        self.mode = ViewMode::Settings;
        self.action_menu_open = false;
        self.action_items.clear();
        self.drag_candidate = None;
        self.toast_msg = toast;
        self.toast_is_scanning = false;

        let scale = window.scale_factor();
        let (lw, lh) = self.launcher_logical_size();
        let w_phys = (lw * scale).round() as i32;
        let h_phys = (lh * scale).round() as i32;
        let hwnd = self.hwnd;
        cx.spawn(async move |this, cx| {
            win32_bridge::show_launcher_on_active_monitor(hwnd, w_phys, h_phys);
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn reset_search_state(&mut self, cx: &mut Context<Self>) {
        self.mode = ViewMode::Search;
        self.action_menu_open = false;
        self.action_items.clear();
        self.drag_candidate = None;
        self.toast_msg = None;
        self.toast_is_scanning = false;
        self.input.update(cx, |inp, cx| inp.clear_silent(cx));
        self.refresh_results("");
        cx.notify();
    }

    pub fn hide_popup(&mut self, cx: &mut Context<Self>) {
        // 先 0ms 隐藏窗口，再趁窗口在后台不可见时清空输入并预热空态默认列表，保证下次双击 Ctrl Frame-0 瞬开！
        win32_bridge::hide_hwnd(self.hwnd);
        self.reset_search_state(cx);
        self.schedule_idle_trim(cx);
    }

    fn begin_native_drag(&mut self, drag_path: String, cx: &mut Context<Self>) {
        let query_text = self.input.read(cx).text().to_string();
        let hwnd = self.hwnd;
        let frec_arc = Arc::clone(&self.frecency);
        self.reset_search_state(cx);

        // 放到 cx.spawn 主线程微任务中执行：既已释放全部 GPUI RefCell 借用，又与 WM_LBUTTONDOWN 同一线程！
        cx.spawn(async move |_, _| {
            if win32_bridge::run_native_file_drag_on_ui_thread(&drag_path, hwnd) {
                if let Ok(mut frec) = frec_arc.write() {
                    frec.record(&query_text, &drag_path);
                }
            }
        })
        .detach();
    }

    pub fn refresh_results(&mut self, query: &str) {
        let cfg = self
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| AppConfig::generate_default());
        let rec = self.recent.read().map(|r| r.clone()).unwrap_or_default();
        let frec_guard = self.frecency.read().ok();
        self.results = self
            .index
            .search_with_frecency(query, &cfg, &rec, frec_guard.as_deref(), false, 50);
        self.selected = 0;
        self.results_scroll.set_offset(point(px(0.), px(0.)));
    }

    fn execute_target(&mut self, target: &str, kind: &ShortcutKind, reveal: bool, cx: &mut Context<Self>) {
        // 先捕获当前输入词（用于 Frecency 习惯学习），再瞬隐弹窗 (<1ms)！
        let query_text = self.input.read(cx).text().to_string();
        self.hide_popup(cx);

        let target_owned = target.to_string();
        let kind_owned = kind.clone();
        let cfg = self
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| AppConfig::generate_default());
        let rec_arc = Arc::clone(&self.recent);
        let frec_arc = Arc::clone(&self.frecency);

        std::thread::spawn(move || {
            if reveal {
                win32_bridge::reveal_in_explorer(&target_owned);
            } else {
                win32_bridge::open_target(&target_owned, &kind_owned, &cfg);
                if kind_owned == ShortcutKind::Folder {
                    if let Ok(mut rec) = rec_arc.write() {
                        rec.record(&target_owned);
                    }
                }
            }
            if let Ok(mut frec) = frec_arc.write() {
                frec.record(&query_text, &target_owned);
            }
        });
    }

    fn execute_index(&mut self, idx: usize, reveal: bool, cx: &mut Context<Self>) {
        let Some(item) = self.results.get(idx).cloned() else {
            return;
        };
        self.execute_target(&item.target, &item.kind, reveal, cx);
    }

    fn set_theme(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.theme = mode;
        }
        self.toast_msg = Some(match mode {
            ThemeMode::Dark => "已切换深色外观".into(),
            ThemeMode::Light => "已切换浅色外观".into(),
            ThemeMode::System => "已切换跟随系统".into(),
        });
        self.save_and_broadcast_config(cx);
    }

    fn set_window_size(&mut self, tier: WindowSizeTier, window: &Window, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.window_size = tier;
        }
        let (lw, lh) = tier.launcher_size();
        let scale = window.scale_factor();
        let w_phys = (lw * scale).round() as i32;
        let h_phys = (lh * scale).round() as i32;
        let hwnd = self.hwnd;
        self.toast_msg = Some(format!(
            "窗口尺寸：{}（{} × {}）",
            tier.label(),
            lw as i32,
            lh as i32
        ));
        self.save_and_broadcast_config(cx);
        cx.spawn(async move |this, cx| {
            win32_bridge::show_launcher_on_active_monitor(hwnd, w_phys, h_phys);
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn set_file_manager(&mut self, fm_id: &str, display_name: &str, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.file_manager = fm_id.to_string();
        }
        self.toast_msg = Some(format!("默认管理器：{}", display_name));
        self.save_and_broadcast_config(cx);
    }

    fn toggle_explorer_auto_switch(&mut self, cx: &mut Context<Self>) {
        let next = if let Ok(mut cfg) = self.config.write() {
            cfg.explorer_auto_switch = !cfg.explorer_auto_switch;
            cfg.explorer_auto_switch
        } else {
            true
        };
        self.toast_msg = Some(if next {
            "资源管理器联动已开启".into()
        } else {
            "资源管理器联动已关闭".into()
        });
        self.save_and_broadcast_config(cx);
    }

    fn toggle_fm_auto_switch(&mut self, idx: usize, cx: &mut Context<Self>) {
        let mut msg = None;
        if let Ok(mut cfg) = self.config.write() {
            if let Some(fm) = cfg.file_managers.get_mut(idx) {
                fm.auto_switch = !fm.auto_switch;
                msg = Some(if fm.auto_switch {
                    format!("{} 自动联动已开启", fm.name)
                } else {
                    format!("{} 自动联动已关闭", fm.name)
                });
            }
        }
        if let Some(m) = msg {
            self.toast_msg = Some(m);
        }
        self.save_and_broadcast_config(cx);
    }

    fn delete_fm_at(&mut self, idx: usize, cx: &mut Context<Self>) {
        let removed_name = if let Ok(mut cfg) = self.config.write() {
            if idx < cfg.file_managers.len() {
                let removed = cfg.file_managers.remove(idx);
                if cfg.file_manager.eq_ignore_ascii_case(&removed.id)
                    || cfg.file_manager.eq_ignore_ascii_case(&removed.name)
                    || cfg.file_manager.eq_ignore_ascii_case(&removed.exe)
                {
                    cfg.file_manager = "explorer".into();
                }
                Some(removed.name)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(name) = removed_name {
            self.toast_msg = Some(format!("已移除管理器：{}", name));
            self.save_and_broadcast_config(cx);
        }
    }

    fn add_fm_from_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_exe = self
            .new_fm_exe_input
            .read(cx)
            .text()
            .trim()
            .trim_matches('"')
            .to_string();
        if raw_exe.is_empty() {
            self.toast_msg = Some("请输入 .exe 路径或点击「浏览」选择".into());
            cx.notify();
            return;
        }
        let custom_name = self.new_fm_name_input.read(cx).text().trim().to_string();
        let mut entry = FileManagerEntry::from_exe_path(
            &raw_exe,
            (!custom_name.is_empty()).then_some(custom_name.as_str()),
        );
        let disp_name = entry.name.clone();
        if let Ok(mut cfg) = self.config.write() {
            if cfg
                .file_managers
                .iter()
                .any(|m| m.exe.eq_ignore_ascii_case(&entry.exe))
            {
                self.toast_msg = Some(format!("{} 已在列表中", disp_name));
                cx.notify();
                return;
            }
            // 确保 id 唯一
            let base_id = entry.id.clone();
            let mut suffix = 2usize;
            while cfg
                .file_managers
                .iter()
                .any(|m| m.id.eq_ignore_ascii_case(&entry.id))
            {
                entry.id = format!("{}_{}", base_id, suffix);
                suffix += 1;
            }
            cfg.file_managers.push(entry);
        }
        self.new_fm_name_input
            .update(cx, |ti, cx| ti.reset(window, cx));
        self.new_fm_exe_input
            .update(cx, |ti, cx| ti.reset(window, cx));
        self.toast_msg = Some(format!("已添加管理器：{}", disp_name));
        self.save_and_broadcast_config(cx);
    }

    fn pick_exe_for_fm_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let (lw, lh) = self.launcher_logical_size();
        let w_phys = (lw * scale).round() as i32;
        let h_phys = (lh * scale).round() as i32;
        let hwnd = self.hwnd;

        win32_bridge::hide_hwnd(hwnd);

        let (tx, rx) = flume::bounded::<Option<String>>(1);
        std::thread::spawn(move || {
            let picked = win32_bridge::pick_exe_dialog();
            let _ = tx.send(picked);
        });

        cx.spawn_in(window, async move |this, cx| {
            let picked = rx.recv_async().await.ok().flatten();
            win32_bridge::show_launcher_on_active_monitor(hwnd, w_phys, h_phys);
            let _ = this.update_in(cx, |view, window, cx| {
                view.mode = ViewMode::Settings;
                view.settings_tab = SettingsTab::FileManagers;
                if let Some(exe) = picked {
                    let guessed = FileManagerEntry::from_exe_path(&exe, None);
                    view.new_fm_exe_input
                        .update(cx, |ti, cx| ti.set_text(exe, window, cx));
                    if view.new_fm_name_input.read(cx).text().trim().is_empty() {
                        view.new_fm_name_input
                            .update(cx, |ti, cx| ti.set_text(guessed.name, window, cx));
                    }
                    view.toast_msg = Some("已填入程序路径，点击「添加」保存".into());
                }
                let f = view.new_fm_name_input.read(cx).focus_handle.clone();
                window.focus(&f, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn set_double_ctrl(&mut self, ms: u64, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.double_ctrl_ms = ms;
        }
        self.toast_msg = Some(format!("双击间隔：{}ms", ms));
        self.save_and_broadcast_config(cx);
    }

    fn toggle_dialog_dock(&mut self, cx: &mut Context<Self>) {
        let next = if let Ok(mut cfg) = self.config.write() {
            cfg.enable_dialog_dock = !cfg.enable_dialog_dock;
            cfg.enable_dialog_dock
        } else {
            true
        };
        self.toast_msg = Some(if next {
            "对话框吸合已开启".into()
        } else {
            "对话框吸合已关闭".into()
        });
        self.save_and_broadcast_config(cx);
    }

    fn toggle_auto_switch(&mut self, cx: &mut Context<Self>) {
        let next = if let Ok(mut cfg) = self.config.write() {
            cfg.enable_auto_switch = !cfg.enable_auto_switch;
            cfg.enable_auto_switch
        } else {
            true
        };
        self.toast_msg = Some(if next {
            "切到已联动文件管理器自动同步目录已开启".into()
        } else {
            "自动同步目录已关闭".into()
        });
        self.save_and_broadcast_config(cx);
    }

    fn toggle_autostart(&mut self, cx: &mut Context<Self>) {
        let cur = win32_bridge::is_autostart_enabled();
        let ok = win32_bridge::set_autostart(!cur);
        if ok {
            self.autostart_enabled = !cur;
            self.toast_msg = Some(if !cur {
                if self.is_elevated {
                    "管理员免 UAC 开机自启已开启".into()
                } else {
                    "开机自启已开启".into()
                }
            } else {
                "开机自启已关闭".into()
            });
        }
        cx.notify();
    }

    /// 一键切换「管理员模式」（兼容 Argus / 任务管理器等高权限窗口双击 Ctrl 呼出与对话框吸合）：
    /// - 关 -> 开：触发 1 次 UAC 提权接管并迁移开机自启为无 UAC 计划任务，打开普通软件自动经 Explorer 降权
    /// - 开 -> 关：0 UAC 删除计划任务、按需还原普通自启，并经 Explorer COM 无缝切回普通权限运行
    fn toggle_admin_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd = self.hwnd;
        let keep_autostart = win32_bridge::is_autostart_enabled();

        if self.is_elevated {
            let _ = win32_bridge::delete_elevated_autostart_task();
            if keep_autostart {
                let _ = win32_bridge::set_hkcu_autostart(true);
            }
            if win32_bridge::relaunch_unelevated_for_takeover() {
                win32_bridge::hide_hwnd(hwnd);
                self.index.flush_snapshot_if_dirty();
                win32_bridge::release_single_instance_mutex();
                let _ = self.event_tx.send(AppEvent::Quit);
            } else {
                // 若 Explorer 桌面壳不可用导致降权重启失败，恢复原状并提示
                if keep_autostart {
                    let _ = win32_bridge::install_elevated_autostart_task();
                }
                self.toast_msg = Some("切回普通模式失败，请手动重启 QuickJump".into());
                cx.notify();
            }
            return;
        }

        // 先隐去置顶设置窗避免遮挡 UAC 对话框，在后台线程发起提权重启
        let scale = window.scale_factor();
        let (lw, lh) = self.launcher_logical_size();
        let w_phys = (lw * scale).round() as i32;
        let h_phys = (lh * scale).round() as i32;
        win32_bridge::hide_hwnd(hwnd);

        let (tx, rx) = flume::bounded::<bool>(1);
        std::thread::spawn(move || {
            let ok = win32_bridge::relaunch_elevated_enable(keep_autostart);
            let _ = tx.send(ok);
        });

        cx.spawn_in(window, async move |this, cx| {
            let accepted = rx.recv_async().await.unwrap_or(false);
            if accepted {
                let _ = this.update(cx, |view, _| {
                    view.index.flush_snapshot_if_dirty();
                    win32_bridge::release_single_instance_mutex();
                    let _ = view.event_tx.send(AppEvent::Quit);
                });
            } else {
                win32_bridge::show_launcher_on_active_monitor(hwnd, w_phys, h_phys);
                let _ = this.update_in(cx, |view, window, cx| {
                    view.mode = ViewMode::Settings;
                    view.toast_msg = Some("已取消管理员提权".into());
                    window.focus(&view.focus_handle, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn add_shortcut_from_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_target = self
            .new_target_input
            .read(cx)
            .text()
            .trim()
            .trim_matches('"')
            .to_string();
        if raw_target.is_empty() {
            self.toast_msg = Some("请输入路径/网址，或点击「浏览」".into());
            cx.notify();
            return;
        }
        let mut raw_name = self.new_name_input.read(cx).text().trim().to_string();
        if raw_name.is_empty() {
            raw_name = Path::new(raw_target.trim_end_matches('\\'))
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| raw_target.clone());
        }

        let resolved_kind = if raw_target.starts_with("http://") || raw_target.starts_with("https://")
        {
            ShortcutKind::Url
        } else if Path::new(&raw_target).is_dir() {
            ShortcutKind::Folder
        } else {
            ShortcutKind::App
        };
        let sc = Shortcut {
            name: raw_name.clone(),
            target: raw_target,
            kind: Some(resolved_kind),
            group: Some("快捷".into()),
            alias: None,
            in_quick_bar: true,
        };
        if let Ok(mut cfg) = self.config.write() {
            cfg.shortcuts.insert(0, sc);
        }
        self.new_name_input.update(cx, |ti, cx| ti.reset(window, cx));
        self.new_target_input
            .update(cx, |ti, cx| ti.reset(window, cx));
        self.toast_msg = Some(format!("已添加：{}", raw_name));
        self.save_and_broadcast_config(cx);
    }

    fn pick_folder_for_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let (lw, lh) = self.launcher_logical_size();
        let w_phys = (lw * scale).round() as i32;
        let h_phys = (lh * scale).round() as i32;
        let hwnd = self.hwnd;

        // 先隐藏置顶的设置窗，避免遮挡「选择文件夹」弹窗；
        // 且绝不在 UI 线程 .join()，让 GPUI 主循环继续运行，底部吸合栏也能正常吸附到该选择框！
        win32_bridge::hide_hwnd(hwnd);

        let (tx, rx) = flume::bounded::<Option<String>>(1);
        std::thread::spawn(move || {
            let picked = win32_bridge::pick_folder_dialog();
            let _ = tx.send(picked);
        });

        cx.spawn_in(window, async move |this, cx| {
            let picked = rx.recv_async().await.ok().flatten();
            // 选择完成/取消后，立刻把设置窗拉回前台并填入目录
            win32_bridge::show_launcher_on_active_monitor(hwnd, w_phys, h_phys);
            let _ = this.update_in(cx, |view, window, cx| {
                view.mode = ViewMode::Settings;
                if let Some(folder) = picked {
                    view.new_target_input
                        .update(cx, |ti, cx| ti.set_text(folder.clone(), window, cx));
                    if view.new_name_input.read(cx).text().trim().is_empty() {
                        let auto_name = Path::new(folder.trim_end_matches('\\'))
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| folder.clone());
                        view.new_name_input
                            .update(cx, |ti, cx| ti.set_text(auto_name, window, cx));
                    }
                    view.toast_msg = Some("已填入目录，点击「添加」保存".into());
                }
                let f = view.new_name_input.read(cx).focus_handle.clone();
                window.focus(&f, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_shortcut_at(&mut self, idx: usize, cx: &mut Context<Self>) {
        let removed_name = if let Ok(mut cfg) = self.config.write() {
            if idx < cfg.shortcuts.len() {
                Some(cfg.shortcuts.remove(idx).name)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(name) = removed_name {
            self.toast_msg = Some(format!("已移除：{}", name));
            self.save_and_broadcast_config(cx);
        }
    }

    fn move_shortcut_top(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.config.write() {
            if idx > 0 && idx < cfg.shortcuts.len() {
                let item = cfg.shortcuts.remove(idx);
                cfg.shortcuts.insert(0, item);
            }
        }
        self.save_and_broadcast_config(cx);
    }

    fn toggle_shortcut_quick_bar(&mut self, idx: usize, cx: &mut Context<Self>) {
        let mut msg = None;
        if let Ok(mut cfg) = self.config.write() {
            if let Some(item) = cfg.shortcuts.get_mut(idx) {
                item.in_quick_bar = !item.in_quick_bar;
                msg = Some(if item.in_quick_bar {
                    format!("已加入底栏：{}", item.name)
                } else {
                    format!("已移出底栏：{}", item.name)
                });
            }
        }
        if let Some(m) = msg {
            self.toast_msg = Some(m);
        }
        self.save_and_broadcast_config(cx);
    }

    fn roots_equal(a: &str, b: &str) -> bool {
        crate::index::normalize_root_display(a)
            .eq_ignore_ascii_case(&crate::index::normalize_root_display(b))
    }

    fn add_index_root_path(&mut self, raw: String, cx: &mut Context<Self>) {
        let norm = crate::index::normalize_root_display(&raw);
        if norm.is_empty() {
            self.toast_msg = Some("请输入目录路径或点击「浏览」".into());
            cx.notify();
            return;
        }
        if !Path::new(&norm).exists() {
            self.toast_msg = Some(format!("目录不存在：{}", norm));
            cx.notify();
            return;
        }
        let mut added = false;
        if let Ok(mut cfg) = self.config.write() {
            if cfg.index_roots.iter().any(|r| Self::roots_equal(r, &norm)) {
                self.toast_msg = Some(format!("已在索引列表中：{}", norm));
                cx.notify();
                return;
            }
            cfg.index_roots.push(norm.clone());
            added = true;
        }
        if added {
            self.set_scanning_toast(format!("已加入索引：{}（正在更新…）", norm));
            self.save_and_broadcast_config(cx);
            let _ = self.event_tx.send(AppEvent::UpdateIndexScope);
        }
    }

    fn toggle_drive_root(&mut self, drive: String, cx: &mut Context<Self>) {
        let mut removed = false;
        if let Ok(mut cfg) = self.config.write() {
            if let Some(pos) = cfg
                .index_roots
                .iter()
                .position(|r| Self::roots_equal(r, &drive))
            {
                cfg.index_roots.remove(pos);
                removed = true;
            } else {
                cfg.index_roots.push(drive.clone());
            }
        }
        self.set_scanning_toast(if removed {
            format!("已取消整盘 {}（正在更新…）", drive)
        } else {
            format!("已加入整盘 {}（正在更新…）", drive)
        });
        self.save_and_broadcast_config(cx);
        let _ = self.event_tx.send(AppEvent::UpdateIndexScope);
    }

    fn delete_index_root_at(&mut self, idx: usize, cx: &mut Context<Self>) {
        let removed = if let Ok(mut cfg) = self.config.write() {
            if idx < cfg.index_roots.len() {
                Some(cfg.index_roots.remove(idx))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(path) = removed {
            self.set_scanning_toast(format!("已移除目录：{}（正在更新…）", path));
            self.save_and_broadcast_config(cx);
            let _ = self.event_tx.send(AppEvent::UpdateIndexScope);
        }
    }

    fn add_index_root_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.new_root_input.read(cx).text().to_string();
        self.add_index_root_path(raw, cx);
        self.new_root_input
            .update(cx, |ti, cx| ti.reset(window, cx));
    }

    fn pick_folder_for_index_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let (lw, lh) = self.launcher_logical_size();
        let w_phys = (lw * scale).round() as i32;
        let h_phys = (lh * scale).round() as i32;
        let hwnd = self.hwnd;

        win32_bridge::hide_hwnd(hwnd);

        let (tx, rx) = flume::bounded::<Option<String>>(1);
        std::thread::spawn(move || {
            let picked = win32_bridge::pick_folder_dialog();
            let _ = tx.send(picked);
        });

        cx.spawn_in(window, async move |this, cx| {
            let picked = rx.recv_async().await.ok().flatten();
            win32_bridge::show_launcher_on_active_monitor(hwnd, w_phys, h_phys);
            let _ = this.update_in(cx, |view, window, cx| {
                view.mode = ViewMode::Settings;
                view.settings_tab = SettingsTab::IndexScope;
                if let Some(folder) = picked {
                    view.add_index_root_path(folder, cx);
                }
                let f = view.new_root_input.read(cx).focus_handle.clone();
                window.focus(&f, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn build_action_items(&self, item: &SearchResult) -> Vec<ActionMenuItem> {
        let mut items = Vec::new();
        let is_pinned = self
            .config
            .read()
            .map(|cfg| {
                let norm = item.target.trim().trim_end_matches('\\').to_lowercase();
                cfg.shortcuts
                    .iter()
                    .any(|s| s.target.trim().trim_end_matches('\\').to_lowercase() == norm)
            })
            .unwrap_or(false);
        let pin_label = if is_pinned {
            "取消快捷方式收藏".to_string()
        } else {
            "固定到自定义快捷方式".to_string()
        };
        let is_default_explorer = self
            .config
            .read()
            .map(|c| c.is_default_explorer())
            .unwrap_or(true);

        if item.source == ResultSource::SystemTool {
            items.push(ActionMenuItem {
                label: "打开系统工具".into(),
                hint: Some("Enter".into()),
                kind: MenuActionKind::OpenDefault,
            });
            items.push(ActionMenuItem {
                label: "以管理员身份运行".into(),
                hint: None,
                kind: MenuActionKind::RunAsAdmin,
            });
            items.push(ActionMenuItem {
                label: "复制命令".into(),
                hint: Some("Ctrl+Shift+C".into()),
                kind: MenuActionKind::CopyFullPath,
            });
            items.push(ActionMenuItem {
                label: pin_label,
                hint: Some("Ctrl+D".into()),
                kind: MenuActionKind::TogglePin,
            });
            return items;
        }

        match item.kind {
            ShortcutKind::Folder => {
                items.push(ActionMenuItem {
                    label: "打开文件夹".into(),
                    hint: Some("Enter".into()),
                    kind: MenuActionKind::OpenDefault,
                });
                if !is_default_explorer {
                    items.push(ActionMenuItem {
                        label: "在资源管理器中打开".into(),
                        hint: None,
                        kind: MenuActionKind::OpenInExplorer,
                    });
                }
                items.push(ActionMenuItem {
                    label: "打开上级目录并定位".into(),
                    hint: Some("Shift+Enter".into()),
                    kind: MenuActionKind::RevealInExplorer,
                });
                items.push(ActionMenuItem {
                    label: "复制完整路径".into(),
                    hint: Some("Ctrl+Shift+C".into()),
                    kind: MenuActionKind::CopyFullPath,
                });
                items.push(ActionMenuItem {
                    label: "复制文件夹名".into(),
                    hint: None,
                    kind: MenuActionKind::CopyName,
                });
                items.push(ActionMenuItem {
                    label: "在此处打开终端".into(),
                    hint: None,
                    kind: MenuActionKind::OpenTerminal,
                });
                items.push(ActionMenuItem {
                    label: pin_label,
                    hint: Some("Ctrl+D".into()),
                    kind: MenuActionKind::TogglePin,
                });
                items.push(ActionMenuItem {
                    label: "属性".into(),
                    hint: None,
                    kind: MenuActionKind::Properties,
                });
            }
            ShortcutKind::Url => {
                items.push(ActionMenuItem {
                    label: "在浏览器中打开".into(),
                    hint: Some("Enter".into()),
                    kind: MenuActionKind::OpenDefault,
                });
                items.push(ActionMenuItem {
                    label: "复制网址".into(),
                    hint: Some("Ctrl+Shift+C".into()),
                    kind: MenuActionKind::CopyFullPath,
                });
                items.push(ActionMenuItem {
                    label: pin_label,
                    hint: Some("Ctrl+D".into()),
                    kind: MenuActionKind::TogglePin,
                });
            }
            ShortcutKind::Cmd => {
                items.push(ActionMenuItem {
                    label: "运行命令".into(),
                    hint: Some("Enter".into()),
                    kind: MenuActionKind::OpenDefault,
                });
                items.push(ActionMenuItem {
                    label: "复制命令".into(),
                    hint: Some("Ctrl+Shift+C".into()),
                    kind: MenuActionKind::CopyFullPath,
                });
                items.push(ActionMenuItem {
                    label: pin_label,
                    hint: Some("Ctrl+D".into()),
                    kind: MenuActionKind::TogglePin,
                });
            }
            ShortcutKind::App => {
                let is_file_item = item.source == ResultSource::IndexedFile;
                items.push(ActionMenuItem {
                    label: if is_file_item {
                        "打开文件".into()
                    } else {
                        "运行程序".into()
                    },
                    hint: Some("Enter".into()),
                    kind: MenuActionKind::OpenDefault,
                });
                if is_default_explorer {
                    items.push(ActionMenuItem {
                        label: "打开所在目录".into(),
                        hint: Some("Shift+Enter".into()),
                        kind: MenuActionKind::RevealInExplorer,
                    });
                } else {
                    items.push(ActionMenuItem {
                        label: "打开所在目录".into(),
                        hint: None,
                        kind: MenuActionKind::OpenParentInDefault,
                    });
                    items.push(ActionMenuItem {
                        label: "在资源管理器中打开".into(),
                        hint: Some("Shift+Enter".into()),
                        kind: MenuActionKind::RevealInExplorer,
                    });
                }
                if !is_file_item {
                    items.push(ActionMenuItem {
                        label: "以管理员身份运行".into(),
                        hint: None,
                        kind: MenuActionKind::RunAsAdmin,
                    });
                }
                items.push(ActionMenuItem {
                    label: "复制完整路径".into(),
                    hint: Some("Ctrl+Shift+C".into()),
                    kind: MenuActionKind::CopyFullPath,
                });
                items.push(ActionMenuItem {
                    label: "复制所在目录路径".into(),
                    hint: None,
                    kind: MenuActionKind::CopyParentDir,
                });
                items.push(ActionMenuItem {
                    label: "复制文件名".into(),
                    hint: None,
                    kind: MenuActionKind::CopyName,
                });
                items.push(ActionMenuItem {
                    label: "在终端中打开所在目录".into(),
                    hint: None,
                    kind: MenuActionKind::OpenTerminal,
                });
                items.push(ActionMenuItem {
                    label: pin_label,
                    hint: Some("Ctrl+D".into()),
                    kind: MenuActionKind::TogglePin,
                });
                items.push(ActionMenuItem {
                    label: "属性".into(),
                    hint: None,
                    kind: MenuActionKind::Properties,
                });
            }
        }
        items
    }

    fn open_action_menu_for_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != ViewMode::Search {
            return;
        }
        let Some(item) = self.results.get(self.selected).cloned() else {
            return;
        };
        self.action_items = self.build_action_items(&item);
        if self.action_items.is_empty() {
            return;
        }
        self.action_menu_open = true;
        self.action_selected = 0;
        self.action_scroll.set_offset(point(px(0.), px(0.)));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn close_action_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.action_menu_open {
            return;
        }
        self.action_menu_open = false;
        self.action_items.clear();
        let input_focus = self.input.read(cx).focus_handle.clone();
        window.focus(&input_focus, cx);
        cx.notify();
    }

    fn execute_menu_action(&mut self, action_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.action_items.get(action_idx).cloned() else {
            return;
        };
        let Some(item) = self.results.get(self.selected).cloned() else {
            self.close_action_menu(window, cx);
            return;
        };

        let target = item.target.clone();
        let parent_dir = Path::new(&target)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| target.clone());

        match action.kind {
            MenuActionKind::OpenDefault => {
                self.execute_target(&target, &item.kind, false, cx);
            }
            MenuActionKind::OpenParentInDefault => {
                self.hide_popup(cx);
                let cfg = self
                    .config
                    .read()
                    .map(|c| c.clone())
                    .unwrap_or_else(|_| AppConfig::generate_default());
                std::thread::spawn(move || {
                    win32_bridge::open_parent_with_default_manager(&target, &cfg)
                });
            }
            MenuActionKind::RevealInExplorer => {
                self.hide_popup(cx);
                std::thread::spawn(move || win32_bridge::reveal_in_explorer(&target));
            }
            MenuActionKind::OpenInExplorer => {
                self.hide_popup(cx);
                std::thread::spawn(move || win32_bridge::open_with_shell(&target));
            }
            MenuActionKind::RunAsAdmin => {
                self.hide_popup(cx);
                std::thread::spawn(move || win32_bridge::run_as_admin(&target));
            }
            MenuActionKind::CopyFullPath => {
                win32_bridge::copy_to_clipboard(&target);
                self.toast_msg = Some(format!("已复制 {}", target));
                self.close_action_menu(window, cx);
            }
            MenuActionKind::CopyParentDir => {
                win32_bridge::copy_to_clipboard(&parent_dir);
                self.toast_msg = Some(format!("已复制目录 {}", parent_dir));
                self.close_action_menu(window, cx);
            }
            MenuActionKind::CopyName => {
                let fname = Path::new(&target)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| item.name.clone());
                win32_bridge::copy_to_clipboard(&fname);
                self.toast_msg = Some(format!("已复制名称 {}", fname));
                self.close_action_menu(window, cx);
            }
            MenuActionKind::OpenTerminal => {
                self.hide_popup(cx);
                std::thread::spawn(move || win32_bridge::open_terminal_in_dir(&target));
            }
            MenuActionKind::TogglePin => {
                self.close_action_menu(window, cx);
                self.toggle_pin(&TogglePin, window, cx);
            }
            MenuActionKind::Properties => {
                self.hide_popup(cx);
                std::thread::spawn(move || win32_bridge::open_properties(&target));
            }
        }
    }

    fn open_action_menu(&mut self, _: &OpenActionMenu, window: &mut Window, cx: &mut Context<Self>) {
        if !self.action_menu_open {
            self.open_action_menu_for_selected(window, cx);
        }
    }

    fn close_action_menu_act(
        &mut self,
        _: &CloseActionMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_action_menu(window, cx);
    }

    fn move_up(&mut self, _: &MoveUp, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != ViewMode::Search {
            return;
        }
        if self.action_menu_open {
            if !self.action_items.is_empty() {
                self.action_selected = if self.action_selected == 0 {
                    self.action_items.len() - 1
                } else {
                    self.action_selected - 1
                };
                self.action_scroll.scroll_to_item(self.action_selected);
                cx.notify();
            }
            return;
        }
        if self.results.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.results.len() - 1;
        } else {
            self.selected -= 1;
        }
        self.results_scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn move_down(&mut self, _: &MoveDown, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != ViewMode::Search {
            return;
        }
        if self.action_menu_open {
            if !self.action_items.is_empty() {
                self.action_selected = (self.action_selected + 1) % self.action_items.len();
                self.action_scroll.scroll_to_item(self.action_selected);
                cx.notify();
            }
            return;
        }
        if self.results.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.results.len();
        self.results_scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == ViewMode::Settings {
            match self.settings_tab {
                SettingsTab::General => self.add_shortcut_from_inputs(window, cx),
                SettingsTab::FileManagers => self.add_fm_from_inputs(window, cx),
                SettingsTab::IndexScope => self.add_index_root_from_input(window, cx),
            }
            return;
        }
        if self.action_menu_open {
            self.execute_menu_action(self.action_selected, window, cx);
            return;
        }
        self.execute_index(self.selected, false, cx);
    }

    fn confirm_reveal(&mut self, _: &ConfirmReveal, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == ViewMode::Search {
            self.execute_index(self.selected, true, cx);
        }
    }

    fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.action_menu_open {
            self.close_action_menu(window, cx);
        } else if self.mode == ViewMode::Settings {
            self.mode = ViewMode::Search;
            let input_focus = self.input.read(cx).focus_handle.clone();
            window.focus(&input_focus, cx);
            cx.notify();
        } else {
            self.hide_popup(cx);
        }
    }

    fn copy_path(&mut self, _: &CopyPath, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != ViewMode::Search {
            return;
        }
        if let Some(item) = self.results.get(self.selected) {
            win32_bridge::copy_to_clipboard(&item.target);
            self.toast_msg = Some(format!("已复制 {}", item.target));
            cx.notify();
        }
    }

    fn toggle_pin(&mut self, _: &TogglePin, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != ViewMode::Search {
            return;
        }
        let Some(item) = self.results.get(self.selected).cloned() else {
            return;
        };
        let is_dir = item.kind == ShortcutKind::Folder || Path::new(&item.target).is_dir();
        let added = if let Ok(mut cfg) = self.config.write() {
            cfg.toggle_shortcut(item.name.clone(), item.target.clone(), is_dir)
        } else {
            false
        };
        self.toast_msg = Some(if added {
            format!("已收藏：{}", item.name)
        } else {
            format!("已取消收藏：{}", item.name)
        });
        self.save_and_broadcast_config(cx);
    }

    fn trigger_quick_slot(&mut self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != ViewMode::Search {
            return;
        }
        if self.action_menu_open {
            if slot < self.action_items.len() {
                self.execute_menu_action(slot, window, cx);
            }
            return;
        }
        if slot < self.results.len() {
            self.execute_index(slot, false, cx);
        }
    }

    fn render_search_body(&mut self, p: ThemePalette, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.current_metrics();
        let current_query = self.input.read(cx).text().to_string();
        let hl_style = HighlightStyle {
            color: Some(p.accent.into()),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        // 可鼠标滚轮与键盘方向键自动跟随滚动的主结果列表（flex_1 + min_w_0，右侧滑出动作菜单时自动让出空间绝不挤出边界）
        let mut list_scroll = div()
            .id("search-results-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.results_scroll)
            .px(px(8.))
            .py(px(6.))
            .gap(px(2.));

        if self.results.is_empty() {
            list_scroll = list_scroll.child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .h(px(180.))
                    .items_center()
                    .justify_center()
                    .text_size(px(m.name_font))
                    .text_color(p.text_muted)
                    .child("无匹配结果"),
            );
        } else {
            for (idx, item) in self.results.iter().enumerate() {
                let is_selected = idx == self.selected;

                let type_label = match item.source {
                    ResultSource::Shortcut => item.group.clone().unwrap_or_else(|| "快捷".into()),
                    ResultSource::SystemTool => "系统".into(),
                    ResultSource::Recent => "最近".into(),
                    ResultSource::IndexedFile => "文件".into(),
                    ResultSource::Indexed => match item.kind {
                        ShortcutKind::Folder => "目录".into(),
                        ShortcutKind::App => "应用".into(),
                        ShortcutKind::Url => "网址".into(),
                        ShortcutKind::Cmd => "命令".into(),
                    },
                };

                let hotkey_hint: Option<String> = if self.action_menu_open {
                    if is_selected {
                        Some("›".into())
                    } else {
                        None
                    }
                } else if is_selected && idx < 9 {
                    Some(format!("Enter · Alt+{}", idx + 1))
                } else if is_selected {
                    Some("Enter".into())
                } else if idx < 9 {
                    Some(format!("Alt+{}", idx + 1))
                } else {
                    None
                };

                let index_label = if idx < 9 {
                    format!("{}", idx + 1)
                } else {
                    "·".into()
                };

                let row_icon = icons::get_icon(&item.target, &item.kind);
                let drag_path = if item.source != ResultSource::SystemTool
                    && matches!(item.kind, ShortcutKind::Folder | ShortcutKind::App)
                {
                    item.target.clone()
                } else {
                    String::new()
                };

                let row = div()
                    .id(("res-row", idx))
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .h(px(m.row_h))
                    .pr(px(12.))
                    .pl(px(0.))
                    .rounded(px(6.))
                    .bg(if is_selected {
                        p.row_selected_bg
                    } else {
                        p.window_bg
                    })
                    .hover(move |s| {
                        s.bg(if is_selected {
                            p.row_selected_bg
                        } else {
                            p.row_hover_bg
                        })
                        .cursor_pointer()
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                            if this.action_menu_open {
                                this.selected = idx;
                                this.drag_candidate = None;
                                this.close_action_menu(window, cx);
                                return;
                            }
                            this.selected = idx;
                            this.drag_candidate = Some((idx, ev.position, drag_path.clone()));
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if let Some((down_idx, _, _)) = this.drag_candidate.take() {
                                if down_idx == idx {
                                    this.execute_index(idx, false, cx);
                                }
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, window, cx| {
                            this.selected = idx;
                            this.drag_candidate = None;
                            this.open_action_menu_for_selected(window, cx);
                        }),
                    )
                    // 左侧 3px 原生 Fluent 选中指示条
                    .child(
                        div()
                            .w(px(3.))
                            .h(px(m.row_bar_h))
                            .rounded(px(2.))
                            .ml(px(4.))
                            .mr(px(8.))
                            .bg(if is_selected { p.accent } else { p.window_bg }),
                    )
                    // 极简弱化序号（无笨重方框）
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(m.idx_w))
                            .mr(px(6.))
                            .text_size(px(m.idx_font))
                            .text_color(if is_selected { p.accent } else { p.text_muted })
                            .child(SharedString::from(index_label)),
                    )
                    // 原生 ICO 图标（随窗口档位等比缩放适配行高）
                    .children(row_icon.map(|ico| {
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .w(px(m.icon_sz))
                            .h(px(m.icon_sz))
                            .mr(px(9.))
                            .child(
                                img(ico)
                                    .w(px(m.icon_sz))
                                    .h(px(m.icon_sz))
                                    .object_fit(ObjectFit::Contain),
                            )
                    }))
                    // 名称（命中字符主题色加粗高亮）+ 路径（随窗口档位同步缩放字号与行高）
                    .child({
                        let hl_ranges =
                            crate::index::compute_match_highlights(&item.name, &current_query);
                        let name_el = if hl_ranges.is_empty() {
                            div()
                                .text_size(px(m.name_font))
                                .line_height(px(m.name_lh))
                                .text_color(p.text_primary)
                                .truncate()
                                .child(SharedString::from(item.name.clone()))
                        } else {
                            let runs = hl_ranges.into_iter().map(|r| (r, hl_style));
                            div()
                                .text_size(px(m.name_font))
                                .line_height(px(m.name_lh))
                                .text_color(p.text_primary)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(StyledText::new(item.name.clone()).with_highlights(runs))
                        };
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .overflow_hidden()
                            .gap(px(1.))
                            .child(name_el)
                            .child(
                                div()
                                    .text_size(px(m.path_font))
                                    .line_height(px(m.path_lh))
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(item.target.clone())),
                            )
                    })
                    // 右侧直接显示当前行快捷键 + 类型字（清晰直观，去 AI 味）
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(8.))
                            .ml(px(12.))
                            .children(hotkey_hint.map(|hk| {
                                div()
                                    .px(px(5.))
                                    .py(px(1.5))
                                    .rounded(px(4.))
                                    .bg(if is_selected { p.btn_bg } else { p.surface_subtle })
                                    .text_size(px(m.badge_font))
                                    .line_height(px(m.badge_lh))
                                    .text_color(if is_selected {
                                        p.accent
                                    } else {
                                        p.text_muted
                                    })
                                    .child(SharedString::from(hk))
                            }))
                            .child(
                                div()
                                    .text_size(px(m.tag_font))
                                    .text_color(if is_selected {
                                        p.text_secondary
                                    } else {
                                        p.text_muted
                                    })
                                    .child(SharedString::from(type_label)),
                            ),
                    );

                list_scroll = list_scroll.child(row);
            }
        }

        // 第一页下方常驻「自定义快捷栏」：仅放用户自己定义或显式固定到底栏的快捷方式（绝不堆默认文件夹/文件）
        let shortcuts_snapshot: Vec<Shortcut> = self
            .config
            .read()
            .map(|c| {
                c.shortcuts
                    .iter()
                    .filter(|s| s.in_quick_bar)
                    .take(9)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut quick_strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .flex_1()
            .overflow_hidden();

        if shortcuts_snapshot.is_empty() {
            quick_strip = quick_strip.child(
                div()
                    .text_size(px(m.tag_font))
                    .text_color(p.text_muted)
                    .child("暂无自定义快捷方式，点右侧 + 添加（或在设置中点「底栏」固定）"),
            );
        } else {
            for (si, sc) in shortcuts_snapshot.into_iter().enumerate() {
                let target = sc.target.clone();
                let kind = sc.resolved_kind();
                let num_str = format!("{}", si + 1);
                let chip_icon = icons::get_icon(&target, &kind);
                quick_strip = quick_strip.child(
                    div()
                        .id(("bottom-sc", si))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .px(px(8.))
                        .py(px(3.5))
                        .rounded(px(5.))
                        .bg(p.btn_bg)
                        .text_size(px(m.chip_font))
                        .line_height(px(m.chip_lh))
                        .text_color(p.text_primary)
                        .hover(move |s| s.bg(p.btn_hover).cursor_pointer())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.execute_target(&target, &kind, false, cx);
                            }),
                        )
                        .child(
                            div()
                                .text_size(px(m.badge_font))
                                .text_color(p.accent)
                                .child(SharedString::from(num_str)),
                        )
                        .children(chip_icon.map(|ico| {
                            img(ico)
                                .w(px(m.chip_icon_sz))
                                .h(px(m.chip_icon_sz))
                                .flex_shrink_0()
                                .object_fit(ObjectFit::Contain)
                        }))
                        .child(SharedString::from(sc.name)),
                );
            }
        }

        // 主体区：左侧结果列表 + 若按 → 展开则右侧滑出 Listary 风格选中行动作菜单
        let mut middle_area = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(list_scroll);

        if self.action_menu_open && !self.action_items.is_empty() {
            let sel_item_opt = self.results.get(self.selected).cloned();
            let mut menu_list = div()
                .id("action-menu-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .track_scroll(&self.action_scroll)
                .px(px(6.))
                .py(px(6.))
                .gap(px(2.));

            for (aidx, act) in self.action_items.iter().enumerate() {
                let is_asel = aidx == self.action_selected;
                let num_txt = if aidx < 9 {
                    format!("{}", aidx + 1)
                } else {
                    "·".into()
                };
                menu_list = menu_list.child(
                    div()
                        .id(("act-row", aidx))
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .justify_between()
                        .h(px(m.menu_row_h))
                        .pr(px(8.))
                        .rounded(px(5.))
                        .bg(if is_asel {
                            p.row_selected_bg
                        } else {
                            p.surface_subtle
                        })
                        .hover(move |s| {
                            s.bg(if is_asel {
                                p.row_selected_bg
                            } else {
                                p.row_hover_bg
                            })
                            .cursor_pointer()
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                this.action_selected = aidx;
                                this.execute_menu_action(aidx, window, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_1()
                                .overflow_hidden()
                                .items_center()
                                .child(
                                    div()
                                        .w(px(3.))
                                        .h(px((m.menu_row_h * 0.5).round()))
                                        .rounded(px(2.))
                                        .ml(px(3.))
                                        .mr(px(6.))
                                        .bg(if is_asel { p.accent } else { p.surface_subtle }),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(16.))
                                        .mr(px(5.))
                                        .text_size(px(m.badge_font))
                                        .text_color(if is_asel { p.accent } else { p.text_muted })
                                        .child(SharedString::from(num_txt)),
                                )
                                .child(
                                    div()
                                        .text_size(px(m.menu_font))
                                        .line_height(px(m.menu_lh))
                                        .text_color(p.text_primary)
                                        .truncate()
                                        .child(SharedString::from(act.label.clone())),
                                ),
                        )
                        .children(act.hint.clone().map(|h| {
                            div()
                                .flex_shrink_0()
                                .ml(px(6.))
                                .text_size(px(m.menu_hint_font))
                                .text_color(if is_asel { p.accent } else { p.text_muted })
                                .child(SharedString::from(h))
                        })),
                );
            }

            let menu_header = div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .h(px(m.menu_header_h))
                .px(px(10.))
                .border_b_1()
                .border_color(p.divider)
                .bg(p.window_bg)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .overflow_hidden()
                        .items_center()
                        .gap(px(6.))
                        .children(sel_item_opt.as_ref().and_then(|it| {
                            icons::get_icon(&it.target, &it.kind).map(|ico| {
                                img(ico)
                                    .w(px(m.chip_icon_sz))
                                    .h(px(m.chip_icon_sz))
                                    .flex_shrink_0()
                                    .object_fit(ObjectFit::Contain)
                            })
                        }))
                        .child(
                            div()
                                .text_size(px(m.chip_font))
                                .text_color(p.text_primary)
                                .truncate()
                                .child(SharedString::from(
                                    sel_item_opt
                                        .as_ref()
                                        .map(|it| it.name.clone())
                                        .unwrap_or_else(|| "操作".into()),
                                )),
                        ),
                )
                .child(
                    div()
                        .id("act-menu-back")
                        .flex_shrink_0()
                        .ml(px(6.))
                        .px(px(5.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .text_size(px(m.badge_font))
                        .text_color(p.text_muted)
                        .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.close_action_menu(window, cx);
                            }),
                        )
                        .child("← 返回"),
                );

            let menu_panel = div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .w(px(m.menu_w))
                .h_full()
                .bg(p.surface_subtle)
                .border_l_1()
                .border_color(p.divider)
                .child(menu_header)
                .child(menu_list);

            middle_area = middle_area.child(menu_panel);
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(middle_area)
            // 第一页下方固定快捷方式区
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(14.))
                    .py(px(8.))
                    .bg(p.surface_subtle)
                    .border_t_1()
                    .border_color(p.divider)
                    .child(
                        div()
                            .text_size(px(m.tag_font))
                            .text_color(p.text_muted)
                            .child("快捷"),
                    )
                    .child(quick_strip)
                    .child(
                        div()
                            .id("bottom-add-sc")
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(5.))
                            .bg(p.btn_bg)
                            .text_size(px(m.btn_font))
                            .text_color(p.text_secondary)
                            .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.mode = ViewMode::Settings;
                                    this.settings_tab = SettingsTab::General;
                                    this.toast_msg = None;
                                    let f = this.new_name_input.read(cx).focus_handle.clone();
                                    window.focus(&f, cx);
                                    cx.notify();
                                }),
                            )
                            .child("+"),
                    ),
            )
    }

    fn render_file_managers_tab(&mut self, p: ThemePalette, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.current_metrics();
        let cfg = self
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| AppConfig::generate_default());
        let is_exp_default = cfg.is_default_explorer();
        let active_id = cfg.active_file_manager().map(|fm| fm.id.clone());

        let mut list_inner = div().flex().flex_col().w_full();

        // 第 0 行：系统内置 Windows 资源管理器（不可删，可设为默认 / 独立开关自动联动）
        list_inner = list_inner.child(
            div()
                .id("fm-row-explorer")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(10.))
                .py(px(8.))
                .border_b_1()
                .border_color(p.divider)
                .hover(move |s| s.bg(p.row_hover_bg))
                .children(
                    icons::get_icon(r"C:\Windows\explorer.exe", &ShortcutKind::App).map(|ico| {
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .w(px(m.dock_icon_sz + 2.0))
                            .h(px(m.dock_icon_sz + 2.0))
                            .mr(px(9.))
                            .child(
                                img(ico)
                                    .w(px(m.dock_icon_sz))
                                    .h(px(m.dock_icon_sz))
                                    .object_fit(ObjectFit::Contain),
                            )
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .overflow_hidden()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(m.settings_title_font))
                                .line_height(px(m.settings_title_lh))
                                .text_color(p.text_primary)
                                .truncate()
                                .child("Windows 资源管理器"),
                        )
                        .child(
                            div()
                                .text_size(px(m.settings_sub_font))
                                .line_height(px(m.settings_sub_lh))
                                .text_color(p.text_muted)
                                .truncate()
                                .child("系统内置 · explorer.exe"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(5.))
                        .ml(px(10.))
                        .child(
                            div()
                                .id("fm-def-explorer")
                                .px(px(8.))
                                .py(px(3.5))
                                .rounded(px(4.))
                                .bg(if is_exp_default {
                                    p.accent_soft_bg
                                } else {
                                    p.btn_bg
                                })
                                .text_size(px(m.settings_sub_font))
                                .text_color(if is_exp_default {
                                    p.accent_soft_fg
                                } else {
                                    p.text_secondary
                                })
                                .hover(move |s| s.opacity(0.88).cursor_pointer())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.set_file_manager("explorer", "Explorer", cx);
                                    }),
                                )
                                .child(if is_exp_default { "默认 ✓" } else { "设为默认" }),
                        )
                        .child(
                            div()
                                .id("fm-sync-explorer")
                                .px(px(8.))
                                .py(px(3.5))
                                .rounded(px(4.))
                                .bg(if cfg.explorer_auto_switch {
                                    p.row_selected_bg
                                } else {
                                    p.window_bg
                                })
                                .text_size(px(m.settings_sub_font))
                                .text_color(if cfg.explorer_auto_switch {
                                    p.accent
                                } else {
                                    p.text_muted
                                })
                                .hover(move |s| {
                                    s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer()
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.toggle_explorer_auto_switch(cx);
                                    }),
                                )
                                .child(if cfg.explorer_auto_switch {
                                    "联动 ✓"
                                } else {
                                    "联动"
                                }),
                        ),
                ),
        );

        // 自定义/自动检测到的第三方文件管理器列表
        for (idx, fm) in cfg.file_managers.iter().enumerate() {
            let is_def = active_id
                .as_deref()
                .map(|aid| aid.eq_ignore_ascii_case(&fm.id))
                .unwrap_or(false);
            let fm_id = fm.id.clone();
            let fm_name = fm.name.clone();
            let sync_on = fm.auto_switch;

            list_inner = list_inner.child(
                div()
                    .id(("fm-row", idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(10.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(p.divider)
                    .hover(move |s| s.bg(p.row_hover_bg))
                    .children(icons::get_icon(&fm.exe, &ShortcutKind::App).map(|ico| {
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .w(px(m.dock_icon_sz + 2.0))
                            .h(px(m.dock_icon_sz + 2.0))
                            .mr(px(9.))
                            .child(
                                img(ico)
                                    .w(px(m.dock_icon_sz))
                                    .h(px(m.dock_icon_sz))
                                    .object_fit(ObjectFit::Contain),
                            )
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .overflow_hidden()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(m.settings_title_font))
                                    .line_height(px(m.settings_title_lh))
                                    .text_color(p.text_primary)
                                    .truncate()
                                    .child(SharedString::from(fm.name.clone())),
                            )
                            .child(
                                div()
                                    .text_size(px(m.settings_sub_font))
                                    .line_height(px(m.settings_sub_lh))
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(fm.exe.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(5.))
                            .ml(px(10.))
                            .child(
                                div()
                                    .id(("fm-def", idx))
                                    .px(px(8.))
                                    .py(px(3.5))
                                    .rounded(px(4.))
                                    .bg(if is_def { p.accent_soft_bg } else { p.btn_bg })
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(if is_def {
                                        p.accent_soft_fg
                                    } else {
                                        p.text_secondary
                                    })
                                    .hover(move |s| s.opacity(0.88).cursor_pointer())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.set_file_manager(&fm_id, &fm_name, cx);
                                        }),
                                    )
                                    .child(if is_def { "默认 ✓" } else { "设为默认" }),
                            )
                            .child(
                                div()
                                    .id(("fm-sync", idx))
                                    .px(px(8.))
                                    .py(px(3.5))
                                    .rounded(px(4.))
                                    .bg(if sync_on {
                                        p.row_selected_bg
                                    } else {
                                        p.window_bg
                                    })
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(if sync_on { p.accent } else { p.text_muted })
                                    .hover(move |s| {
                                        s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer()
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.toggle_fm_auto_switch(idx, cx);
                                        }),
                                    )
                                    .child(if sync_on { "联动 ✓" } else { "联动" }),
                            )
                            .child(
                                div()
                                    .id(("fm-del", idx))
                                    .px(px(7.))
                                    .py(px(3.5))
                                    .rounded(px(4.))
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(p.danger_text)
                                    .hover(move |s| s.bg(p.danger_hover_bg).cursor_pointer())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.delete_fm_at(idx, cx);
                                        }),
                                    )
                                    .child("删除"),
                            ),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px(px(16.))
            .py(px(12.))
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(m.settings_sub_font))
                    .line_height(px(m.settings_sub_lh))
                    .text_color(p.text_muted)
                    .child("「默认」用于打开目录与动作菜单；「联动」用于在文件对话框开启时自动后台同步目录并收入吸合栏"),
            )
            .child(
                div()
                    .id("settings-fms-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(p.divider)
                    .bg(p.window_bg)
                    .child(list_inner),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .w(px(128.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .bg(p.input_bg)
                            .border_1()
                            .border_color(p.input_border)
                            .child(self.new_fm_name_input.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .bg(p.input_bg)
                            .border_1()
                            .border_color(p.input_border)
                            .child(self.new_fm_exe_input.clone()),
                    )
                    .child(
                        div()
                            .id("pick-fm-exe-btn")
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(p.btn_bg)
                            .text_size(px(m.btn_font))
                            .text_color(p.btn_text)
                            .hover(move |s| s.bg(p.btn_hover).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.pick_exe_for_fm_input(window, cx);
                                }),
                            )
                            .child("浏览"),
                    )
                    .child(
                        div()
                            .id("add-fm-btn")
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(p.accent)
                            .text_size(px(m.btn_font))
                            .text_color(p.accent_text)
                            .hover(move |s| s.bg(p.accent_hover).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.add_fm_from_inputs(window, cx);
                                }),
                            )
                            .child("添加"),
                    ),
            )
    }

    fn render_index_scope_tab(&mut self, p: ThemePalette, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.current_metrics();
        let cfg = self
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| AppConfig::generate_default());
        let is_mft = self.index.backend() == IndexBackend::NtfsMft;
        let idx_count = self.index.count();
        let is_updating = self.index.is_scanning() || self.toast_is_scanning;

        // 一键整盘勾选条
        let mut drive_strip = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.));
        for (di, drv) in self.ntfs_drives.iter().enumerate() {
            let selected = cfg
                .index_roots
                .iter()
                .any(|r| Self::roots_equal(r, drv));
            let drv_clone = drv.clone();
            let label = if selected {
                format!("{} ✓", drv)
            } else {
                format!("+ {}", drv)
            };
            drive_strip = drive_strip.child(
                div()
                    .id(("drv-pill", di))
                    .px(px(8.))
                    .py(px(3.5))
                    .rounded(px(5.))
                    .bg(if selected { p.accent_soft_bg } else { p.btn_bg })
                    .text_size(px(m.settings_sub_font))
                    .text_color(if selected {
                        p.accent_soft_fg
                    } else {
                        p.text_secondary
                    })
                    .hover(move |s| s.opacity(0.88).cursor_pointer())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_drive_root(drv_clone.clone(), cx);
                        }),
                    )
                    .child(SharedString::from(label)),
            );
        }

        // 自定义索引目录列表
        let mut list_inner = div().flex().flex_col().w_full();
        if cfg.index_roots.is_empty() {
            list_inner = list_inner.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(120.))
                    .text_size(px(m.btn_font))
                    .text_color(p.text_muted)
                    .child("未单独指定目录（默认索引全部固定 NTFS 分区）"),
            );
        } else {
            for (idx, root_path) in cfg.index_roots.iter().enumerate() {
                let norm = crate::index::normalize_root_display(root_path);
                let is_whole_drive = norm.len() == 3 && norm.ends_with(":\\");
                let num_str = format!("{}", idx + 1);

                list_inner = list_inner.child(
                    div()
                        .id(("idx-root-row", idx))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(10.))
                        .py(px(7.5))
                        .border_b_1()
                        .border_color(p.divider)
                        .hover(move |s| s.bg(p.row_hover_bg))
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .w(px(20.))
                                .mr(px(6.))
                                .text_size(px(m.settings_sub_font))
                                .text_color(p.text_muted)
                                .child(SharedString::from(num_str)),
                        )
                        .children(icons::get_icon(&norm, &ShortcutKind::Folder).map(|ico| {
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .w(px(m.dock_icon_sz))
                                .h(px(m.dock_icon_sz))
                                .mr(px(8.))
                                .child(
                                    img(ico)
                                        .w(px(m.dock_icon_sz))
                                        .h(px(m.dock_icon_sz))
                                        .object_fit(ObjectFit::Contain),
                                )
                        }))
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_size(px(m.settings_title_font))
                                .line_height(px(m.settings_title_lh))
                                .text_color(p.text_primary)
                                .truncate()
                                .child(SharedString::from(norm)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(6.))
                                .ml(px(10.))
                                .children(is_whole_drive.then(|| {
                                    div()
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .bg(p.surface_subtle)
                                        .text_size(px(m.badge_font))
                                        .text_color(p.accent)
                                        .child("整盘")
                                }))
                                .child(
                                    div()
                                        .id(("idx-root-del", idx))
                                        .px(px(7.))
                                        .py(px(3.))
                                        .rounded(px(4.))
                                        .text_size(px(m.settings_sub_font))
                                        .text_color(p.danger_text)
                                        .hover(move |s| s.bg(p.danger_hover_bg).cursor_pointer())
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.delete_index_root_at(idx, cx);
                                            }),
                                        )
                                        .child("删除"),
                                ),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px(px(16.))
            .py(px(12.))
            .gap(px(10.))
            // 顶部引擎状态与快捷盘符栏
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(m.btn_font))
                                    .text_color(if is_mft { p.accent } else { p.text_secondary })
                                    .child(SharedString::from(if is_updating {
                                        format!("正在更新索引…（当前已收录 {} 项）", idx_count)
                                    } else if is_mft {
                                        format!(
                                            "NTFS MFT 实时索引 · 已收录 {} 项（不限深度，全量保留）",
                                            idx_count
                                        )
                                    } else {
                                        format!(
                                            "免权限扫描模式 · 已收录 {} 项（可运行 安装MFT服务.bat 提速）",
                                            idx_count
                                        )
                                    })),
                            )
                            .child(
                                div()
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(p.text_muted)
                                    .child("增删单盘目录仅重扫变动盘（未改盘免重扫），下次启动秒级续传"),
                            ),
                    )
                    .child(drive_strip),
            )
            // 中间滚动列表
            .child(
                div()
                    .id("settings-roots-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(p.divider)
                    .bg(p.window_bg)
                    .child(list_inner),
            )
            // 底部新增目录栏
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .bg(p.input_bg)
                            .border_1()
                            .border_color(p.input_border)
                            .child(self.new_root_input.clone()),
                    )
                    .child(
                        div()
                            .id("pick-root-dir-btn")
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(p.btn_bg)
                            .text_size(px(m.btn_font))
                            .text_color(p.btn_text)
                            .hover(move |s| s.bg(p.btn_hover).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.pick_folder_for_index_root(window, cx);
                                }),
                            )
                            .child("浏览"),
                    )
                    .child(
                        div()
                            .id("add-root-dir-btn")
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(p.accent)
                            .text_size(px(m.btn_font))
                            .text_color(p.accent_text)
                            .hover(move |s| s.bg(p.accent_hover).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.add_index_root_from_input(window, cx);
                                }),
                            )
                            .child("添加"),
                    ),
            )
    }

    fn render_settings_body(&mut self, p: ThemePalette, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.current_metrics();
        let cfg = self
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| AppConfig::generate_default());
        let autostart_on = self.autostart_enabled;
        let admin_on = self.is_elevated;

        let seg_btn = |id: &'static str, active: bool, label: &'static str| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(4.))
                .rounded(px(5.))
                .bg(if active { p.seg_active_bg } else { p.seg_track_bg })
                .text_size(px(m.btn_font))
                .text_color(if active { p.seg_active_fg } else { p.text_secondary })
                .hover(move |s| {
                    s.bg(if active { p.seg_active_bg } else { p.btn_hover })
                        .cursor_pointer()
                })
                .child(label)
        };

        let toggle_pill = |id: &'static str, active: bool, label: &'static str| {
            div()
                .id(id)
                .px(px(9.))
                .py(px(5.))
                .rounded(px(6.))
                .bg(if active { p.accent_soft_bg } else { p.btn_bg })
                .text_size(px(m.btn_font))
                .text_color(if active { p.accent_soft_fg } else { p.text_secondary })
                .hover(move |s| s.opacity(0.88).cursor_pointer())
                .child(label)
        };

        let default_fm_label = cfg.active_file_manager_label();

        // 下拉滚动列表展示全部自定义快捷方式（带清晰序号，彻底取消分页）
        let mut sc_inner = div().flex().flex_col().w_full();
        for (idx, sc) in cfg.shortcuts.iter().enumerate() {
            let num_str = format!("{}", idx + 1);
            sc_inner = sc_inner.child(
                div()
                    .id(("sc-item", idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(10.))
                    .py(px(7.))
                    .border_b_1()
                    .border_color(p.divider)
                    .hover(move |s| s.bg(p.row_hover_bg))
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .w(px(20.))
                            .mr(px(6.))
                            .text_size(px(m.settings_sub_font))
                            .text_color(if idx < 9 { p.accent } else { p.text_muted })
                            .child(SharedString::from(num_str)),
                    )
                    .children(icons::get_icon(&sc.target, &sc.resolved_kind()).map(|ico| {
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .w(px(m.dock_icon_sz))
                            .h(px(m.dock_icon_sz))
                            .mr(px(8.))
                            .child(
                                img(ico)
                                    .w(px(m.dock_icon_sz))
                                    .h(px(m.dock_icon_sz))
                                    .object_fit(ObjectFit::Contain),
                            )
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .overflow_hidden()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(m.settings_title_font))
                                    .line_height(px(m.settings_title_lh))
                                    .text_color(p.text_primary)
                                    .truncate()
                                    .child(SharedString::from(sc.name.clone())),
                            )
                            .child(
                                div()
                                    .text_size(px(m.settings_sub_font))
                                    .line_height(px(m.settings_sub_lh))
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(sc.target.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .ml(px(10.))
                            .child(
                                div()
                                    .id(("sc-bar", idx))
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .bg(if sc.in_quick_bar { p.row_selected_bg } else { p.window_bg })
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(if sc.in_quick_bar { p.accent } else { p.text_muted })
                                    .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.toggle_shortcut_quick_bar(idx, cx);
                                        }),
                                    )
                                    .child(if sc.in_quick_bar { "底栏 ✓" } else { "底栏" }),
                            )
                            .child(
                                div()
                                    .id(("sc-top", idx))
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(p.text_secondary)
                                    .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.move_shortcut_top(idx, cx);
                                        }),
                                    )
                                    .child("置顶"),
                            )
                            .child(
                                div()
                                    .id(("sc-del", idx))
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .text_size(px(m.settings_sub_font))
                                    .text_color(p.danger_text)
                                    .hover(move |s| s.bg(p.danger_hover_bg).cursor_pointer())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.delete_shortcut_at(idx, cx);
                                        }),
                                    )
                                    .child("删除"),
                            ),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px(px(16.))
            .py(px(12.))
            .gap(px(10.))
            // 顶部紧凑两行常规设置（分段控件）
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(m.btn_font))
                                    .text_color(p.text_secondary)
                                    .child("外观"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.seg_track_bg)
                                    .child(
                                        seg_btn("theme-dark", cfg.theme == ThemeMode::Dark, "深色")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.set_theme(ThemeMode::Dark, cx);
                                                }),
                                            ),
                                    )
                                    .child(
                                        seg_btn("theme-light", cfg.theme == ThemeMode::Light, "浅色")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.set_theme(ThemeMode::Light, cx);
                                                }),
                                            ),
                                    )
                                    .child(
                                        seg_btn(
                                            "theme-sys",
                                            cfg.theme == ThemeMode::System,
                                            "跟随系统",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_theme(ThemeMode::System, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(m.btn_font))
                                    .text_color(p.text_secondary)
                                    .child("尺寸"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.seg_track_bg)
                                    .child(
                                        seg_btn(
                                            "size-compact",
                                            cfg.window_size == WindowSizeTier::Compact,
                                            "紧凑",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.set_window_size(
                                                    WindowSizeTier::Compact,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .child(
                                        seg_btn(
                                            "size-standard",
                                            cfg.window_size == WindowSizeTier::Standard,
                                            "标准",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.set_window_size(
                                                    WindowSizeTier::Standard,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .child(
                                        seg_btn(
                                            "size-large",
                                            cfg.window_size == WindowSizeTier::Large,
                                            "宽大",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.set_window_size(
                                                    WindowSizeTier::Large,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(m.btn_font))
                                    .text_color(p.text_secondary)
                                    .child("打开器"),
                            )
                            .child(
                                div()
                                    .id("jump-fm-tab-btn")
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(6.))
                                    .bg(p.btn_bg)
                                    .text_size(px(m.btn_font))
                                    .text_color(p.text_primary)
                                    .hover(move |s| s.bg(p.btn_hover).cursor_pointer())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.settings_tab = SettingsTab::FileManagers;
                                            this.toast_msg = None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(SharedString::from(format!("{} ▸", default_fm_label))),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb(px(10.))
                    .border_b_1()
                    .border_color(p.divider)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                toggle_pill(
                                    "toggle-dock",
                                    cfg.enable_dialog_dock,
                                    if cfg.enable_dialog_dock {
                                        "对话框吸合 · 开"
                                    } else {
                                        "对话框吸合 · 关"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.toggle_dialog_dock(cx)),
                                ),
                            )
                            .child(
                                toggle_pill(
                                    "toggle-auto-switch",
                                    cfg.enable_auto_switch,
                                    if cfg.enable_auto_switch {
                                        "自动联动 · 开"
                                    } else {
                                        "自动联动 · 关"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.toggle_auto_switch(cx)),
                                ),
                            )
                            .child(
                                toggle_pill(
                                    "toggle-auto",
                                    autostart_on,
                                    if autostart_on {
                                        "开机自启 · 开"
                                    } else {
                                        "开机自启 · 关"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.toggle_autostart(cx)),
                                ),
                            )
                            .child(
                                toggle_pill(
                                    "toggle-admin",
                                    admin_on,
                                    if admin_on {
                                        "管理员 · 开"
                                    } else {
                                        "管理员 · 关"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.toggle_admin_mode(window, cx);
                                    }),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(m.btn_font))
                                    .text_color(p.text_secondary)
                                    .child("双击节奏"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.seg_track_bg)
                                    .child(
                                        seg_btn("spd-fast", cfg.double_ctrl_ms <= 290, "快")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.set_double_ctrl(280, cx);
                                                }),
                                            ),
                                    )
                                    .child(
                                        seg_btn(
                                            "spd-std",
                                            cfg.double_ctrl_ms > 290 && cfg.double_ctrl_ms <= 420,
                                            "标准",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_double_ctrl(360, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        seg_btn("spd-slow", cfg.double_ctrl_ms > 420, "宽松")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.set_double_ctrl(500, cx);
                                                }),
                                            ),
                                    ),
                            ),
                    ),
            )
            // 自定义快捷方式：鼠标滚轮下拉滚动列表（无分页按钮）
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(m.btn_font))
                                    .text_color(p.text_secondary)
                                    .child(SharedString::from(format!(
                                        "自定义快捷方式（{}）",
                                        cfg.shortcuts.len()
                                    ))),
                            )
                            .child(
                                div()
                                    .text_size(px(m.footer_font))
                                    .text_color(p.text_muted)
                                    .child("滚轮上下滚动"),
                            ),
                    )
                    .child(
                        div()
                            .id("settings-shortcuts-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(p.divider)
                            .bg(p.window_bg)
                            .child(sc_inner),
                    ),
            )
            // 底部新增快捷方式表单
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .w(px(128.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .bg(p.input_bg)
                            .border_1()
                            .border_color(p.input_border)
                            .child(self.new_name_input.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .bg(p.input_bg)
                            .border_1()
                            .border_color(p.input_border)
                            .child(self.new_target_input.clone()),
                    )
                    .child(
                        div()
                            .id("pick-folder-btn")
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(p.btn_bg)
                            .text_size(px(m.btn_font))
                            .text_color(p.btn_text)
                            .hover(move |s| s.bg(p.btn_hover).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.pick_folder_for_input(window, cx);
                                }),
                            )
                            .child("浏览"),
                    )
                    .child(
                        div()
                            .id("add-sc-btn")
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(p.accent)
                            .text_size(px(m.btn_font))
                            .text_color(p.accent_text)
                            .hover(move |s| s.bg(p.accent_hover).cursor_pointer())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.add_shortcut_from_inputs(window, cx);
                                }),
                            )
                            .child("添加"),
                    ),
            )
    }
}

impl Focusable for LauncherView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

macro_rules! impl_launcher_digit_handlers {
    ($method:ident; $($fn_name:ident => $act:ident : $idx:expr),* $(,)?) => {
        impl LauncherView {
            $(
                fn $fn_name(&mut self, _: &$act, w: &mut Window, cx: &mut Context<Self>) {
                    self.$method($idx, w, cx);
                }
            )*
        }
    };
}

impl_launcher_digit_handlers!(
    trigger_quick_slot;
    slot1 => QuickSlot1 : 0,
    slot2 => QuickSlot2 : 1,
    slot3 => QuickSlot3 : 2,
    slot4 => QuickSlot4 : 3,
    slot5 => QuickSlot5 : 4,
    slot6 => QuickSlot6 : 5,
    slot7 => QuickSlot7 : 6,
    slot8 => QuickSlot8 : 7,
    slot9 => QuickSlot9 : 8,
);

impl_launcher_digit_handlers!(
    execute_menu_action;
    mdigit1 => MenuDigit1 : 0,
    mdigit2 => MenuDigit2 : 1,
    mdigit3 => MenuDigit3 : 2,
    mdigit4 => MenuDigit4 : 3,
    mdigit5 => MenuDigit5 : 4,
    mdigit6 => MenuDigit6 : 5,
    mdigit7 => MenuDigit7 : 6,
    mdigit8 => MenuDigit8 : 7,
    mdigit9 => MenuDigit9 : 8,
);

impl Render for LauncherView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.current_palette();
        let m = self.current_metrics();
        let is_settings = self.mode == ViewMode::Settings;
        let idx_count = self.index.count();
        let scanning = self.index.is_scanning();
        let fm_label = self
            .config
            .read()
            .map(|c| c.active_file_manager_label())
            .unwrap_or_else(|_| "Explorer".into());

        let admin_tag = if self.is_elevated { " · 管理员" } else { "" };
        let footer_left = if let Some(msg) = &self.toast_msg {
            msg.clone()
        } else if scanning {
            format!("正在索引… {}", idx_count)
        } else if self.index.backend() == IndexBackend::NtfsMft {
            format!("MFT{} · {} 项 · {}", admin_tag, idx_count, fm_label)
        } else {
            format!("{}{} 项 · {}", idx_count, admin_tag, fm_label)
        };

        let header = if is_settings {
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(m.settings_header_h))
                .px(px(14.))
                .bg(p.window_bg)
                .border_b_1()
                .border_color(p.divider)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .id("back-search-btn")
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(5.))
                                .text_size(px(m.btn_font))
                                .text_color(p.text_secondary)
                                .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.mode = ViewMode::Search;
                                        let f = this.input.read(cx).focus_handle.clone();
                                        window.focus(&f, cx);
                                        cx.notify();
                                    }),
                                )
                                .child("← 返回"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .p(px(2.))
                                .gap(px(2.))
                                .rounded(px(6.))
                                .bg(p.seg_track_bg)
                                .child(
                                    div()
                                        .id("stab-general")
                                        .px(px(10.))
                                        .py(px(3.5))
                                        .rounded(px(5.))
                                        .bg(if self.settings_tab == SettingsTab::General {
                                            p.seg_active_bg
                                        } else {
                                            p.seg_track_bg
                                        })
                                        .text_size(px(m.btn_font))
                                        .text_color(if self.settings_tab == SettingsTab::General {
                                            p.seg_active_fg
                                        } else {
                                            p.text_secondary
                                        })
                                        .hover(move |s| s.cursor_pointer())
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.settings_tab = SettingsTab::General;
                                                cx.notify();
                                            }),
                                        )
                                        .child("常规快捷"),
                                )
                                .child(
                                    div()
                                        .id("stab-fms")
                                        .px(px(10.))
                                        .py(px(3.5))
                                        .rounded(px(5.))
                                        .bg(if self.settings_tab == SettingsTab::FileManagers {
                                            p.seg_active_bg
                                        } else {
                                            p.seg_track_bg
                                        })
                                        .text_size(px(m.btn_font))
                                        .text_color(
                                            if self.settings_tab == SettingsTab::FileManagers {
                                                p.seg_active_fg
                                            } else {
                                                p.text_secondary
                                            },
                                        )
                                        .hover(move |s| s.cursor_pointer())
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.settings_tab = SettingsTab::FileManagers;
                                                cx.notify();
                                            }),
                                        )
                                        .child("文件管理器"),
                                )
                                .child(
                                    div()
                                        .id("stab-scope")
                                        .px(px(10.))
                                        .py(px(3.5))
                                        .rounded(px(5.))
                                        .bg(if self.settings_tab == SettingsTab::IndexScope {
                                            p.seg_active_bg
                                        } else {
                                            p.seg_track_bg
                                        })
                                        .text_size(px(m.btn_font))
                                        .text_color(
                                            if self.settings_tab == SettingsTab::IndexScope {
                                                p.seg_active_fg
                                            } else {
                                                p.text_secondary
                                            },
                                        )
                                        .hover(move |s| s.cursor_pointer())
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.settings_tab = SettingsTab::IndexScope;
                                                cx.notify();
                                            }),
                                        )
                                        .child("索引目录"),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("rebuild-idx-btn")
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(5.))
                                .text_size(px(m.btn_font))
                                .text_color(p.text_secondary)
                                .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        let _ = this.event_tx.send(AppEvent::RebuildIndex);
                                        this.set_scanning_toast("正在重建索引…".into());
                                        cx.notify();
                                    }),
                                )
                                .child("重建索引"),
                        )
                        .child(
                            div()
                                .id("open-raw-toml")
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(5.))
                                .text_size(px(m.btn_font))
                                .text_color(p.text_muted)
                                .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                                .on_mouse_down(MouseButton::Left, |_, _, _| {
                                    let path = AppConfig::config_path();
                                    win32_bridge::open_with_shell(&path.to_string_lossy());
                                })
                                .child("TOML"),
                        ),
                )
        } else {
            div()
                .flex()
                .flex_row()
                .items_center()
                .h(px(m.header_h))
                .px(px(14.))
                .gap(px(10.))
                .bg(p.window_bg)
                .border_b_1()
                .border_color(p.divider)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(m.input_font + 6.0))
                        .text_size(px(m.input_font))
                        .line_height(px(m.input_font + 6.0))
                        .text_color(p.text_muted)
                        .child("⌕"),
                )
                .child(self.input.clone())
                .child(
                    div()
                        .id("open-settings-btn")
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(px(5.))
                        .text_size(px(m.btn_font))
                        .line_height(px(20.))
                        .text_color(p.text_secondary)
                        .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.mode = ViewMode::Settings;
                                this.autostart_enabled = win32_bridge::is_autostart_enabled();
                                this.action_menu_open = false;
                                this.toast_msg = None;
                                window.focus(&this.focus_handle, cx);
                                cx.notify();
                            }),
                        )
                        .child("设置"),
                )
        };

        let ctx_name = if self.action_menu_open {
            "LauncherActionMenu"
        } else {
            "Launcher"
        };

        // 满铺 Opaque 底色 + 无冲突自绘圆角，全权由 Win11 DWM 原生圆角与细边框裁切（彻底杜绝四角残留）
        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.window_bg)
            .overflow_hidden()
            .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, _, cx| {
                if this.mode != ViewMode::Search {
                    this.drag_candidate = None;
                    return;
                }
                let triggered = if let Some((_, start_pos, target)) = this.drag_candidate.as_ref() {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.drag_candidate = None;
                        None
                    } else if !target.is_empty()
                        && ((ev.position.x - start_pos.x).abs() >= px(5.)
                            || (ev.position.y - start_pos.y).abs() >= px(5.))
                    {
                        Some(target.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(drag_path) = triggered {
                    this.begin_native_drag(drag_path, cx);
                }
            }))
            .on_mouse_exit(cx.listener(|this, _, _, cx| {
                if this.mode == ViewMode::Search && win32_bridge::is_left_mouse_button_down() {
                    if let Some((_, _, target)) = this.drag_candidate.as_ref() {
                        if !target.is_empty() {
                            let drag_path = target.clone();
                            this.begin_native_drag(drag_path, cx);
                        }
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.drag_candidate = None;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.drag_candidate = None;
                }),
            )
            .key_context(ctx_name)
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_down))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::confirm_reveal))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::toggle_pin))
            .on_action(cx.listener(Self::open_action_menu))
            .on_action(cx.listener(Self::close_action_menu_act))
            .on_action(cx.listener(Self::slot1))
            .on_action(cx.listener(Self::slot2))
            .on_action(cx.listener(Self::slot3))
            .on_action(cx.listener(Self::slot4))
            .on_action(cx.listener(Self::slot5))
            .on_action(cx.listener(Self::slot6))
            .on_action(cx.listener(Self::slot7))
            .on_action(cx.listener(Self::slot8))
            .on_action(cx.listener(Self::slot9))
            .on_action(cx.listener(Self::mdigit1))
            .on_action(cx.listener(Self::mdigit2))
            .on_action(cx.listener(Self::mdigit3))
            .on_action(cx.listener(Self::mdigit4))
            .on_action(cx.listener(Self::mdigit5))
            .on_action(cx.listener(Self::mdigit6))
            .on_action(cx.listener(Self::mdigit7))
            .on_action(cx.listener(Self::mdigit8))
            .on_action(cx.listener(Self::mdigit9));

        root = root.child(header);

        if is_settings {
            match self.settings_tab {
                SettingsTab::General => {
                    root = root.child(self.render_settings_body(p, cx));
                }
                SettingsTab::FileManagers => {
                    root = root.child(self.render_file_managers_tab(p, cx));
                }
                SettingsTab::IndexScope => {
                    root = root.child(self.render_index_scope_tab(p, cx));
                }
            }
        } else {
            root = root.child(self.render_search_body(p, cx));
        }

        root.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(m.footer_h))
                .px(px(14.))
                .bg(p.surface_subtle)
                .border_t_1()
                .border_color(p.divider)
                .text_size(px(m.footer_font))
                .text_color(p.text_muted)
                .child(SharedString::from(footer_left))
                .child(if is_settings {
                    "修改自动保存 · Esc 返回"
                } else if self.action_menu_open {
                    "Enter / 1~9 执行 · ← / Esc 返回列表"
                } else {
                    "Enter 打开 · 拖拽发送 · → 菜单 · Alt+1~9 直达"
                }),
        )
    }
}
