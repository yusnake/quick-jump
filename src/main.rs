#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod icons;
mod index;
mod ui;
mod win32_bridge;

use config::{AppConfig, FrecencyStore, RecentStore};
use gpui::{
    point, prelude::*, px, size, App, AsyncApp, Bounds, KeyBinding, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions,
};
use gpui_platform::application;
use index::FileIndex;
use std::sync::{Arc, RwLock};
use ui::dockbar::{
    DockBarView, DockConfirm, DockDismiss, DockMoveDown, DockMoveUp, DockSlot1, DockSlot2,
    DockSlot3, DockSlot4, DockSlot5, DockSlot6,
};
use ui::launcher::{
    CloseActionMenu, Confirm, ConfirmReveal, CopyPath, Dismiss, LauncherView, MenuDigit1,
    MenuDigit2, MenuDigit3, MenuDigit4, MenuDigit5, MenuDigit6, MenuDigit7, MenuDigit8, MenuDigit9,
    MoveDown, MoveUp, OpenActionMenu, QuickSlot1, QuickSlot2, QuickSlot3, QuickSlot4, QuickSlot5,
    QuickSlot6, QuickSlot7, QuickSlot8, QuickSlot9, TogglePin,
};
use ui::text_input::{
    Backspace, Copy, Cut, Delete, End, Home, Left, Paste, Right, SelectAll, SelectLeft,
    SelectRight,
};
use win32_bridge::AppEvent;

fn write_crash_log(msg: &str) {
    use std::io::Write;
    let p = AppConfig::data_dir().join("crash.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{}", msg);
    }
}

fn main() {
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    let elevated_enable = cli_args.iter().any(|a| a == "--elevated-enable");
    let wait_takeover = elevated_enable || cli_args.iter().any(|a| a == "--wait-takeover");
    let open_settings_on_start = cli_args.iter().any(|a| a == "--open-settings");
    let keep_autostart_arg = cli_args.iter().any(|a| a == "--autostart=1");

    if !win32_bridge::ensure_single_instance_with_wait(if wait_takeover { 3500 } else { 0 }) {
        return;
    }

    // 若本次是由设置页「管理员模式」提权接管启动，在拿到单实例锁后同步更新无 UAC 计划任务
    let mut startup_toast: Option<String> = None;
    if elevated_enable && win32_bridge::is_current_process_elevated() {
        if keep_autostart_arg || win32_bridge::is_autostart_enabled() {
            if win32_bridge::install_elevated_autostart_task() {
                startup_toast = Some("已开启管理员模式（支持 Argus，开机免 UAC 自动提权）".into());
            } else {
                startup_toast = Some("已切入管理员模式（计划任务创建失败，请重试开机自启）".into());
            }
        } else {
            startup_toast = Some("已切入管理员模式（开启「开机自启」即可免 UAC 随系统提权）".into());
        }
    } else if wait_takeover && !win32_bridge::is_current_process_elevated() {
        startup_toast = Some("已切回普通用户模式".into());
    }
    // 将 Rayon 并行检索线程池限制为 4 线程（全盘百万级检索仍仅需数毫秒，节省常驻线程开销）
    let _ = rayon::ThreadPoolBuilder::new().num_threads(4).build_global();
    std::panic::set_hook(Box::new(|info| {
        write_crash_log(&format!("[PANIC] {}", info));
    }));

    let (cfg, cfg_mtime) = AppConfig::load_or_create();
    let double_ctrl_ms = cfg.double_ctrl_ms;
    win32_bridge::sync_auto_switch_config(&cfg);

    let shared_cfg = Arc::new(RwLock::new(cfg.clone()));
    let shared_recent = Arc::new(RwLock::new(RecentStore::load()));
    let shared_frecency = Arc::new(RwLock::new(FrecencyStore::load()));
    let file_index = FileIndex::new();

    // 先建事件通道并注入索引引擎，保证热加载/重扫完成事件不丢失
    let (tx, rx) = flume::unbounded::<AppEvent>();
    file_index.set_event_tx(tx.clone());

    // 启动后台索引（有本地 index.qjc 快照则 50ms 秒开 + USN 增量续传，否则自动冷扫或免权限降级）
    file_index.start_or_resume_async(&cfg);
    index::spawn_fs_watchers(file_index.clone(), &cfg);

    // 启动后台 Win32 桥接线程（双击 Ctrl 钩子 + 对话框吸合监测 + 系统托盘）与异步图标工作池
    icons::init_icon_worker(tx.clone());
    win32_bridge::start_win32_bridge(tx.clone(), double_ctrl_ms);

    application().run(move |cx: &mut App| {
        bind_keys(cx);

        // 1. 创建全局快速访问悬浮窗（内嵌简易配置面板，按配置档位初始化尺寸）
        let (init_w, init_h) = cfg.window_size.launcher_size();
        let launcher_bounds = Bounds::centered(None, size(px(init_w), px(init_h)), cx);
        let launcher_cfg = Arc::clone(&shared_cfg);
        let launcher_rec = Arc::clone(&shared_recent);
        let launcher_frec = Arc::clone(&shared_frecency);
        let launcher_idx = file_index.clone();
        let launcher_tx = tx.clone();

        let launcher_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(launcher_bounds)),
                titlebar: None,
                focus: false,
                show: false,
                kind: WindowKind::PopUp,
                is_movable: false,
                window_background: WindowBackgroundAppearance::Opaque,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    LauncherView::new(
                        launcher_cfg,
                        cfg_mtime,
                        launcher_rec,
                        launcher_frec,
                        launcher_idx,
                        launcher_tx,
                        window,
                        cx,
                    )
                })
            },
        );

        // 2. 创建文件对话框底部吸合快捷栏（默认单行极简输入框，点击或 Ctrl+G 原地展开选目录）
        let dock_init_h = cfg.window_size.metrics().dock_collapsed_h;
        let dock_bounds = Bounds::new(
            point(px(-2000.), px(-2000.)),
            size(px(640.), px(dock_init_h)),
        );
        let dock_cfg = Arc::clone(&shared_cfg);
        let dock_rec = Arc::clone(&shared_recent);
        let dock_frec = Arc::clone(&shared_frecency);
        let dock_idx = file_index.clone();

        let dock_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(dock_bounds)),
                titlebar: None,
                focus: false,
                show: false,
                kind: WindowKind::PopUp,
                is_movable: false,
                window_background: WindowBackgroundAppearance::Opaque,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| DockBarView::new(dock_cfg, dock_rec, dock_frec, dock_idx, window, cx))
            },
        );

        // 3. 异步事件调度循环
        let ev_cfg = Arc::clone(&shared_cfg);
        let ev_recent = Arc::clone(&shared_recent);
        let ev_idx = file_index.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let Ok(launcher_handle) = launcher_task.await else {
                return;
            };
            let Ok(dock_handle) = dock_task.await else {
                return;
            };
            if open_settings_on_start {
                let toast_init = startup_toast.take();
                let _ = launcher_handle.update(cx, |view, window, cx| {
                    view.show_settings_with_toast(toast_init, window, cx);
                });
            }
            while let Ok(ev) = rx.recv_async().await {
                match ev {
                    AppEvent::ToggleLauncher => {
                        let active_dlg = win32_bridge::active_dialog_hwnd();
                        if active_dlg != 0 {
                            let _ = dock_handle.update(cx, |view, window, cx| {
                                view.focus_and_expand(window, cx);
                            });
                        } else {
                            let lhwnd = win32_bridge::launcher_hwnd();
                            if lhwnd != 0 && win32_bridge::is_hwnd_visible(lhwnd) {
                                let _ = launcher_handle.update(cx, |view, _window, cx| {
                                    view.hide_popup(cx);
                                });
                            } else {
                                // 0ms 瞬开：按当前档位尺寸在尚未持有 App/Window 借用前直接 Win32 ShowWindow，0 重入 + 0 异步延迟！
                                let (lw, lh) = ev_cfg
                                    .read()
                                    .map(|c| c.window_size.launcher_size())
                                    .unwrap_or((780.0, 580.0));
                                let scale = launcher_handle
                                    .update(cx, |_, w, _| w.scale_factor())
                                    .unwrap_or(1.0);
                                let w_phys = (lw * scale).round() as i32;
                                let h_phys = (lh * scale).round() as i32;
                                win32_bridge::show_launcher_on_active_monitor(lhwnd, w_phys, h_phys);
                                let _ = launcher_handle.update(cx, |view, window, cx| {
                                    view.show_popup_already_shown(window, cx);
                                });
                            }
                        }
                    }
                    AppEvent::OpenSettings => {
                        let _ = launcher_handle.update(cx, |view, window, cx| {
                            view.show_settings(window, cx);
                        });
                    }
                    AppEvent::HideLauncher => {
                        let _ = launcher_handle.update(cx, |view, _window, cx| {
                            view.hide_popup(cx);
                        });
                    }
                    AppEvent::ExpandDockBar => {
                        let _ = dock_handle.update(cx, |view, window, cx| {
                            view.focus_and_expand(window, cx);
                        });
                    }
                    AppEvent::DialogAttached {
                        dialog_hwnd,
                        rect,
                        explorer_dirs,
                    } => {
                        let _ = dock_handle.update(cx, |view, window, cx| {
                            view.attach(dialog_hwnd, &rect, explorer_dirs, window, cx);
                        });
                    }
                    AppEvent::DialogDirsRefreshed {
                        dialog_hwnd,
                        explorer_dirs,
                    } => {
                        let _ = dock_handle.update(cx, |view, _window, cx| {
                            view.update_explorer_dirs(dialog_hwnd, explorer_dirs, cx);
                        });
                    }
                    AppEvent::DialogAutoSwitched(path) => {
                        if let Ok(mut rec) = ev_recent.write() {
                            rec.record(&path);
                        }
                    }
                    AppEvent::DialogMoved { dialog_hwnd, rect } => {
                        let _ = dock_handle.update(cx, |view, window, cx| {
                            view.reposition(dialog_hwnd, &rect, window, cx);
                        });
                    }
                    AppEvent::DialogDetached => {
                        let _ = dock_handle.update(cx, |view, _window, cx| {
                            view.detach(cx);
                        });
                    }
                    AppEvent::ThemeOrConfigUpdated => {
                        let _ = dock_handle.update(cx, |view, _window, cx| {
                            view.refresh_from_config(cx);
                        });
                    }
                    AppEvent::IconsUpdated => {
                        let lhwnd = win32_bridge::launcher_hwnd();
                        if lhwnd != 0 && win32_bridge::is_hwnd_visible(lhwnd) {
                            let _ = launcher_handle.update(cx, |_, _, cx| cx.notify());
                        }
                        if win32_bridge::active_dialog_hwnd() != 0 {
                            let _ = dock_handle.update(cx, |_, _, cx| cx.notify());
                        }
                    }
                    AppEvent::ReloadConfig => {
                        let (new_cfg, _) = AppConfig::load_or_create();
                        win32_bridge::set_double_ctrl_ms(new_cfg.double_ctrl_ms);
                        win32_bridge::sync_auto_switch_config(&new_cfg);
                        if let Ok(mut guard) = ev_cfg.write() {
                            *guard = new_cfg;
                        }
                        let _ = launcher_handle.update(cx, |view, _window, cx| {
                            view.reload_config_if_modified(cx);
                            view.refresh_results("");
                            cx.notify();
                        });
                        let _ = dock_handle.update(cx, |view, _window, cx| {
                            view.refresh_from_config(cx);
                        });
                    }
                    AppEvent::RebuildIndex => {
                        if let Ok(guard) = ev_cfg.read() {
                            ev_idx.rebuild_async(&guard);
                        }
                    }
                    AppEvent::UpdateIndexScope => {
                        if let Ok(guard) = ev_cfg.read() {
                            ev_idx.update_scope_async(&guard);
                        }
                    }
                    AppEvent::IndexUpdated => {
                        let _ = launcher_handle.update(cx, |view, _window, cx| {
                            view.on_index_updated(cx);
                        });
                        if win32_bridge::active_dialog_hwnd() != 0 {
                            let _ = dock_handle.update(cx, |view, _window, cx| {
                                view.refresh_from_config(cx);
                            });
                        }
                    }
                    AppEvent::Quit => {
                        ev_idx.flush_snapshot_if_dirty();
                        win32_bridge::release_single_instance_mutex();
                        let _ = cx.update(|cx| cx.quit());
                        break;
                    }
                }
            }
        })
        .detach();
    });
}

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        // 输入框编辑快捷键
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("ctrl-v", Paste, Some("TextInput")),
        KeyBinding::new("ctrl-x", Cut, Some("TextInput")),
        KeyBinding::new("ctrl-c", Copy, Some("TextInput")),
        // 快速访问窗导航与动作快捷键
        KeyBinding::new("up", MoveUp, Some("Launcher")),
        KeyBinding::new("down", MoveDown, Some("Launcher")),
        KeyBinding::new("enter", Confirm, Some("Launcher")),
        KeyBinding::new("shift-enter", ConfirmReveal, Some("Launcher")),
        KeyBinding::new("escape", Dismiss, Some("Launcher")),
        KeyBinding::new("ctrl-shift-c", CopyPath, Some("Launcher")),
        KeyBinding::new("ctrl-d", TogglePin, Some("Launcher")),
        KeyBinding::new("right", OpenActionMenu, Some("Launcher")),
        KeyBinding::new("alt-1", QuickSlot1, Some("Launcher")),
        KeyBinding::new("alt-2", QuickSlot2, Some("Launcher")),
        KeyBinding::new("alt-3", QuickSlot3, Some("Launcher")),
        KeyBinding::new("alt-4", QuickSlot4, Some("Launcher")),
        KeyBinding::new("alt-5", QuickSlot5, Some("Launcher")),
        KeyBinding::new("alt-6", QuickSlot6, Some("Launcher")),
        KeyBinding::new("alt-7", QuickSlot7, Some("Launcher")),
        KeyBinding::new("alt-8", QuickSlot8, Some("Launcher")),
        KeyBinding::new("alt-9", QuickSlot9, Some("Launcher")),
        // Listary 风格向右箭头动作菜单快捷键（1~9 单键直达，← / Esc 返回列表）
        KeyBinding::new("up", MoveUp, Some("LauncherActionMenu")),
        KeyBinding::new("down", MoveDown, Some("LauncherActionMenu")),
        KeyBinding::new("enter", Confirm, Some("LauncherActionMenu")),
        KeyBinding::new("left", CloseActionMenu, Some("LauncherActionMenu")),
        KeyBinding::new("escape", Dismiss, Some("LauncherActionMenu")),
        KeyBinding::new("1", MenuDigit1, Some("LauncherActionMenu")),
        KeyBinding::new("2", MenuDigit2, Some("LauncherActionMenu")),
        KeyBinding::new("3", MenuDigit3, Some("LauncherActionMenu")),
        KeyBinding::new("4", MenuDigit4, Some("LauncherActionMenu")),
        KeyBinding::new("5", MenuDigit5, Some("LauncherActionMenu")),
        KeyBinding::new("6", MenuDigit6, Some("LauncherActionMenu")),
        KeyBinding::new("7", MenuDigit7, Some("LauncherActionMenu")),
        KeyBinding::new("8", MenuDigit8, Some("LauncherActionMenu")),
        KeyBinding::new("9", MenuDigit9, Some("LauncherActionMenu")),
        KeyBinding::new("alt-1", QuickSlot1, Some("LauncherActionMenu")),
        KeyBinding::new("alt-2", QuickSlot2, Some("LauncherActionMenu")),
        KeyBinding::new("alt-3", QuickSlot3, Some("LauncherActionMenu")),
        KeyBinding::new("alt-4", QuickSlot4, Some("LauncherActionMenu")),
        KeyBinding::new("alt-5", QuickSlot5, Some("LauncherActionMenu")),
        KeyBinding::new("alt-6", QuickSlot6, Some("LauncherActionMenu")),
        KeyBinding::new("alt-7", QuickSlot7, Some("LauncherActionMenu")),
        KeyBinding::new("alt-8", QuickSlot8, Some("LauncherActionMenu")),
        KeyBinding::new("alt-9", QuickSlot9, Some("LauncherActionMenu")),
        // 文件对话框底部吸合栏导航与跳转快捷键
        KeyBinding::new("up", DockMoveUp, Some("DockBar")),
        KeyBinding::new("down", DockMoveDown, Some("DockBar")),
        KeyBinding::new("enter", DockConfirm, Some("DockBar")),
        KeyBinding::new("escape", DockDismiss, Some("DockBar")),
        KeyBinding::new("alt-1", DockSlot1, Some("DockBar")),
        KeyBinding::new("alt-2", DockSlot2, Some("DockBar")),
        KeyBinding::new("alt-3", DockSlot3, Some("DockBar")),
        KeyBinding::new("alt-4", DockSlot4, Some("DockBar")),
        KeyBinding::new("alt-5", DockSlot5, Some("DockBar")),
        KeyBinding::new("alt-6", DockSlot6, Some("DockBar")),
    ]);
}
