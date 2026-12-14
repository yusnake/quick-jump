use crate::config::{AppConfig, RecentStore, ShortcutKind, ThemeMode};
use crate::icons;
use crate::index::{FileIndex, ResultSource};
use crate::ui::extract_hwnd;
use crate::ui::text_input::{InputChanged, TextInput};
use crate::ui::theme::ThemePalette;
use crate::win32_bridge::{self, ScreenRect};
use gpui::{
    actions, div, img, point, prelude::*, px, App, Entity, FocusHandle, Focusable, MouseButton,
    ObjectFit, ScrollHandle, SharedString, Subscription, Window,
};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, RwLock};

actions!(
    qj_dock,
    [
        DockMoveUp,
        DockMoveDown,
        DockConfirm,
        DockDismiss,
        DockSlot1,
        DockSlot2,
        DockSlot3,
        DockSlot4,
        DockSlot5,
        DockSlot6,
    ]
);

pub const DOCKBAR_COLLAPSED_HEIGHT: f32 = 42.0;
pub const DOCKBAR_EXPANDED_HEIGHT: f32 = 296.0;

#[derive(Debug, Clone)]
struct DockCandidate {
    name: String,
    path: String,
    tag: String,
    is_explorer: bool,
}

pub struct DockBarView {
    pub hwnd: isize,
    focus_handle: FocusHandle,
    input: Entity<TextInput>,
    _input_sub: Subscription,
    config: Arc<RwLock<AppConfig>>,
    recent: Arc<RwLock<RecentStore>>,
    index: FileIndex,
    dialog_hwnd: isize,
    dialog_rect: Option<ScreenRect>,
    explorer_dirs: Vec<String>,
    candidates: Vec<DockCandidate>,
    selected: usize,
    expanded: bool,
    expand_upward: bool,
    scale_factor: f32,
    scroll_handle: ScrollHandle,
}

impl DockBarView {
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        recent: Arc<RwLock<RecentStore>>,
        index: FileIndex,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hwnd = extract_hwnd(window);
        win32_bridge::register_dockbar_hwnd(hwnd);
        // 不设 WS_EX_NOACTIVATE，以便用户主动点进输入框打字；弹出/跟随时用 SWP_NOACTIVATE 保证平时绝不抢焦点
        win32_bridge::configure_gpui_hwnd(hwnd, false);

        let palette = ThemePalette::resolve(
            config
                .read()
                .map(|c| c.theme)
                .unwrap_or(ThemeMode::System),
        );
        win32_bridge::set_hwnd_dark_mode(hwnd, palette.is_dark);
        win32_bridge::init_hide_hwnd(hwnd);

        let input = cx.new(|cx| {
            let mut ti = TextInput::new("输入文件夹名或拼音快速跳转…", cx).with_font_size(13.5);
            ti.set_colors(
                palette.text_primary,
                palette.placeholder,
                palette.selection_bg,
                cx,
            );
            ti
        });

        let input_sub = cx.subscribe(&input, |this, _, ev: &InputChanged, cx| {
            this.rebuild_candidates(&ev.0);
            if !ev.0.trim().is_empty() && !this.expanded {
                this.expanded = true;
                this.sync_window_geometry_no_window(true, cx);
            }
            cx.notify();
        });

        Self {
            hwnd,
            focus_handle: cx.focus_handle(),
            input,
            _input_sub: input_sub,
            config,
            recent,
            index,
            dialog_hwnd: 0,
            dialog_rect: None,
            explorer_dirs: Vec::new(),
            candidates: Vec::new(),
            selected: 0,
            expanded: false,
            expand_upward: false,
            scale_factor: window.scale_factor(),
            scroll_handle: ScrollHandle::new(),
        }
    }

    fn current_palette(&self) -> ThemePalette {
        let mode = self
            .config
            .read()
            .map(|c| c.theme)
            .unwrap_or(ThemeMode::System);
        ThemePalette::resolve(mode)
    }

    fn sync_theme(&self, cx: &mut Context<Self>) {
        let p = self.current_palette();
        win32_bridge::set_hwnd_dark_mode(self.hwnd, p.is_dark);
        self.input.update(cx, |ti, cx| {
            ti.set_colors(p.text_primary, p.placeholder, p.selection_bg, cx);
        });
    }

    fn current_height_logical(&self) -> f32 {
        if self.expanded {
            DOCKBAR_EXPANDED_HEIGHT
        } else {
            DOCKBAR_COLLAPSED_HEIGHT
        }
    }

    fn sync_window_geometry(&mut self, window: &Window, activate: bool, cx: &mut Context<Self>) {
        self.scale_factor = window.scale_factor();
        self.sync_window_geometry_no_window(activate, cx);
    }

    /// 关键修复：绝不在 GPUI 回调持有 App/Window 可变借用期间同步调用 Win32 SetWindowPos！
    /// 否则 SetWindowPos 同步触发的 WM_SIZE -> GPUI on_resize -> handle.update(bounds_changed)
    /// 会因重入借用冲突被静默丢弃，导致 viewport_size 卡死在 42px 展开区整片空白。
    /// 放到 cx.spawn 微任务中执行，此时外层事件回调已完全释放借用，WM_SIZE 100% 更新 viewport_size。
    fn sync_window_geometry_no_window(&mut self, activate: bool, cx: &mut Context<Self>) {
        let Some(rect) = self.dialog_rect.clone() else {
            return;
        };
        let hwnd = self.hwnd;
        let collapsed_phys = (DOCKBAR_COLLAPSED_HEIGHT * self.scale_factor).round() as i32;
        let desired_phys = (self.current_height_logical() * self.scale_factor).round() as i32;
        let expanded = self.expanded;
        cx.spawn(async move |this, cx| {
            let upward = win32_bridge::position_dockbar_under_dialog(
                hwnd,
                &rect,
                collapsed_phys,
                desired_phys,
                expanded,
                activate,
            );
            let _ = this.update(cx, |view, cx| {
                view.expand_upward = upward;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn refresh_from_config(&mut self, cx: &mut Context<Self>) {
        self.sync_theme(cx);
        let enabled = self
            .config
            .read()
            .map(|c| c.enable_dialog_dock)
            .unwrap_or(true);
        if !enabled {
            self.detach(cx);
            return;
        }
        let q = self.input.read(cx).text().to_string();
        self.rebuild_candidates(&q);
        cx.notify();
    }

    fn rebuild_candidates(&mut self, query: &str) {
        self.candidates.clear();
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
        let mut seen = HashSet::new();
        let q = query.trim();

        // 1. 优先置顶当前已打开的 Explorer / Arke 目录
        let q_low = q.to_lowercase();
        for dir in &self.explorer_dirs {
            let name = short_dir_name(dir);
            let matched = if q.is_empty() {
                true
            } else {
                let name_low = name.to_lowercase();
                let py_enc = crate::index::encode_pinyin(&name);
                name_low.contains(&q_low)
                    || dir.to_lowercase().contains(&q_low)
                    || crate::index::match_pinyin_query(q, &name_low, &py_enc).is_some()
            };
            if matched {
                let norm = dir.trim_end_matches('\\').to_lowercase();
                if seen.insert(norm) {
                    self.candidates.push(DockCandidate {
                        name,
                        path: dir.clone(),
                        tag: "已打开".into(),
                        is_explorer: true,
                    });
                }
            }
        }

        // 2. 补充自定义快捷目录 + 最近目录 + 内存索引文件夹
        let cfg = self
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_else(|_| AppConfig::generate_default());
        let rec = self.recent.read().map(|r| r.clone()).unwrap_or_default();
        let limit = if q.is_empty() { 16 } else { 18 };
        for hit in self.index.search(q, &cfg, &rec, true, limit) {
            if !q.is_empty() && hit.kind != ShortcutKind::Folder {
                continue;
            }
            let norm = hit.target.trim_end_matches('\\').to_lowercase();
            if seen.insert(norm) {
                let tag = match hit.source {
                    ResultSource::Shortcut => hit.group.unwrap_or_else(|| "快捷".into()),
                    ResultSource::SystemTool => "系统".into(),
                    ResultSource::Recent => "最近".into(),
                    ResultSource::Indexed | ResultSource::IndexedFile => "目录".into(),
                };
                self.candidates.push(DockCandidate {
                    name: hit.name,
                    path: hit.target,
                    tag,
                    is_explorer: false,
                });
            }
        }

        if self.selected >= self.candidates.len() {
            self.selected = 0;
        }
    }

    pub fn attach(
        &mut self,
        dialog_hwnd: isize,
        rect: &ScreenRect,
        explorer_dirs: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let enabled = self
            .config
            .read()
            .map(|c| c.enable_dialog_dock)
            .unwrap_or(true);
        if !enabled {
            return;
        }
        self.sync_theme(cx);

        self.dialog_hwnd = dialog_hwnd;
        self.dialog_rect = Some(rect.clone());
        self.explorer_dirs = explorer_dirs;
        self.expanded = false;
        self.selected = 0;
        self.input.update(cx, |ti, cx| ti.reset(window, cx));
        self.rebuild_candidates("");

        // 首次吸合默认是 42px 单行极简输入框，绝不抢原文件对话框焦点
        self.sync_window_geometry(window, false, cx);
        cx.notify();
    }

    /// 后台 STA 线程异步刷新完 Explorer/Arke 目录后静默热更新候选列表
    pub fn update_explorer_dirs(
        &mut self,
        dialog_hwnd: isize,
        explorer_dirs: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_hwnd != dialog_hwnd || dialog_hwnd == 0 {
            return;
        }
        self.explorer_dirs = explorer_dirs;
        let q = self.input.read(cx).text().to_string();
        self.rebuild_candidates(&q);
        cx.notify();
    }

    pub fn reposition(
        &mut self,
        dialog_hwnd: isize,
        rect: &ScreenRect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_hwnd == dialog_hwnd && dialog_hwnd != 0 {
            self.dialog_rect = Some(rect.clone());
            self.sync_window_geometry(window, false, cx);
        }
    }

    /// 按 Ctrl+G 或点击输入框时：原地展开候选文件夹列表并聚焦输入框
    pub fn focus_and_expand(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_hwnd == 0 {
            return;
        }
        self.sync_theme(cx);
        self.expanded = true;
        let q = self.input.read(cx).text().to_string();
        self.rebuild_candidates(&q);
        self.sync_window_geometry(window, true, cx);
        // 注意：绝不调用 window.activate_window()，因为 gpui_platform_windows::activate() 会异步触发
        // set_window_placement() 将窗口覆盖回初始位置/尺寸或引发异常最大化！Win32 SetForegroundWindow+SetFocus 已完成激活。
        let f = self.input.read(cx).focus_handle.clone();
        window.focus(&f, cx);
        cx.notify();
    }

    pub fn collapse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded = false;
        self.selected = 0;
        self.input.update(cx, |ti, cx| ti.reset(window, cx));
        self.sync_window_geometry(window, false, cx);
        let dlg = self.dialog_hwnd;
        if dlg != 0 {
            cx.spawn(async move |_, _| {
                win32_bridge::focus_hwnd(dlg);
            })
            .detach();
        }
        cx.notify();
    }

    pub fn detach(&mut self, cx: &mut Context<Self>) {
        self.dialog_hwnd = 0;
        self.dialog_rect = None;
        self.expanded = false;
        win32_bridge::hide_hwnd(self.hwnd);
        cx.notify();
    }

    fn execute_candidate(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.candidates.get(idx).cloned() else {
            return;
        };
        let dlg = self.dialog_hwnd;
        if dlg == 0 {
            return;
        }
        // 先干净收起吸合栏并清空输入，再在释放 GPUI 借用后按序完成收起 SetWindowPos 与目录切换！
        self.expanded = false;
        self.selected = 0;
        self.scale_factor = window.scale_factor();
        self.input.update(cx, |ti, cx| ti.reset(window, cx));

        let hwnd = self.hwnd;
        let rect_opt = self.dialog_rect.clone();
        let collapsed_phys = (DOCKBAR_COLLAPSED_HEIGHT * self.scale_factor).round() as i32;
        let target_path = item.path.clone();
        let recent_store = Arc::clone(&self.recent);

        cx.spawn(async move |this, cx| {
            if let Some(rect) = rect_opt {
                let upward = win32_bridge::position_dockbar_under_dialog(
                    hwnd,
                    &rect,
                    collapsed_phys,
                    collapsed_phys,
                    false,
                    false,
                );
                let _ = this.update(cx, |view, _| {
                    view.expand_upward = upward;
                });
            }
            if win32_bridge::switch_dialog_path(dlg, &target_path) {
                if let Ok(mut rec) = recent_store.write() {
                    rec.record(&target_path);
                }
            }
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
        cx.notify();
    }

    fn move_up(&mut self, _: &DockMoveUp, _window: &mut Window, cx: &mut Context<Self>) {
        if self.expanded && !self.candidates.is_empty() {
            self.selected = if self.selected == 0 {
                self.candidates.len() - 1
            } else {
                self.selected - 1
            };
            self.scroll_handle.scroll_to_item(self.selected);
            cx.notify();
        }
    }

    fn move_down(&mut self, _: &DockMoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if !self.expanded {
            self.focus_and_expand(window, cx);
            return;
        }
        if !self.candidates.is_empty() {
            self.selected = (self.selected + 1) % self.candidates.len();
            self.scroll_handle.scroll_to_item(self.selected);
            cx.notify();
        }
    }

    fn confirm(&mut self, _: &DockConfirm, window: &mut Window, cx: &mut Context<Self>) {
        if !self.candidates.is_empty() {
            self.execute_candidate(self.selected, window, cx);
        }
    }

    fn dismiss(&mut self, _: &DockDismiss, window: &mut Window, cx: &mut Context<Self>) {
        self.collapse(window, cx);
    }
}

macro_rules! impl_dock_slot_handlers {
    ($($fn_name:ident => $act:ident : $idx:expr),* $(,)?) => {
        impl DockBarView {
            $(
                fn $fn_name(&mut self, _: &$act, w: &mut Window, cx: &mut Context<Self>) {
                    self.execute_candidate($idx, w, cx);
                }
            )*
        }
    };
}

impl_dock_slot_handlers!(
    slot1 => DockSlot1 : 0,
    slot2 => DockSlot2 : 1,
    slot3 => DockSlot3 : 2,
    slot4 => DockSlot4 : 3,
    slot5 => DockSlot5 : 4,
    slot6 => DockSlot6 : 5,
);

impl Focusable for DockBarView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn short_dir_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('\\');
    Path::new(trimmed)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string())
}

impl Render for DockBarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.current_palette();
        let expanded = self.expanded;

        // 顶部/底部单行极简输入框（flex_shrink_0 锁死高度 + 右侧定宽，确保收起态与展开态 0px 偏差！）
        let input_bar = div()
            .id("dock-input-bar")
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .w_full()
            .h(px(DOCKBAR_COLLAPSED_HEIGHT))
            .px(px(12.))
            .gap(px(8.))
            .bg(p.window_bg)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.expanded {
                        this.focus_and_expand(window, cx);
                    }
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .w(px(16.))
                    .h_full()
                    .text_size(px(13.5))
                    .line_height(px(20.))
                    .text_color(p.text_muted)
                    .child("⌕"),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .overflow_hidden()
                    .child(self.input.clone()),
            )
            .child(
                div()
                    .id("dock-toggle-btn")
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .w(px(56.))
                    .h(px(24.))
                    .rounded(px(4.))
                    .text_size(px(11.5))
                    .line_height(px(20.))
                    .text_color(p.text_muted)
                    .hover(move |s| s.bg(p.btn_hover).text_color(p.text_primary).cursor_pointer())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if this.expanded {
                                this.collapse(window, cx);
                            } else {
                                this.focus_and_expand(window, cx);
                            }
                        }),
                    )
                    .child(if expanded { "收起 ▴" } else { "目录 ▾" }),
            );

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.window_bg)
            .overflow_hidden()
            .key_context("DockBar")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_down))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::slot1))
            .on_action(cx.listener(Self::slot2))
            .on_action(cx.listener(Self::slot3))
            .on_action(cx.listener(Self::slot4))
            .on_action(cx.listener(Self::slot5))
            .on_action(cx.listener(Self::slot6));

        // 仅在点击输入框 / 输入文字 / 按 Ctrl+G 时展开；若因紧贴任务栏向上展开，则列表在上、输入框稳稳留在底部原位不动！
        let candidates_panel = if expanded {
            let mut scroll = div()
                .id("dock-candidates-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll_handle)
                .px(px(6.))
                .py(px(4.))
                .gap(px(2.));
            scroll = if self.expand_upward {
                scroll.border_b_1().border_color(p.divider)
            } else {
                scroll.border_t_1().border_color(p.divider)
            };

            if self.candidates.is_empty() {
                scroll = scroll.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .h(px(120.))
                        .items_center()
                        .justify_center()
                        .text_size(px(12.5))
                        .text_color(p.text_muted)
                        .child("无匹配文件夹"),
                );
            } else {
                for (idx, item) in self.candidates.iter().enumerate() {
                    let is_sel = idx == self.selected;
                    let is_exp = item.is_explorer;
                    let num_label = if idx < 9 {
                        format!("{}", idx + 1)
                    } else {
                        "·".into()
                    };
                    let row_icon = icons::get_icon(&item.path, &ShortcutKind::Folder);
                    scroll = scroll.child(
                        div()
                            .id(("dock-row", idx))
                            .flex()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .justify_between()
                            .h(px(38.))
                            .pr(px(10.))
                            .rounded(px(5.))
                            .bg(if is_sel { p.row_selected_bg } else { p.window_bg })
                            .hover(move |s| {
                                s.bg(if is_sel {
                                    p.row_selected_bg
                                } else {
                                    p.row_hover_bg
                                })
                                .cursor_pointer()
                            })
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    this.selected = idx;
                                    this.execute_candidate(idx, window, cx);
                                }),
                            )
                            .child(
                                div()
                                    .w(px(3.))
                                    .h(px(18.))
                                    .rounded(px(2.))
                                    .ml(px(2.))
                                    .mr(px(5.))
                                    .bg(if is_sel { p.accent } else { p.window_bg }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .justify_center()
                                    .w(px(16.))
                                    .mr(px(4.))
                                    .text_size(px(11.5))
                                    .text_color(if is_sel { p.accent } else { p.text_muted })
                                    .child(SharedString::from(num_label)),
                            )
                            .children(row_icon.map(|ico| {
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .justify_center()
                                    .w(px(20.))
                                    .h(px(20.))
                                    .mr(px(7.))
                                    .child(
                                        img(ico)
                                            .w(px(20.))
                                            .h(px(20.))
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
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .children(is_exp.then(|| {
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded(px(3.))
                                                    .bg(p.dock_exp_dot)
                                            }))
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .line_height(px(16.))
                                                    .text_color(p.text_primary)
                                                    .truncate()
                                                    .child(SharedString::from(item.name.clone())),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .line_height(px(14.))
                                            .text_color(p.text_muted)
                                            .truncate()
                                            .child(SharedString::from(item.path.clone())),
                                    ),
                            )
                            .child(
                                div()
                                    .ml(px(10.))
                                    .text_size(px(11.))
                                    .text_color(if is_exp { p.dock_exp_dot } else { p.text_muted })
                                    .child(SharedString::from(item.tag.clone())),
                            ),
                    );
                }
            }

            Some(scroll)
        } else {
            None
        };

        if self.expand_upward {
            if let Some(panel) = candidates_panel {
                root = root.child(panel);
            }
            root = root.child(input_bar);
        } else {
            root = root.child(input_bar);
            if let Some(panel) = candidates_panel {
                root = root.child(panel);
            }
        }

        root
    }
}
