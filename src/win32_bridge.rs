use crate::config::{AppConfig, FileManagerEntry, ShortcutKind};
use flume::Sender;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows::core::{BOOL, BSTR, Interface, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
    HINSTANCE, HLOCAL, HMODULE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
    DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, IDataObject,
    IServiceProvider, CLSCTX_ALL, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::Ole::{IDropSource, DROPEFFECT_COPY, DROPEFFECT_LINK};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    CreateFileMappingW, GlobalAlloc, GlobalLock, GlobalUnlock, MapViewOfFile, UnmapViewOfFile,
    FILE_MAP_ALL_ACCESS, GMEM_MOVEABLE, PAGE_READWRITE,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CreateMutexW, GetCurrentProcess, GetCurrentThreadId, IsWow64Process,
    OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationValuePattern, SetWinEventHook, TreeScope_Children,
    TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_ComboBoxControlTypeId,
    UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_HyperlinkControlTypeId,
    UIA_ToolBarControlTypeId, UIA_ValuePatternId, UnhookWinEvent, HWINEVENTHOOK,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SendInput, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD,
    KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL, VK_D, VK_G, VK_LBUTTON, VK_LCONTROL,
    VK_MENU, VK_RCONTROL, VK_RETURN, VK_V,
};
use windows::Win32::UI::Shell::Common::{COMDLG_FILTERSPEC, ITEMIDLIST};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IFolderView, IPersistFolder2, IShellBrowser, IShellDispatch2,
    IShellFolder, IShellFolderViewDual, IShellWindows, IWebBrowser2, SHBindToParent, SHDoDragDrop,
    SHGetPathFromIDListW, SHParseDisplayName, ShellExecuteExW, ShellWindows, Shell_NotifyIconW,
    CSIDL_DESKTOP, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, NIF_ICON, NIF_MESSAGE,
    NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC,
    SHELLEXECUTEINFOW, SID_STopLevelBrowser, SIGDN_FILESYSPATH, SVGIO_BACKGROUND, SWC_DESKTOP,
    SWFO_NEEDDISPATCH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BringWindowToTop, CallNextHookEx, ChangeWindowMessageFilterEx, CreatePopupMenu,
    CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, EnumChildWindows, EnumWindows,
    FindWindowExW, FindWindowW, GetClassNameW, GetCursorPos, GetDlgItem, GetForegroundWindow,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, KillTimer, LoadIconW, LoadImageW,
    PostMessageW, RegisterClassW, RegisterWindowMessageW, SendMessageTimeoutW, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, ShowWindow,
    TrackPopupMenu, TranslateMessage, UnhookWindowsHookEx, CW_USEDEFAULT, EVENT_OBJECT_DESTROY,
    EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MOVESIZEEND, GWL_EXSTYLE, GWL_STYLE, HHOOK, HICON, HOOKPROC, HWND_TOPMOST,
    ICON_BIG, ICON_SMALL, IDI_APPLICATION, IDOK, IMAGE_ICON, KBDLLHOOKSTRUCT, LR_DEFAULTCOLOR,
    MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, MSGFLT_ALLOW, SMTO_ABORTIFHUNG,
    SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, WH_CALLWNDPROC, WH_KEYBOARD_LL, WINEVENT_OUTOFCONTEXT, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_ENDSESSION, WM_GETTEXT, WM_GETTEXTLENGTH, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONUP, WM_RBUTTONUP, WM_SETICON, WM_SETTEXT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_THICKFRAME,
};

const BM_CLICK_MSG: u32 = 0x00F5;

const WM_TRAY_ICON: u32 = WM_APP + 101;
/// 专用于跨 UIPI 安全唤醒已运行的管理员实例（仅开放此单项消息，绝不放行 WM_COMMAND）
const WM_WAKE_LAUNCHER: u32 = WM_APP + 102;
const ELEVATED_TASK_NAME: &str = "QuickJumpElevated";
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
const TIMER_DIALOG_WATCH: usize = 1;
const TIMER_DIALOG_FAST_PROBE: usize = 2;

const MENU_OPEN_LAUNCHER: usize = 1001;
const MENU_OPEN_SETTINGS: usize = 1002;
const MENU_RELOAD_CONFIG: usize = 1003;
const MENU_REBUILD_INDEX: usize = 1004;
const MENU_TOGGLE_AUTOSTART: usize = 1005;
const MENU_EXIT: usize = 1006;

#[derive(Debug, Clone)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

#[derive(Debug, Clone)]
pub enum AppEvent {
    ToggleLauncher,
    OpenSettings,
    HideLauncher,
    ExpandDockBar,
    DialogAttached {
        dialog_hwnd: isize,
        rect: ScreenRect,
        explorer_dirs: Vec<String>,
    },
    DialogDirsRefreshed {
        dialog_hwnd: isize,
        explorer_dirs: Vec<String>,
    },
    DialogAutoSwitched(String),
    DialogMoved {
        dialog_hwnd: isize,
        rect: ScreenRect,
    },
    DialogDetached,
    ThemeOrConfigUpdated,
    IconsUpdated,
    ReloadConfig,
    RebuildIndex,
    UpdateIndexScope,
    IndexUpdated,
    Quit,
}

static EVENT_TX: OnceLock<Sender<AppEvent>> = OnceLock::new();
static LAUNCHER_HWND: AtomicIsize = AtomicIsize::new(0);
static DOCKBAR_HWND: AtomicIsize = AtomicIsize::new(0);
static DRAG_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static ACTIVE_DIALOG_HWND: AtomicIsize = AtomicIsize::new(0);
static RECENT_DIALOG_HWND: AtomicIsize = AtomicIsize::new(0);
static RECENT_DIALOG_TS_MS: AtomicU64 = AtomicU64::new(0);
static DOUBLE_CTRL_MS: AtomicU64 = AtomicU64::new(360);
static AUTO_SWITCH_ENABLED: AtomicBool = AtomicBool::new(true);
static BG_SYNC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static LAST_SILENT_SYNCED: OnceLock<Mutex<(isize, String)>> = OnceLock::new();
static HOOK_DLL_ENTRY: OnceLock<Option<(isize, usize, u32)>> = OnceLock::new();
static HOOK_NAV_LOCK: Mutex<()> = Mutex::new(());
static SINGLE_INSTANCE_MUTEX: AtomicIsize = AtomicIsize::new(0);
static DARK_THEME_CACHE: AtomicU8 = AtomicU8::new(2);
static DARK_THEME_TS_MS: AtomicU64 = AtomicU64::new(0);
#[derive(Debug, Clone)]
struct AutoSwitchTargets {
    explorer: bool,
    process_names: Vec<String>,
}

impl Default for AutoSwitchTargets {
    fn default() -> Self {
        Self {
            explorer: true,
            process_names: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchedFm {
    Explorer,
    Custom,
}

static AUTO_SWITCH_TARGETS: OnceLock<RwLock<AutoSwitchTargets>> = OnceLock::new();
static CACHED_EXPLORER_DIRS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn auto_switch_targets() -> &'static RwLock<AutoSwitchTargets> {
    AUTO_SWITCH_TARGETS.get_or_init(|| RwLock::new(AutoSwitchTargets::default()))
}

pub fn launcher_hwnd() -> isize {
    LAUNCHER_HWND.load(Ordering::SeqCst)
}

/// 检测当前 QuickJump 进程是否以管理员权限（High-IL / TokenElevation）运行（缓存结果，零重复开销）
pub fn is_current_process_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    })
}

/// 读取当前登录用户的 SID 字符串（如 `S-1-5-21-...`），供计划任务 XML 与跨权限共享内存 SDDL 共用
pub fn current_user_sid() -> Option<String> {
    static USER_SID: OnceLock<Option<String>> = OnceLock::new();
    USER_SID
        .get_or_init(|| unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return None;
            }
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            if needed == 0 {
                let _ = CloseHandle(token);
                return None;
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut _),
                needed,
                &mut needed,
            )
            .is_ok();
            let _ = CloseHandle(token);
            if !ok {
                return None;
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_ptr = PWSTR::null();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr).is_err() || sid_ptr.is_null() {
                return None;
            }
            let sid_str = sid_ptr.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(sid_ptr.0 as *mut _)));
            sid_str
        })
        .clone()
}

/// 唤醒已在后台运行的 QuickJump 实例（兼容普通权限唤醒管理员实例，走白名单 WM_WAKE_LAUNCHER）
unsafe fn wake_existing_instance() {
    let cls = to_wide("QuickJumpTrayMsgWnd");
    if let Ok(existing) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
        if !existing.0.is_null() {
            let _ = PostMessageW(Some(existing), WM_WAKE_LAUNCHER, WPARAM(0), LPARAM(0));
        }
    }
}

/// 释放当前进程持有的单实例互斥锁（供提权 / 降权无缝切换接力前释放句柄）
pub fn release_single_instance_mutex() {
    let raw = SINGLE_INSTANCE_MUTEX.swap(0, Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = CloseHandle(HANDLE(raw as *mut _));
        }
    }
}

/// 确保全局仅运行一个 QuickJump 实例；`wait_ms > 0` 时等待正在退出的旧实例释放互斥锁（提权/降权切换专用）；
/// 兼容 High-IL 已创建互斥锁导致 Medium-IL 收到 `ERROR_ACCESS_DENIED` 的场景（绝不重复起双进程）。
pub fn ensure_single_instance_with_wait(wait_ms: u64) -> bool {
    let name = to_wide("Local\\QuickJump_SingleInstance_v1");
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        unsafe {
            match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
                Ok(handle) => {
                    if GetLastError() != ERROR_ALREADY_EXISTS {
                        SINGLE_INSTANCE_MUTEX.store(handle.0 as isize, Ordering::SeqCst);
                        return true;
                    }
                    let _ = CloseHandle(handle);
                }
                Err(_) => {
                    if GetLastError() != ERROR_ACCESS_DENIED {
                        return true;
                    }
                }
            }
            if Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            wake_existing_instance();
            return false;
        }
    }
}

/// 加载内嵌于 EXE 资源 ID=1 的高清多分辨率 QuickJump 图标（自动适配当前系统 DPI，失败回退默认图标）
unsafe fn load_app_icon(cx: i32, cy: i32) -> HICON {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    if let Ok(handle) = LoadImageW(
        Some(hinst.into()),
        PCWSTR(1usize as *const u16),
        IMAGE_ICON,
        cx,
        cy,
        LR_DEFAULTCOLOR,
    ) {
        if !handle.0.is_null() {
            return HICON(handle.0);
        }
    }
    LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
}

// 键盘钩子状态（仅在单线程 WH_KEYBOARD_LL 回调中访问）
static mut CTRL_IS_DOWN: bool = false;
static mut OTHER_KEY_PRESSED: bool = false;
static mut LAST_CLEAN_CTRL_UP: Option<Instant> = None;

// 按需定向文件对话框钩子状态（全原子操作，0 static mut 警告）
static DLG_HOOK_PID: AtomicU32 = AtomicU32::new(0);
static DLG_DESTROY_HOOK: AtomicIsize = AtomicIsize::new(0);
static DLG_HIDE_HOOK: AtomicIsize = AtomicIsize::new(0);
static DLG_LOC_HOOK: AtomicIsize = AtomicIsize::new(0);
static DLG_MOVE_HOOK: AtomicIsize = AtomicIsize::new(0);
static LAST_POLLED_IDLE_FG: AtomicIsize = AtomicIsize::new(0);
static TRAY_MSG_HWND: AtomicIsize = AtomicIsize::new(0);
static PENDING_DIALOG_HWND: AtomicIsize = AtomicIsize::new(0);
static PENDING_DIALOG_TICKS: AtomicU32 = AtomicU32::new(0);

/// 仅对当前吸合的单个文件对话框进程按需挂定向 WinEventHook（平时 0 全系统 LOCATIONCHANGE 噪声！）
unsafe fn install_dialog_hooks(dlg: HWND) {
    let mut pid: u32 = 0;
    let tid = GetWindowThreadProcessId(dlg, Some(&mut pid));
    if pid == 0 {
        return;
    }
    if DLG_HOOK_PID.load(Ordering::Relaxed) == pid && DLG_LOC_HOOK.load(Ordering::Relaxed) != 0 {
        return;
    }
    uninstall_dialog_hooks();
    DLG_HOOK_PID.store(pid, Ordering::Relaxed);
    let h1 = SetWinEventHook(
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_DESTROY,
        None,
        Some(win_event_proc),
        pid,
        tid,
        WINEVENT_OUTOFCONTEXT,
    );
    let h2 = SetWinEventHook(
        EVENT_OBJECT_HIDE,
        EVENT_OBJECT_HIDE,
        None,
        Some(win_event_proc),
        pid,
        tid,
        WINEVENT_OUTOFCONTEXT,
    );
    let h3 = SetWinEventHook(
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_LOCATIONCHANGE,
        None,
        Some(win_event_proc),
        pid,
        tid,
        WINEVENT_OUTOFCONTEXT,
    );
    let h4 = SetWinEventHook(
        EVENT_SYSTEM_MOVESIZEEND,
        EVENT_SYSTEM_MOVESIZEEND,
        None,
        Some(win_event_proc),
        pid,
        tid,
        WINEVENT_OUTOFCONTEXT,
    );
    DLG_DESTROY_HOOK.store(h1.0 as isize, Ordering::Relaxed);
    DLG_HIDE_HOOK.store(h2.0 as isize, Ordering::Relaxed);
    DLG_LOC_HOOK.store(h3.0 as isize, Ordering::Relaxed);
    DLG_MOVE_HOOK.store(h4.0 as isize, Ordering::Relaxed);
}

unsafe fn uninstall_dialog_hooks() {
    for slot in [
        &DLG_DESTROY_HOOK,
        &DLG_HIDE_HOOK,
        &DLG_LOC_HOOK,
        &DLG_MOVE_HOOK,
    ] {
        let raw = slot.swap(0, Ordering::Relaxed);
        if raw != 0 {
            let _ = UnhookWinEvent(HWINEVENTHOOK(raw as *mut _));
        }
    }
    DLG_HOOK_PID.store(0, Ordering::Relaxed);
}

pub fn register_launcher_hwnd(hwnd: isize) {
    LAUNCHER_HWND.store(hwnd, Ordering::SeqCst);
}

pub fn register_dockbar_hwnd(hwnd: isize) {
    DOCKBAR_HWND.store(hwnd, Ordering::SeqCst);
}

pub fn set_double_ctrl_ms(ms: u64) {
    DOUBLE_CTRL_MS.store(ms.clamp(150, 800), Ordering::SeqCst);
}

/// 将配置中的自动联动总开关 + 已启用联动的文件管理器进程列表同步给后台钩子线程
pub fn sync_auto_switch_config(cfg: &AppConfig) {
    AUTO_SWITCH_ENABLED.store(cfg.enable_auto_switch, Ordering::SeqCst);
    let mut procs = Vec::new();
    for fm in &cfg.file_managers {
        if fm.auto_switch {
            let pname = fm.process_name_lower();
            if !pname.is_empty() && !procs.contains(&pname) {
                procs.push(pname);
            }
        }
    }
    if let Ok(mut guard) = auto_switch_targets().write() {
        guard.explorer = cfg.explorer_auto_switch;
        guard.process_names = procs;
    }
}

pub fn active_dialog_hwnd() -> isize {
    ACTIVE_DIALOG_HWND.load(Ordering::SeqCst)
}

pub(crate) fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn is_own_window(hwnd: HWND) -> bool {
    let raw = hwnd.0 as isize;
    if raw == 0 {
        return false;
    }
    raw == LAUNCHER_HWND.load(Ordering::SeqCst) || raw == DOCKBAR_HWND.load(Ordering::SeqCst)
}

/// 启动后台 Win32 系统桥接线程（双击 Ctrl 钩子 + 文件对话框监听 + 系统托盘）
pub fn start_win32_bridge(tx: Sender<AppEvent>, double_ctrl_ms: u64) {
    let _ = EVENT_TX.set(tx);
    set_double_ctrl_ms(double_ctrl_ms);

    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        // 1. 注册隐藏消息窗口 + 系统托盘图标
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls_name = to_wide("QuickJumpTrayMsgWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let tray_hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(cls_name.as_ptr()),
            PCWSTR(to_wide("QuickJumpTray").as_ptr()),
            Default::default(),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap_or_default();

        TRAY_MSG_HWND.store(tray_hwnd.0 as isize, Ordering::SeqCst);
        // 仅向普通权限进程放行无害的 WM_WAKE_LAUNCHER（桌面快捷方式唤醒用），绝不放行 WM_COMMAND
        let _ = ChangeWindowMessageFilterEx(tray_hwnd, WM_WAKE_LAUNCHER, MSGFLT_ALLOW, None);
        add_tray_icon(tray_hwnd);
        // 300ms 轻量定时检查对话框存活/位置兜底（非对话框窗口走零系统调用快路径，静置 0 CPU）
        SetTimer(Some(tray_hwnd), TIMER_DIALOG_WATCH, 300, None);

        // 2. 安装低级键盘钩子（检测纯双击 Ctrl 与 Ctrl+G）
        let kb_hook: HHOOK = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(low_level_keyboard_proc),
            Some(hinst.into()),
            0,
        )
        .unwrap_or_default();

        // 3. 常驻仅挂 1 个极轻前台切换事件（EVENT_SYSTEM_FOREGROUND）；
        // 位置变化/隐藏/销毁钩子仅在真正吸合文件对话框时定向挂载到该单进程，彻底消灭后台 1% CPU 垃圾事件风暴！
        let fg_hook: HWINEVENTHOOK = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        uninstall_dialog_hooks();
        if !kb_hook.is_invalid() {
            let _ = UnhookWindowsHookEx(kb_hook);
        }
        if !fg_hook.is_invalid() {
            let _ = UnhookWinEvent(fg_hook);
        }
        remove_tray_icon(tray_hwnd);
        CoUninitialize();
    });
}

unsafe fn add_tray_icon(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_ICON;
    let cx = GetSystemMetrics(SM_CXSMICON).max(16);
    let cy = GetSystemMetrics(SM_CYSMICON).max(16);
    nid.hIcon = load_app_icon(cx, cy);
    let tip = to_wide(if is_current_process_elevated() {
        "QuickJump v1.2 (管理员) - 双击 Ctrl 快速访问"
    } else {
        "QuickJump v1.2 - 双击 Ctrl 快速访问"
    });
    let copy_len = tip.len().min(nid.szTip.len());
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_LBUTTONUP {
                if let Some(tx) = EVENT_TX.get() {
                    let _ = tx.send(AppEvent::ToggleLauncher);
                }
            } else if event == WM_RBUTTONUP {
                show_tray_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_WAKE_LAUNCHER => {
            if let Some(tx) = EVENT_TX.get() {
                let _ = tx.send(AppEvent::ToggleLauncher);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as usize;
            match cmd {
                MENU_OPEN_LAUNCHER => {
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::ToggleLauncher);
                    }
                }
                MENU_OPEN_SETTINGS => {
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::OpenSettings);
                    }
                }
                MENU_RELOAD_CONFIG => {
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::ReloadConfig);
                    }
                }
                MENU_REBUILD_INDEX => {
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::RebuildIndex);
                    }
                }
                MENU_TOGGLE_AUTOSTART => {
                    let enabled = is_autostart_enabled();
                    let _ = set_autostart(!enabled);
                }
                MENU_EXIT => {
                    remove_tray_icon(hwnd);
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::Quit);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_DIALOG_WATCH {
                poll_active_dialog_health();
            } else if wparam.0 == TIMER_DIALOG_FAST_PROBE {
                tick_fast_dialog_probe();
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_ENDSESSION => {
            remove_tray_icon(hwnd);
            if let Some(tx) = EVENT_TX.get() {
                let _ = tx.send(AppEvent::Quit);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let autostart_flag = if is_autostart_enabled() {
        MF_CHECKED
    } else {
        MF_UNCHECKED
    };

    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_OPEN_LAUNCHER,
        PCWSTR(to_wide("打开快速访问 (双击 Ctrl)").as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_OPEN_SETTINGS,
        PCWSTR(to_wide("打开设置面板").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_RELOAD_CONFIG,
        PCWSTR(to_wide("重新加载配置").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_REBUILD_INDEX,
        PCWSTR(to_wide("重建文件索引").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | autostart_flag,
        MENU_TOGGLE_AUTOSTART,
        PCWSTR(to_wide("开机自启").as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_EXIT,
        PCWSTR(to_wide("退出 QuickJump").as_ptr()),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode as u16;
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        let is_ctrl = vk == VK_LCONTROL.0 || vk == VK_RCONTROL.0 || vk == VK_CONTROL.0;

        if is_ctrl {
            if is_down {
                if !CTRL_IS_DOWN {
                    CTRL_IS_DOWN = true;
                    OTHER_KEY_PRESSED = false;
                }
            } else if is_up {
                if CTRL_IS_DOWN {
                    CTRL_IS_DOWN = false;
                    if !OTHER_KEY_PRESSED {
                        let now = Instant::now();
                        let threshold = Duration::from_millis(DOUBLE_CTRL_MS.load(Ordering::Relaxed));
                        if let Some(prev) = LAST_CLEAN_CTRL_UP {
                            if now.duration_since(prev) <= threshold {
                                LAST_CLEAN_CTRL_UP = None;
                                if let Some(tx) = EVENT_TX.get() {
                                    let _ = tx.send(AppEvent::ToggleLauncher);
                                }
                            } else {
                                LAST_CLEAN_CTRL_UP = Some(now);
                            }
                        } else {
                            LAST_CLEAN_CTRL_UP = Some(now);
                        }
                    } else {
                        LAST_CLEAN_CTRL_UP = None;
                    }
                    OTHER_KEY_PRESSED = false;
                }
            }
        } else if is_down {
            if CTRL_IS_DOWN {
                OTHER_KEY_PRESSED = true;
                LAST_CLEAN_CTRL_UP = None;

                // 在文件对话框激活时，按 Ctrl+G 快速展开对话框底部吸合栏
                if vk == VK_G.0 {
                    let dlg = ACTIVE_DIALOG_HWND.load(Ordering::SeqCst);
                    if dlg != 0 && IsWindow(Some(HWND(dlg as *mut _))).as_bool() {
                        let fg = GetForegroundWindow();
                        if fg.0 as isize == dlg || is_own_window(fg) {
                            if let Some(tx) = EVENT_TX.get() {
                                let _ = tx.send(AppEvent::ExpandDockBar);
                            }
                        }
                    }
                }
            } else {
                // 非 Ctrl 键按下会打断两次 Ctrl 的连续性
                LAST_CLEAN_CTRL_UP = None;
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 判定窗口是否为任务栏 / Alt+Tab / 开始菜单 / 缩略图预览等瞬态壳层窗口
/// 用户从文件对话框通过点击任务栏、Alt+Tab 或 Win+E 切到 Explorer/Arke 时，焦点会先短暂落到这些窗口
unsafe fn is_shell_transient_window(hwnd: HWND) -> bool {
    let cls = get_class_name(hwnd);
    matches!(
        cls.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "TaskListThumbnailWnd"
            | "MSTaskSwWClass"
            | "MSTaskListWClass"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Windows.UI.Core.CoreWindow"
            | "Progman"
            | "WorkerW"
    )
}

unsafe fn take_recent_valid_dialog(max_age_ms: u64) -> isize {
    let dlg = RECENT_DIALOG_HWND.load(Ordering::SeqCst);
    if dlg == 0 {
        return 0;
    }
    let ts = RECENT_DIALOG_TS_MS.load(Ordering::SeqCst);
    if now_epoch_ms().saturating_sub(ts) > max_age_ms {
        RECENT_DIALOG_HWND.store(0, Ordering::SeqCst);
        return 0;
    }
    let h = HWND(dlg as *mut _);
    if IsWindow(Some(h)).as_bool() && IsWindowVisible(h).as_bool() {
        dlg
    } else {
        RECENT_DIALOG_HWND.store(0, Ordering::SeqCst);
        0
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }

    match event {
        EVENT_SYSTEM_FOREGROUND => {
            if is_own_window(hwnd) {
                return;
            }
            // 用户切到其他软件时，自动收起全局快速访问悬浮窗（原生拖放进行中除外）
            let launcher_raw = LAUNCHER_HWND.load(Ordering::SeqCst);
            if !DRAG_IN_FLIGHT.load(Ordering::SeqCst)
                && launcher_raw != 0
                && is_hwnd_visible(launcher_raw)
            {
                if let Some(tx) = EVENT_TX.get() {
                    let _ = tx.send(AppEvent::HideLauncher);
                }
            }
            // 现代 IFileOpenDialog 在 EVENT_SYSTEM_FOREGROUND 触发瞬间往往尚未完成可见性/DUI 子控件初始化，
            // 若此刻判定尚未就绪，绝不可缓存锁死，而是启动 25ms 短脉冲探测，在对话框显现瞬间（0~25ms）立刻秒吸合！
            if is_file_dialog(hwnd) {
                stop_fast_dialog_probe();
                LAST_POLLED_IDLE_FG.store(hwnd.0 as isize, Ordering::Relaxed);
                attach_dialog(hwnd);
            } else if get_class_name(hwnd) == "#32770" {
                let prev = ACTIVE_DIALOG_HWND.swap(0, Ordering::SeqCst);
                if prev != 0 {
                    uninstall_dialog_hooks();
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::DialogDetached);
                    }
                }
                LAST_POLLED_IDLE_FG.store(0, Ordering::Relaxed);
                start_fast_dialog_probe(hwnd);
            } else {
                stop_fast_dialog_probe();
                let prev = ACTIVE_DIALOG_HWND.swap(0, Ordering::SeqCst);
                if prev != 0 {
                    uninstall_dialog_hooks();
                }
                let matched_fm = match_auto_switch_manager(hwnd);
                let is_shell = matched_fm.is_none() && is_shell_transient_window(hwnd);

                if AUTO_SWITCH_ENABLED.load(Ordering::SeqCst) && matched_fm.is_some() {
                    // 后台静默模式：不抢前台、不弹任何提示！
                    // 先隐藏吸合栏（因为用户现在在看已启用联动的文件管理器），同时保持 RECENT_DIALOG_HWND 存活，
                    // 后台立刻静默同步一次，且后续在管理器里继续翻子目录时定时器会自动静默跟随！
                    if prev != 0 {
                        if let Some(tx) = EVENT_TX.get() {
                            let _ = tx.send(AppEvent::DialogDetached);
                        }
                    }
                    let target_dlg = if prev != 0 {
                        prev
                    } else {
                        take_recent_valid_dialog(600_000)
                    };
                    if target_dlg != 0 {
                        trigger_silent_bg_sync(target_dlg, hwnd, matched_fm.unwrap(), true);
                    }
                } else if is_shell {
                    // 点任务栏/Alt+Tab 时仅隐藏吸合栏，保留 RECENT_DIALOG_HWND 等待落到目标文件管理器
                    if prev != 0 {
                        if let Some(tx) = EVENT_TX.get() {
                            let _ = tx.send(AppEvent::DialogDetached);
                        }
                    }
                } else {
                    // 切去了普通其他软件（微信/浏览器等）：清空记忆，绝不误劫持旧对话框
                    RECENT_DIALOG_HWND.store(0, Ordering::SeqCst);
                    clear_last_silent_synced();
                    if prev != 0 {
                        if let Some(tx) = EVENT_TX.get() {
                            let _ = tx.send(AppEvent::DialogDetached);
                        }
                    }
                }
            }
        }
        EVENT_OBJECT_LOCATIONCHANGE | EVENT_SYSTEM_MOVESIZEEND => {
            if id_object != 0 {
                return;
            }
            let cur = ACTIVE_DIALOG_HWND.load(Ordering::SeqCst);
            if cur != 0 && hwnd.0 as isize == cur {
                if let Some(rect) = get_window_screen_rect(hwnd) {
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::DialogMoved {
                            dialog_hwnd: cur,
                            rect,
                        });
                    }
                }
            }
        }
        EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE => {
            if id_object != 0 {
                return;
            }
            let cur = ACTIVE_DIALOG_HWND.load(Ordering::SeqCst);
            if cur != 0 && hwnd.0 as isize == cur {
                ACTIVE_DIALOG_HWND.store(0, Ordering::SeqCst);
                LAST_POLLED_IDLE_FG.store(0, Ordering::Relaxed);
                uninstall_dialog_hooks();
                if RECENT_DIALOG_HWND.load(Ordering::SeqCst) == cur {
                    RECENT_DIALOG_HWND.store(0, Ordering::SeqCst);
                }
                if let Some(tx) = EVENT_TX.get() {
                    let _ = tx.send(AppEvent::DialogDetached);
                }
            }
        }
        _ => {}
    }
}

unsafe fn start_fast_dialog_probe(hwnd: HWND) {
    let raw = hwnd.0 as isize;
    if raw == 0 || ACTIVE_DIALOG_HWND.load(Ordering::SeqCst) == raw {
        return;
    }
    if PENDING_DIALOG_HWND.load(Ordering::Relaxed) == raw {
        return;
    }
    PENDING_DIALOG_HWND.store(raw, Ordering::Relaxed);
    PENDING_DIALOG_TICKS.store(0, Ordering::Relaxed);
    let tray = TRAY_MSG_HWND.load(Ordering::Relaxed);
    if tray != 0 {
        SetTimer(Some(HWND(tray as *mut _)), TIMER_DIALOG_FAST_PROBE, 25, None);
    }
}

unsafe fn stop_fast_dialog_probe() {
    PENDING_DIALOG_HWND.store(0, Ordering::Relaxed);
    PENDING_DIALOG_TICKS.store(0, Ordering::Relaxed);
    let tray = TRAY_MSG_HWND.load(Ordering::Relaxed);
    if tray != 0 {
        let _ = KillTimer(Some(HWND(tray as *mut _)), TIMER_DIALOG_FAST_PROBE);
    }
}

unsafe fn tick_fast_dialog_probe() {
    let pending_raw = PENDING_DIALOG_HWND.load(Ordering::Relaxed);
    if pending_raw == 0 {
        stop_fast_dialog_probe();
        return;
    }
    let h = HWND(pending_raw as *mut _);
    if !IsWindow(Some(h)).as_bool() || ACTIVE_DIALOG_HWND.load(Ordering::SeqCst) == pending_raw {
        stop_fast_dialog_probe();
        return;
    }
    if is_file_dialog(h) && GetForegroundWindow() == h {
        if let Some(r) = get_window_screen_rect(h) {
            if r.width() >= 200 && r.height() >= 150 {
                stop_fast_dialog_probe();
                LAST_POLLED_IDLE_FG.store(pending_raw, Ordering::Relaxed);
                attach_dialog(h);
                return;
            }
        }
    }
    let ticks = PENDING_DIALOG_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    // 最多探测 80 次（2.0 秒）：若为普通弹窗（如确认框 #32770），超时停表并缓存进省电快路径，恢复 0 CPU
    if ticks >= 80 {
        stop_fast_dialog_probe();
        LAST_POLLED_IDLE_FG.store(pending_raw, Ordering::Relaxed);
    }
}

unsafe fn attach_dialog(hwnd: HWND) {
    let Some(rect) = get_window_screen_rect(hwnd) else {
        start_fast_dialog_probe(hwnd);
        return;
    };
    if rect.width() < 200 || rect.height() < 150 {
        start_fast_dialog_probe(hwnd);
        return;
    }
    let dlg_raw = hwnd.0 as isize;
    ACTIVE_DIALOG_HWND.store(dlg_raw, Ordering::SeqCst);
    RECENT_DIALOG_HWND.store(dlg_raw, Ordering::SeqCst);
    RECENT_DIALOG_TS_MS.store(now_epoch_ms(), Ordering::SeqCst);
    install_dialog_hooks(hwnd);

    // 0ms 零阻塞：立即用上次缓存的 Explorer 目录发出吸合事件（绝不卡死键盘/窗口钩子线程！）
    let cached = CACHED_EXPLORER_DIRS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map(|v| v.clone())
        .unwrap_or_default();
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send(AppEvent::DialogAttached {
            dialog_hwnd: dlg_raw,
            rect,
            explorer_dirs: cached,
        });
    }

    // 后台独立 STA 线程异步刷新当前已打开的 Explorer 目录，刷新完静默热更新候选列表
    std::thread::spawn(move || {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let fresh = get_open_explorer_folders();
        CoUninitialize();
        if let Ok(mut guard) = CACHED_EXPLORER_DIRS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
        {
            *guard = fresh.clone();
        }
        if ACTIVE_DIALOG_HWND.load(Ordering::SeqCst) == dlg_raw {
            if let Some(tx) = EVENT_TX.get() {
                let _ = tx.send(AppEvent::DialogDirsRefreshed {
                    dialog_hwnd: dlg_raw,
                    explorer_dirs: fresh,
                });
            }
        }
    });
}

unsafe fn poll_active_dialog_health() {
    let cur = ACTIVE_DIALOG_HWND.load(Ordering::SeqCst);
    if cur == 0 {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || is_own_window(fg) {
            return;
        }
        let fg_raw = fg.0 as isize;
        let recent_dlg = if AUTO_SWITCH_ENABLED.load(Ordering::SeqCst) {
            take_recent_valid_dialog(600_000)
        } else {
            0
        };

        // 极致静置省电快路径：无活跃对话框且无近期联动目标时，非对话框前台窗口未变化直接 0 syscall 返回！
        if recent_dlg == 0 && fg_raw == LAST_POLLED_IDLE_FG.load(Ordering::Relaxed) {
            return;
        }

        if is_file_dialog(fg) {
            stop_fast_dialog_probe();
            LAST_POLLED_IDLE_FG.store(fg_raw, Ordering::Relaxed);
            attach_dialog(fg);
        } else if get_class_name(fg) == "#32770" {
            // 正在初始化的 #32770 绝不能写入 LAST_POLLED_IDLE_FG 锁死，交给 25ms 短脉冲探测接管！
            start_fast_dialog_probe(fg);
        } else {
            LAST_POLLED_IDLE_FG.store(fg_raw, Ordering::Relaxed);
            if recent_dlg != 0 {
                if let Some(matched) = match_auto_switch_manager(fg) {
                    // 用户停留在已启用联动的文件管理器中继续翻目录/切标签时，后台实时静默同步给后台文件对话框！
                    trigger_silent_bg_sync(recent_dlg, fg, matched, false);
                }
            }
        }
        return;
    }

    let dlg_hwnd = HWND(cur as *mut _);
    if !IsWindow(Some(dlg_hwnd)).as_bool() || !IsWindowVisible(dlg_hwnd).as_bool() {
        ACTIVE_DIALOG_HWND.store(0, Ordering::SeqCst);
        LAST_POLLED_IDLE_FG.store(0, Ordering::Relaxed);
        uninstall_dialog_hooks();
        if RECENT_DIALOG_HWND.load(Ordering::SeqCst) == cur {
            RECENT_DIALOG_HWND.store(0, Ordering::SeqCst);
        }
        if let Some(tx) = EVENT_TX.get() {
            let _ = tx.send(AppEvent::DialogDetached);
        }
        return;
    }

    let fg = GetForegroundWindow();
    if fg != dlg_hwnd && !is_own_window(fg) {
        ACTIVE_DIALOG_HWND.store(0, Ordering::SeqCst);
        LAST_POLLED_IDLE_FG.store(0, Ordering::Relaxed);
        uninstall_dialog_hooks();
        if match_auto_switch_manager(fg).is_none() && !is_shell_transient_window(fg) {
            RECENT_DIALOG_HWND.store(0, Ordering::SeqCst);
        }
        if let Some(tx) = EVENT_TX.get() {
            let _ = tx.send(AppEvent::DialogDetached);
        }
    }
}

unsafe fn get_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = GetClassNameW(hwnd, &mut buf);
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

unsafe fn get_window_screen_rect(hwnd: HWND) -> Option<ScreenRect> {
    let mut r = RECT::default();
    // 优先用 DWMWA_EXTENDED_FRAME_BOUNDS 获取肉眼可见的真实边框（剔除 Win11 不可见阴影外边距）
    let dwm_ok = DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut r as *mut RECT as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .is_ok();
    if dwm_ok && r.right > r.left && r.bottom > r.top {
        return Some(ScreenRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        });
    }
    if GetWindowRect(hwnd, &mut r).is_ok() && r.right > r.left && r.bottom > r.top {
        Some(ScreenRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        })
    } else {
        None
    }
}

unsafe fn get_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(hwnd, &mut buf);
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// 精准判定窗口是否为支持可靠路径切换的 Windows「打开 / 另存为 / 选择文件夹」标准对话框
/// （只吸合标准 Win32 / MFC / Win11 对话框，跳过无控件树的 Qt 自绘框避免假吸合）
pub unsafe fn is_file_dialog(hwnd: HWND) -> bool {
    if !IsWindowVisible(hwnd).as_bool() {
        return false;
    }
    if get_class_name(hwnd) != "#32770" {
        return false;
    }

    struct Probe {
        has_shell_view: bool,
        has_dui_view: bool,
        has_combo_ex: bool,
        has_filename_edit: bool,
        has_ok_btn: bool,
    }
    let mut probe = Probe {
        has_shell_view: false,
        has_dui_view: false,
        has_combo_ex: false,
        has_filename_edit: false,
        has_ok_btn: false,
    };

    unsafe extern "system" fn enum_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let p = &mut *(lparam.0 as *mut Probe);
        let c = get_class_name(child);
        if c == "SHELLDLL_DefView" {
            p.has_shell_view = true;
        } else if c == "DUIViewWndClassName" {
            p.has_dui_view = true;
        } else if c == "ComboBoxEx32" {
            p.has_combo_ex = true;
        }
        BOOL(1)
    }

    let _ = EnumChildWindows(Some(hwnd), Some(enum_cb), LPARAM(&mut probe as *mut _ as isize));

    if GetDlgItem(Some(hwnd), 1148).is_ok() || GetDlgItem(Some(hwnd), 1152).is_ok() {
        probe.has_filename_edit = true;
    }
    if GetDlgItem(Some(hwnd), IDOK.0).is_ok() {
        probe.has_ok_btn = true;
    }

    (probe.has_dui_view && (probe.has_combo_ex || probe.has_filename_edit))
        || probe.has_shell_view
        || (probe.has_filename_edit && probe.has_combo_ex && probe.has_ok_btn)
}

/// 判定窗口是否属于用户在配置中勾选了「联动」的文件管理器（内置 Explorer 或自定义第三方管理器）
unsafe fn match_auto_switch_manager(hwnd: HWND) -> Option<MatchedFm> {
    let (exp_enabled, procs) = auto_switch_targets()
        .read()
        .map(|g| (g.explorer, g.process_names.clone()))
        .unwrap_or((true, Vec::new()));

    if exp_enabled && get_class_name(hwnd) == "CabinetWClass" {
        return Some(MatchedFm::Explorer);
    }
    if !procs.is_empty() {
        if let Some(exe) = get_window_process_exe_lower(hwnd) {
            if procs.iter().any(|p| p == &exe) {
                return Some(MatchedFm::Custom);
            }
        }
    }
    None
}

/// 获取指定窗口所属进程的可执行文件名（小写，例如 "arke.exe"）
unsafe fn get_window_process_exe_lower(hwnd: HWND) -> Option<String> {
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        return None;
    }
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        windows::core::PWSTR(buf.as_mut_ptr()),
        &mut len,
    )
    .is_ok();
    let _ = CloseHandle(handle);
    if !ok || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&full)
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
}

/// 从任意窗口标题、地址栏文本或路径控件字符串中提取候选 Windows 盘符/UNC 路径（用于第 2/3 级通用探测）
fn extract_candidate_paths(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let cleaned = raw.replace('/', "\\");
    let bytes = cleaned.as_bytes();

    // 1. 盘符路径（如 C:\Foo\Bar、D:\Tools\*.*、XYplorer - D:\Work\Proj）
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && bytes[i + 2] == b'\\'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let slice = &cleaned[i..];
            let end = slice
                .find(|c: char| matches!(c, '\r' | '\n' | '\t' | '|' | '"' | '<' | '>' | '*' | '?'))
                .unwrap_or(slice.len());
            let mut cand = slice[..end].trim();
            // 去掉常见窗口标题分隔后缀（如 " - XYplorer"、" — OneCommander"）
            for sep in [" - ", " — ", " – ", " [", " ("] {
                if let Some(pos) = cand.find(sep) {
                    if pos >= 3 {
                        cand = cand[..pos].trim();
                    }
                }
            }
            cand = cand.trim_end_matches(|c: char| matches!(c, ']' | ')' | '>' | ';' | ','));
            // 去掉 Total Commander 风格尾部通配符（若已被 * 截断则剩尾斜杠，正常化盘符根）
            let normalized = if cand.len() == 2 && cand.ends_with(':') {
                format!("{}\\", cand)
            } else if cand.len() > 3 {
                cand.trim_end_matches('\\').to_string()
            } else {
                cand.to_string()
            };
            if normalized.len() >= 3 && !out.contains(&normalized) {
                out.push(normalized);
            }
            i += 3;
            continue;
        }
        // 2. UNC 网络共享路径（如 \\nas\share\dir）
        if bytes[i] == b'\\' && bytes[i + 1] == b'\\' && bytes[i + 2].is_ascii_alphanumeric() {
            let slice = &cleaned[i..];
            let end = slice
                .find(|c: char| matches!(c, '\r' | '\n' | '\t' | '|' | '"' | '<' | '>' | '*' | '?'))
                .unwrap_or(slice.len());
            let mut cand = slice[..end].trim();
            for sep in [" - ", " — ", " – "] {
                if let Some(pos) = cand.find(sep) {
                    if pos >= 5 {
                        cand = cand[..pos].trim();
                    }
                }
            }
            let normalized = cand.trim_end_matches('\\').to_string();
            if normalized.matches('\\').count() >= 3 && !out.contains(&normalized) {
                out.push(normalized);
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

fn extract_existing_dir_from_text(raw: &str) -> Option<String> {
    for cand in extract_candidate_paths(raw) {
        if Path::new(&cand).is_dir() {
            return Some(cand);
        }
    }
    None
}

/// 从 IShellBrowser 提取当前浏览的实体目录路径（供单窗查询与全局枚举共用）
unsafe fn extract_shell_browser_path(browser: &IShellBrowser) -> Option<String> {
    let view = browser.QueryActiveShellView().ok()?;
    let folder_view = view.cast::<IFolderView>().ok()?;
    let persist = folder_view.GetFolder::<IPersistFolder2>().ok()?;
    let pidl = persist.GetCurFolder().ok()?;
    let mut buf = [0u16; 260];
    let ok = SHGetPathFromIDListW(pidl, &mut buf);
    CoTaskMemFree(Some(pidl as *const _));
    if !ok.as_bool() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let path = String::from_utf16_lossy(&buf[..len]);
    if !path.is_empty() && Path::new(&path).is_dir() {
        Some(path)
    } else {
        None
    }
}

/// 精准读取指定 Explorer 窗口（兼容 Win11 多标签页）当前激活标签的真实目录路径
unsafe fn get_explorer_folder_for_hwnd(explorer_hwnd: HWND) -> Option<String> {
    let shell_windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
    let count = shell_windows.Count().ok()?;
    let active_tab_hwnd = FindWindowExW(
        Some(explorer_hwnd),
        None,
        PCWSTR(to_wide("ShellTabWindowClass").as_ptr()),
        PCWSTR::null(),
    )
    .ok();

    let mut fallback_path: Option<String> = None;
    for i in 0..count {
        let var = windows::Win32::System::Variant::VARIANT::from(i);
        let Ok(disp) = shell_windows.Item(&var) else {
            continue;
        };
        let Ok(wb) = disp.cast::<IWebBrowser2>() else {
            continue;
        };
        let Ok(top_hwnd) = wb.HWND() else {
            continue;
        };
        if top_hwnd.0 != explorer_hwnd.0 as isize {
            continue;
        }
        let Ok(sp) = disp.cast::<IServiceProvider>() else {
            continue;
        };
        let Ok(browser) = sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else {
            continue;
        };
        let tab_matches = active_tab_hwnd
            .and_then(|t| browser.GetWindow().ok().map(|bw| bw == t))
            .unwrap_or(false);

        if let Some(path) = extract_shell_browser_path(&browser) {
            if tab_matches {
                return Some(path);
            }
            if fallback_path.is_none() {
                fallback_path = Some(path);
            }
        }
    }
    fallback_path
}

/// 标准化 Arke 面包屑首段盘符（如 "C:" 或 "DATA (D:)" -> "D:"）
fn normalize_drive_segment(seg: &str) -> String {
    let t = seg.trim();
    if t.len() == 2 && t.as_bytes()[0].is_ascii_alphabetic() && t.as_bytes()[1] == b':' {
        return t.to_string();
    }
    if let (Some(l), Some(r)) = (t.rfind('('), t.rfind(')')) {
        if r > l + 1 {
            let inner = t[l + 1..r].trim();
            if inner.len() == 2
                && inner.as_bytes()[0].is_ascii_alphabetic()
                && inner.as_bytes()[1] == b':'
            {
                return inner.to_string();
            }
        }
    }
    t.to_string()
}

/// 第 2 级通用探测（UIA 地址栏）：覆盖 Arke、Files App、OneCommander、Directory Opus 等现代文件管理器
unsafe fn get_custom_fm_folder_via_uia(fm_hwnd: HWND) -> Option<String> {
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL).ok()?;
    let root = uia.ElementFromHandle(fm_hwnd).ok()?;

    // 2a. 扫描地址栏 ToolBar 的面包屑节点（Arke / Files App 等：ToolBar -> Hyperlink/Button 拼接）
    let tb_cond = uia
        .CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &windows::Win32::System::Variant::VARIANT::from(UIA_ToolBarControlTypeId.0),
        )
        .ok()?;
    if let Ok(toolbars) = root.FindAll(TreeScope_Descendants, &tb_cond) {
        let tb_count = toolbars.Length().unwrap_or(0).min(24);
        let link_cond = uia
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &windows::Win32::System::Variant::VARIANT::from(UIA_HyperlinkControlTypeId.0),
            )
            .ok();
        let btn_cond = uia
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &windows::Win32::System::Variant::VARIANT::from(UIA_ButtonControlTypeId.0),
            )
            .ok();

        for i in 0..tb_count {
            let Ok(tb) = toolbars.GetElement(i) else {
                continue;
            };
            let tb_name = tb.CurrentName().map(|b| b.to_string()).unwrap_or_default();
            // 若 ToolBar 自身名称已经带完整路径（如 "地址: D:\Work"），直接命中
            if let Some(dir) = extract_existing_dir_from_text(&tb_name) {
                return Some(dir);
            }
            let low = tb_name.to_lowercase();
            if !low.contains("地址")
                && !low.contains("address")
                && !low.contains("path")
                && !low.contains("location")
                && !low.contains("位址")
                && !low.contains("breadcrumb")
            {
                continue;
            }
            // 先试 Hyperlink（Arke），再试 Button（Files App / WinUI 面包屑）
            for cond_opt in [&link_cond, &btn_cond] {
                let Some(cond) = cond_opt.as_ref() else {
                    continue;
                };
                let Ok(items) = tb.FindAll(TreeScope_Children, cond) else {
                    continue;
                };
                let lcount = items.Length().unwrap_or(0).min(48);
                let mut parts: Vec<String> = Vec::new();
                for j in 0..lcount {
                    if let Ok(el) = items.GetElement(j) {
                        if let Ok(bstr) = el.CurrentName() {
                            let s = bstr.to_string();
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                if parts.is_empty() {
                                    parts.push(normalize_drive_segment(trimmed));
                                } else {
                                    parts.push(trimmed.to_string());
                                }
                            }
                        }
                    }
                }
                if !parts.is_empty() {
                    let candidate = if parts.len() == 1 && parts[0].ends_with(':') {
                        format!("{}\\", parts[0])
                    } else {
                        parts.join("\\")
                    };
                    if Path::new(&candidate).is_dir() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    // 2b. 扫描 Edit / ComboBox 路径框（OneCommander / Directory Opus / Files 地址输入框等）
    for ctrl_type in [UIA_EditControlTypeId, UIA_ComboBoxControlTypeId] {
        let Ok(cond) = uia.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &windows::Win32::System::Variant::VARIANT::from(ctrl_type.0),
        ) else {
            continue;
        };
        let Ok(elems) = root.FindAll(TreeScope_Descendants, &cond) else {
            continue;
        };
        let count = elems.Length().unwrap_or(0).min(32);
        let mut fallback_dir: Option<String> = None;
        for i in 0..count {
            let Ok(el) = elems.GetElement(i) else {
                continue;
            };
            let el_name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
            let is_addr_hint = {
                let low = el_name.to_lowercase();
                low.contains("地址")
                    || low.contains("address")
                    || low.contains("path")
                    || low.contains("location")
                    || low.contains("位址")
            };
            let val_str = el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()
                .and_then(|vp| vp.CurrentValue().ok())
                .map(|b| b.to_string())
                .unwrap_or_default();

            let found = extract_existing_dir_from_text(&val_str)
                .or_else(|| extract_existing_dir_from_text(&el_name));
            if let Some(dir) = found {
                if is_addr_hint {
                    return Some(dir);
                }
                if fallback_dir.is_none() {
                    fallback_dir = Some(dir);
                }
            }
        }
        if fallback_dir.is_some() {
            return fallback_dir;
        }
    }

    None
}

/// 第 3 级通用探测（窗口标题 + Win32 可见子控件）：覆盖 Total Commander / XYplorer / Double Commander / FreeCommander / Q-Dir 等
unsafe fn get_custom_fm_folder_via_win32(fm_hwnd: HWND) -> Option<String> {
    // 3a. 窗口标题直取（极快且覆盖 XYplorer / 部分经典管理器）
    let title = get_window_title(fm_hwnd);
    if let Some(dir) = extract_existing_dir_from_text(&title) {
        return Some(dir);
    }

    // 3b. 遍历可见子控件文本（TPathPanel / Edit / Static / ComboBox 等）
    let mut found: Option<String> = None;
    unsafe extern "system" fn enum_child(child: HWND, lp: LPARAM) -> BOOL {
        if !IsWindowVisible(child).as_bool() {
            return BOOL(1);
        }
        let out = &mut *(lp.0 as *mut Option<String>);
        let txt = get_window_title(child);
        if let Some(dir) = extract_existing_dir_from_text(&txt) {
            *out = Some(dir);
            return BOOL(0);
        }
        let cls = get_class_name(child);
        if cls.eq_ignore_ascii_case("Edit")
            || cls.contains("PathPanel")
            || cls.contains("Path")
            || cls.eq_ignore_ascii_case("Static")
        {
            let e_txt = get_edit_text(child);
            if let Some(dir) = extract_existing_dir_from_text(&e_txt) {
                *out = Some(dir);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let _ = EnumChildWindows(
        Some(fm_hwnd),
        Some(enum_child),
        LPARAM(&mut found as *mut _ as isize),
    );
    found
}

/// 自定义第三方文件管理器统一 2+3 级目录读取入口（先 UIA，后标题/Win32 子控件）
unsafe fn get_custom_fm_folder_for_hwnd(fm_hwnd: HWND) -> Option<String> {
    get_custom_fm_folder_via_uia(fm_hwnd).or_else(|| get_custom_fm_folder_via_win32(fm_hwnd))
}

/// 枚举当前所有可见且已启用联动的第三方文件管理器窗口目录（并入吸合栏「已打开」列表）
unsafe fn get_open_custom_fm_folders(enabled_procs: &[String]) -> Vec<String> {
    if enabled_procs.is_empty() {
        return Vec::new();
    }
    struct EnumCtx<'a> {
        procs: &'a [String],
        hwnds: Vec<HWND>,
    }
    let mut ctx = EnumCtx {
        procs: enabled_procs,
        hwnds: Vec::new(),
    };
    unsafe extern "system" fn enum_cb(h: HWND, lp: LPARAM) -> BOOL {
        if IsWindowVisible(h).as_bool() {
            let ctx = &mut *(lp.0 as *mut EnumCtx);
            if let Some(exe) = get_window_process_exe_lower(h) {
                if ctx.procs.iter().any(|p| p == &exe) {
                    ctx.hwnds.push(h);
                }
            }
        }
        BOOL(1)
    }
    let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut _ as isize));

    let mut dirs = Vec::new();
    for h in ctx.hwnds {
        if let Some(dir) = get_custom_fm_folder_for_hwnd(h) {
            if !dirs.iter().any(|d: &String| d.eq_ignore_ascii_case(&dir)) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

fn clear_last_silent_synced() {
    if let Ok(mut guard) = LAST_SILENT_SYNCED
        .get_or_init(|| Mutex::new((0, String::new())))
        .lock()
    {
        *guard = (0, String::new());
    }
}

/// 加载同目录下的轻量定向钩子 quick_jump_hook.dll（一次加载复用）
fn get_hook_dll() -> Option<(HMODULE, HOOKPROC, u32)> {
    let cached = *HOOK_DLL_ENTRY.get_or_init(|| unsafe {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))?;
        let candidates = [
            exe_dir.join("quick_jump_hook.dll"),
            exe_dir.join(r"..\..\hook_dll\target\release\quick_jump_hook.dll"),
        ];
        let dll_path = candidates.into_iter().find(|p| p.exists())?;
        let wide = to_wide(&dll_path.to_string_lossy());
        let hmod = LoadLibraryW(PCWSTR(wide.as_ptr())).ok()?;
        let proc_raw = GetProcAddress(hmod, PCSTR(b"QuickJumpCallWndProc\0".as_ptr()))?;
        let nav_msg = RegisterWindowMessageW(PCWSTR(to_wide("QuickJump_BrowseObject_v1").as_ptr()));
        if nav_msg == 0 {
            return None;
        }
        Some((hmod.0 as isize, proc_raw as usize, nav_msg))
    });
    cached.map(|(h, p, msg)| unsafe {
        let proc: HOOKPROC = Some(std::mem::transmute(p));
        (HMODULE(h as *mut _), proc, msg)
    })
}

/// 检测目标进程是否为 32 位 WOW64 进程（供定向 Hook 自动分发到 32 位中继器还是 64 位进程内 DLL）
unsafe fn is_process_32bit_wow64(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
        return false;
    };
    let mut is_wow64 = BOOL(0);
    let ok = IsWow64Process(h, &mut is_wow64).is_ok();
    let _ = CloseHandle(h);
    ok && is_wow64.as_bool()
}

fn find_hook32_helper() -> Option<std::path::PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))?;
    let candidates = [
        exe_dir.join("quick-jump-hook32.exe"),
        exe_dir.join(r"..\..\hook_dll\target\i686-pc-windows-msvc\release\quick-jump-hook32.exe"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

/// 核心定向 Hook 瞬跳（64 位 + 32 位 WOW64 老软件全通！）：
/// - 64 位对话框：进程内直接挂 3ms WH_CALLWNDPROC 调 `IShellBrowser::BrowseObject`；
/// - 32 位对话框：按需拉起 107 KB `quick-jump-hook32.exe` 挂 32 位 `quick_jump_hook_x86.dll` 瞬跳后即退（平时 0 常驻内存）！
/// 0 闪烁、不碰文件名、不碰剪贴板、不抢焦点、打开/另存为/选择文件夹全通！
unsafe fn switch_dialog_path_via_hook(dlg: HWND, dir_str: &str) -> bool {
    let _nav_guard = HOOK_NAV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut dlg_pid: u32 = 0;
    let dlg_tid = GetWindowThreadProcessId(dlg, Some(&mut dlg_pid));
    if dlg_tid == 0 {
        return false;
    }
    let is_32bit = is_process_32bit_wow64(dlg_pid);
    let hwnd_u32 = dlg.0 as usize as u32;

    const SHMEM_SIZE: usize = 4096;
    let map_name = format!("Local\\QuickJump_Nav_{:X}", hwnd_u32);
    let wide_map = to_wide(&map_name);

    // 管理员模式下为共享内存显式赋当前用户 Medium-IL 标签，保证普通权限应用（浏览器/微信/编辑器）的对话框仍能 0 闪烁瞬跳！
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: BOOL(0),
    };
    let sa_ptr = if is_current_process_elevated() {
        if let Some(sid) = current_user_sid() {
            let sddl = to_wide(&format!("D:(A;;GA;;;BA)(A;;GA;;;{})S:(ML;;NW;;;ME)", sid));
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
                && !sd.0.is_null()
            {
                sa.lpSecurityDescriptor = sd.0;
                Some(&sa as *const SECURITY_ATTRIBUTES)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let map_res = CreateFileMappingW(
        INVALID_HANDLE_VALUE,
        sa_ptr,
        PAGE_READWRITE,
        0,
        SHMEM_SIZE as u32,
        PCWSTR(wide_map.as_ptr()),
    );
    if !sd.0.is_null() {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    let Ok(hmap) = map_res else {
        return false;
    };

    let view = MapViewOfFile(hmap, FILE_MAP_ALL_ACCESS, 0, 0, SHMEM_SIZE);
    if view.Value.is_null() {
        let _ = CloseHandle(hmap);
        return false;
    }

    let wide_path = to_wide(dir_str);
    let max_u16 = (SHMEM_SIZE - 8) / 2;
    let copy_len = wide_path.len().min(max_u16);
    let base = view.Value as *mut u8;
    *(base as *mut u32) = 0; // status = 0
    *(base.add(4) as *mut u32) = copy_len as u32;
    std::ptr::copy_nonoverlapping(wide_path.as_ptr(), base.add(8) as *mut u16, copy_len);

    let mut ok = false;
    if is_32bit {
        if let Some(helper) = find_hook32_helper() {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = Command::new(helper)
                .arg(format!("{:X}", hwnd_u32))
                .arg(dlg_tid.to_string())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            ok = *(base as *const u32) == 1;
        }
    } else if let Some((hmod, hook_proc, nav_msg)) = get_hook_dll() {
        if let Ok(hook) = SetWindowsHookExW(
            WH_CALLWNDPROC,
            hook_proc,
            Some(HINSTANCE(hmod.0)),
            dlg_tid,
        ) {
            let mut _res: usize = 0;
            let _ = SendMessageTimeoutW(
                dlg,
                nav_msg,
                WPARAM(dlg.0 as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                1500,
                Some(&mut _res),
            );
            ok = *(base as *const u32) == 1;
            let _ = UnhookWindowsHookEx(hook);
        }
    }

    let _ = UnmapViewOfFile(view);
    let _ = CloseHandle(hmap);
    ok
}

/// 后台静默跟随已启用联动的文件管理器导航：绝不把对话框弹到前台、绝不显示同步提示、绝不抢焦点！
unsafe fn trigger_silent_bg_sync(
    dlg_raw: isize,
    fm_hwnd: HWND,
    matched: MatchedFm,
    allow_retry: bool,
) {
    if BG_SYNC_IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let fm_raw = fm_hwnd.0 as isize;

    std::thread::spawn(move || {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let fm_h = HWND(fm_raw as *mut _);
        let dlg_h = HWND(dlg_raw as *mut _);

        let attempts = if allow_retry { 6 } else { 1 };
        let mut dir_opt: Option<String> = None;
        for i in 0..attempts {
            if allow_retry {
                std::thread::sleep(Duration::from_millis(if i == 0 { 35 } else { 90 }));
            }
            if !IsWindow(Some(fm_h)).as_bool() || !IsWindow(Some(dlg_h)).as_bool() {
                break;
            }
            dir_opt = match matched {
                MatchedFm::Explorer => get_explorer_folder_for_hwnd(fm_h),
                MatchedFm::Custom => get_custom_fm_folder_for_hwnd(fm_h),
            };
            if dir_opt.is_some() {
                break;
            }
        }
        CoUninitialize();

        if let Some(dir) = dir_opt {
            let norm = dir.trim_end_matches('\\').to_lowercase();
            let already_same = LAST_SILENT_SYNCED
                .get_or_init(|| Mutex::new((0, String::new())))
                .lock()
                .map(|g| g.0 == dlg_raw && g.1 == norm)
                .unwrap_or(false);

            if !already_same && IsWindow(Some(dlg_h)).as_bool() && IsWindowVisible(dlg_h).as_bool() {
                // 纯后台静默调用进程内 IShellBrowser::BrowseObject，绝不抢前台焦点！
                if switch_dialog_path_via_hook(dlg_h, &dir) {
                    if let Ok(mut g) = LAST_SILENT_SYNCED
                        .get_or_init(|| Mutex::new((0, String::new())))
                        .lock()
                    {
                        *g = (dlg_raw, norm);
                    }
                    RECENT_DIALOG_TS_MS.store(now_epoch_ms(), Ordering::SeqCst);
                    if let Some(tx) = EVENT_TX.get() {
                        let _ = tx.send(AppEvent::DialogAutoSwitched(dir));
                    }
                }
            }
        }

        BG_SYNC_IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}

/// 枚举当前所有已打开且启用「联动」的文件管理器窗口目录（Explorer + 已勾选联动的自定义第三方管理器）
pub fn get_open_explorer_folders() -> Vec<String> {
    let (exp_enabled, procs) = auto_switch_targets()
        .read()
        .map(|g| (g.explorer, g.process_names.clone()))
        .unwrap_or((true, Vec::new()));

    let mut dirs = Vec::new();
    unsafe {
        if exp_enabled {
            if let Ok(shell_windows) =
                CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_ALL)
            {
                if let Ok(count) = shell_windows.Count() {
                    for i in 0..count {
                        let var = windows::Win32::System::Variant::VARIANT::from(i);
                        let Ok(disp) = shell_windows.Item(&var) else {
                            continue;
                        };
                        let Ok(sp) = disp.cast::<IServiceProvider>() else {
                            continue;
                        };
                        let Ok(browser) = sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else {
                            continue;
                        };
                        if let Some(path) = extract_shell_browser_path(&browser) {
                            if !dirs.iter().any(|d: &String| d.eq_ignore_ascii_case(&path)) {
                                dirs.push(path);
                            }
                        }
                    }
                }
            }
        }

        for custom_dir in get_open_custom_fm_folders(&procs) {
            if !dirs.iter().any(|d: &String| d.eq_ignore_ascii_case(&custom_dir)) {
                dirs.push(custom_dir);
            }
        }
    }
    dirs
}

/// 在文件对话框中定位文件名输入 Edit 控件（同时兼容现代 IFileDialog 与老式 #32770）
unsafe fn find_dialog_filename_edit(dialog_hwnd: HWND) -> Option<HWND> {
    // 1. 现代对话框：ComboBoxEx32 -> ComboBox -> Edit
    if let Ok(combo_ex) = FindWindowExW(
        Some(dialog_hwnd),
        None,
        PCWSTR(to_wide("ComboBoxEx32").as_ptr()),
        PCWSTR::null(),
    ) {
        if let Ok(combo) = FindWindowExW(
            Some(combo_ex),
            None,
            PCWSTR(to_wide("ComboBox").as_ptr()),
            PCWSTR::null(),
        ) {
            if let Ok(edit) = FindWindowExW(
                Some(combo),
                None,
                PCWSTR(to_wide("Edit").as_ptr()),
                PCWSTR::null(),
            ) {
                return Some(edit);
            }
        }
    }

    // 2. 老式对话框控件 ID 1148 (ComboBoxEx32/ComboBox/Edit) 或 1152 (Edit)
    for id in [1148, 1152] {
        if let Ok(ctrl) = GetDlgItem(Some(dialog_hwnd), id) {
            let cls = get_class_name(ctrl);
            if cls.eq_ignore_ascii_case("Edit") {
                return Some(ctrl);
            }
            if let Ok(edit) = FindWindowExW(
                Some(ctrl),
                None,
                PCWSTR(to_wide("Edit").as_ptr()),
                PCWSTR::null(),
            ) {
                return Some(edit);
            }
            if let Ok(combo) = FindWindowExW(
                Some(ctrl),
                None,
                PCWSTR(to_wide("ComboBox").as_ptr()),
                PCWSTR::null(),
            ) {
                if let Ok(edit) = FindWindowExW(
                    Some(combo),
                    None,
                    PCWSTR(to_wide("Edit").as_ptr()),
                    PCWSTR::null(),
                ) {
                    return Some(edit);
                }
            }
        }
    }
    None
}

unsafe fn get_edit_text(edit: HWND) -> String {
    let len = SendMessageW(edit, WM_GETTEXTLENGTH, None, None).0 as usize;
    if len == 0 || len > 4096 {
        return String::new();
    }
    let mut buf = vec![0u16; len + 2];
    let copied = SendMessageW(
        edit,
        WM_GETTEXT,
        Some(WPARAM(buf.len())),
        Some(LPARAM(buf.as_mut_ptr() as isize)),
    )
    .0 as usize;
    String::from_utf16_lossy(&buf[..copied.min(buf.len())])
}

unsafe fn set_edit_text(edit: HWND, text: &str) {
    let wide = to_wide(text);
    let _ = SendMessageW(
        edit,
        WM_SETTEXT,
        None,
        Some(LPARAM(wide.as_ptr() as isize)),
    );
}

/// 切换标准文件对话框当前目录（优先走进程内定向 Hook `IShellBrowser::BrowseObject` 3ms 无感秒跳，
/// 0 闪烁、不碰文件名、不碰剪贴板；仅对 32 位/高权限进程自动兜底传统方式）
pub fn switch_dialog_path(dialog_hwnd_raw: isize, target_dir: &str) -> bool {
    if dialog_hwnd_raw == 0 || !Path::new(target_dir).exists() {
        return false;
    }
    let dir_str = if Path::new(target_dir).is_file() {
        Path::new(target_dir)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| target_dir.to_string())
    } else {
        target_dir.to_string()
    };

    let dlg = HWND(dialog_hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(dlg)).as_bool() {
            return false;
        }

        // 路线 1（主力）：进程内定向 Hook 直接调 IShellBrowser::BrowseObject（打开/另存为/选文件夹通吃，零闪烁！）
        if switch_dialog_path_via_hook(dlg, &dir_str) {
            focus_hwnd(dialog_hwnd_raw);
            return true;
        }

        // 路线 2（兜底）：若目标为 32 位老软件或管理员权限进程，无缝回退到跨进程控件方式
        let fg = GetForegroundWindow();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let dlg_tid = GetWindowThreadProcessId(dlg, None);
        let cur_tid = GetCurrentThreadId();
        let a1 = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let a2 = dlg_tid != 0 && dlg_tid != cur_tid && AttachThreadInput(cur_tid, dlg_tid, true).as_bool();
        let _ = BringWindowToTop(dlg);
        let _ = SetForegroundWindow(dlg);
        if a2 {
            let _ = AttachThreadInput(cur_tid, dlg_tid, false);
        }
        if a1 {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }

        // 检查是否为「选择文件夹」对话框（按钮文字含“选择文件夹 / Select Folder”）
        let ok_btn = GetDlgItem(Some(dlg), IDOK.0).ok();
        let is_folder_picker = ok_btn
            .map(|b| {
                let txt = get_window_title(b).to_lowercase();
                txt.contains("选择文件夹") || txt.contains("select folder") || txt.contains("選擇資料夾")
            })
            .unwrap_or(false);

        if is_folder_picker {
            // 「选择文件夹」框不能直接点 IDOK（会直接提交关闭），改用地址栏 Alt+D 导航
            let prev_clip = read_clipboard_text();
            copy_to_clipboard(&dir_str);
            let dlg_raw = dlg.0 as isize;
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                let h = HWND(dlg_raw as *mut _);
                let _ = SetForegroundWindow(h);
                send_key_combo(VK_MENU, VK_D);
                std::thread::sleep(Duration::from_millis(60));
                send_key_combo(VK_CONTROL, VK_V);
                std::thread::sleep(Duration::from_millis(40));
                send_single_key(VK_RETURN);
                if let Some(old_clip) = prev_clip {
                    std::thread::sleep(Duration::from_millis(200));
                    copy_to_clipboard(&old_clip);
                }
            });
            return true;
        }

        // 标准「打开 / 另存为」框：WM_SETTEXT + 真实 okBtn BM_CLICK（已实机验证 100% 切换地址栏）
        let Some(edit) = find_dialog_filename_edit(dlg) else {
            return false;
        };

        let old_text = get_edit_text(edit);
        let saved_name = if !old_text.trim().is_empty()
            && !old_text.contains('\\')
            && !old_text.contains(':')
        {
            Some(old_text)
        } else {
            None
        };

        set_edit_text(edit, &dir_str);
        if let Some(btn) = ok_btn {
            let _ = SendMessageW(btn, BM_CLICK_MSG, None, None);
        } else {
            let _ = PostMessageW(Some(dlg), WM_COMMAND, WPARAM(IDOK.0 as usize), LPARAM(0));
        }

        if let Some(name) = saved_name {
            let edit_raw = edit.0 as isize;
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(220));
                let e = HWND(edit_raw as *mut _);
                if IsWindow(Some(e)).as_bool() {
                    let cur = get_edit_text(e);
                    if cur.is_empty() || cur.contains('\\') || cur.contains(':') {
                        set_edit_text(e, &name);
                    }
                }
            });
        }
        true
    }
}

fn make_key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if key_up { KEYEVENTF_KEYUP } else { Default::default() },
                ..Default::default()
            },
        },
    }
}

unsafe fn send_single_key(vk: VIRTUAL_KEY) {
    let inputs = [make_key_input(vk, false), make_key_input(vk, true)];
    let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
}

unsafe fn send_key_combo(modifier: VIRTUAL_KEY, key: VIRTUAL_KEY) {
    let inputs = [
        make_key_input(modifier, false),
        make_key_input(key, false),
        make_key_input(key, true),
        make_key_input(modifier, true),
    ];
    let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
}

fn read_clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            let h = GetClipboardData(13).ok()?;
            let ptr = GlobalLock(windows::Win32::Foundation::HGLOBAL(h.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 && len < 65536 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(h.0));
            Some(s)
        })();
        let _ = CloseClipboard();
        result
    }
}

/// 读取 Windows 当前系统应用主题（true = 深色，false = 浅色），内置 5 秒原子缓存杜绝每帧 render() 读注册表
pub fn is_windows_dark_theme() -> bool {
    let now = now_epoch_ms();
    let cached = DARK_THEME_CACHE.load(Ordering::Relaxed);
    let last_ts = DARK_THEME_TS_MS.load(Ordering::Relaxed);
    if cached <= 1 && now.saturating_sub(last_ts) < 5000 {
        return cached == 1;
    }
    let dark = query_windows_dark_theme_reg();
    DARK_THEME_CACHE.store(u8::from(dark), Ordering::Relaxed);
    DARK_THEME_TS_MS.store(now, Ordering::Relaxed);
    dark
}

fn query_windows_dark_theme_reg() -> bool {
    unsafe {
        let mut hkey = Default::default();
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return true;
        }
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(to_wide("AppsUseLightTheme").as_ptr()),
            None,
            None,
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if ok {
            val == 0
        } else {
            true
        }
    }
}

/// 动态切换窗口 DWM 明暗边框与 Win11 原生硬件细边框色（彻底消灭四个圆角残影）
pub fn set_hwnd_dark_mode(hwnd_raw: isize, dark: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    let val: u32 = if dark { 1 } else { 0 };
    // COLORREF 格式为 0x00BBGGRR
    let border_color: u32 = if dark { 0x003B332D } else { 0x00E0D8D0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &val as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border_color as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

/// 弹出原生 Win11 文件夹选择对话框（在独立 STA 线程运行，防止阻塞 GPUI 渲染）
pub fn pick_folder_dialog() -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Option<String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
            let opts = dialog.GetOptions().ok()?;
            let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
            let title = to_wide("选择要加入快速访问的文件夹");
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
            if dialog.Show(None).is_err() {
                return None;
            }
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        })();
        CoUninitialize();
        result
    }
}

/// 弹出原生 Win11 文件选择对话框选取第三方文件管理器 `.exe`（独立 STA 线程调用）
pub fn pick_exe_dialog() -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Option<String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
            let opts = dialog.GetOptions().ok()?;
            let _ = dialog.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST);
            let title = to_wide("选择第三方文件管理器可执行程序 (.exe)");
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
            let name_w = to_wide("可执行程序 (*.exe)");
            let spec_w = to_wide("*.exe");
            let filters = [COMDLG_FILTERSPEC {
                pszName: PCWSTR(name_w.as_ptr()),
                pszSpec: PCWSTR(spec_w.as_ptr()),
            }];
            let _ = dialog.SetFileTypes(&filters);
            if dialog.Show(None).is_err() {
                return None;
            }
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        })();
        CoUninitialize();
        result
    }
}

/// 为 GPUI 窗口应用 Win11 原生圆角 + 悬浮样式，并彻底移除 WS_MAXIMIZEBOX / WS_THICKFRAME 杜绝点击最大化
pub fn configure_gpui_hwnd(hwnd_raw: isize, no_activate: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        // 彻底移除最大化、最小化与可拉伸边框位，操作系统层物理封死任何意外最大化
        let mut style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        style &= !(WS_MAXIMIZEBOX.0 | WS_MINIMIZEBOX.0 | WS_THICKFRAME.0);
        let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);

        let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        ex |= WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0;
        if no_activate {
            ex |= WS_EX_NOACTIVATE.0;
        }
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);

        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        let big_ico = load_app_icon(
            GetSystemMetrics(SM_CXICON).max(32),
            GetSystemMetrics(SM_CYICON).max(32),
        );
        let small_ico = load_app_icon(
            GetSystemMetrics(SM_CXSMICON).max(16),
            GetSystemMetrics(SM_CYSMICON).max(16),
        );
        if !big_ico.0.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big_ico.0 as isize)));
        }
        if !small_ico.0.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small_ico.0 as isize)));
        }
    }
}

/// 通过 AttachThreadInput 安全置顶并聚焦悬浮窗（供主搜索窗与吸合栏共用）
unsafe fn show_and_activate_topmost(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    let fg = GetForegroundWindow();
    let fg_tid = if !fg.0.is_null() {
        GetWindowThreadProcessId(fg, None)
    } else {
        0
    };
    let cur_tid = GetCurrentThreadId();
    let attached = fg_tid != 0
        && fg_tid != cur_tid
        && AttachThreadInput(cur_tid, fg_tid, true).as_bool();

    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = BringWindowToTop(hwnd);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetFocus(Some(hwnd));

    if attached {
        let _ = AttachThreadInput(cur_tid, fg_tid, false);
    }
}

/// 将全局快速访问窗居中显示在当前鼠标所在的显示器上并置顶聚焦
pub fn show_launcher_on_active_monitor(hwnd_raw: isize, width_phys: i32, height_phys: i32) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (x, y) = if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let work = mi.rcWork;
            let cx = work.left + (work.right - work.left - width_phys) / 2;
            let cy = work.top + (work.bottom - work.top - height_phys) / 3;
            (cx, cy.max(work.top + 30))
        } else {
            (400, 220)
        };
        show_and_activate_topmost(hwnd, x, y, width_phys, height_phys);
    }
}

/// 将吸合快捷栏精准贴合到目标文件对话框正下方（永不跳飞，自适应下方空间；返回值表示是否向上翻转展开）
pub fn position_dockbar_under_dialog(
    hwnd_raw: isize,
    dialog_rect: &ScreenRect,
    collapsed_h_phys: i32,
    desired_h_phys: i32,
    expanded: bool,
    activate: bool,
) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let width = dialog_rect.width().clamp(360, 1280);
        let x = dialog_rect.left;
        let anchor_y = dialog_rect.bottom + 4;

        let mon = MonitorFromPoint(
            POINT {
                x: dialog_rect.left + width / 2,
                y: dialog_rect.top + dialog_rect.height() / 2,
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };

        let mut y = anchor_y;
        let mut h = desired_h_phys;
        let mut expand_upward = false;

        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let work = mi.rcWork;
            // 收起态：固定贴在对话框底部，只有在紧贴任务栏放不下 42px 时贴在工作区最底边
            if !expanded {
                if anchor_y + collapsed_h_phys > work.bottom {
                    y = (work.bottom - collapsed_h_phys).max(work.top);
                }
                h = collapsed_h_phys;
            } else {
                // 展开态核心铁律：输入框绝不跳走！
                let base_y = if anchor_y + collapsed_h_phys > work.bottom {
                    (work.bottom - collapsed_h_phys).max(work.top)
                } else {
                    anchor_y
                };
                let avail_below = work.bottom - base_y;
                if avail_below >= collapsed_h_phys + 120 {
                    // 下方空间足够：输入框锁死在 base_y 1px 不动，列表向下自适应展开
                    y = base_y;
                    h = desired_h_phys.min(avail_below);
                    expand_upward = false;
                } else {
                    // 下方紧贴任务栏不够展开：输入框锁死在原位底部，候选列表原地向上生长！
                    let bottom_edge = (base_y + collapsed_h_phys).min(work.bottom);
                    let avail_above = bottom_edge - work.top;
                    h = desired_h_phys.min(avail_above).max(collapsed_h_phys);
                    y = bottom_edge - h;
                    expand_upward = true;
                }
            }
        }

        let measure_dwm_pad = |h: HWND| -> (i32, i32, i32, i32) {
            let mut wr = RECT::default();
            let mut dwm = RECT::default();
            if GetWindowRect(h, &mut wr).is_ok()
                && DwmGetWindowAttribute(
                    h,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut dwm as *mut RECT as *mut _,
                    std::mem::size_of::<RECT>() as u32,
                )
                .is_ok()
                && dwm.right > dwm.left
                && dwm.bottom > dwm.top
            {
                (
                    (dwm.left - wr.left).clamp(0, 24),
                    (dwm.top - wr.top).clamp(0, 24),
                    (wr.right - dwm.right).clamp(0, 24),
                    (wr.bottom - dwm.bottom).clamp(0, 24),
                )
            } else {
                (0, 0, 0, 0)
            }
        };

        let (pad_l, pad_t, pad_r, pad_b) = measure_dwm_pad(hwnd);
        let wx = x - pad_l;
        let wy = y - pad_t;
        let ww = width + pad_l + pad_r;
        let wh = h + pad_t + pad_b;

        if activate {
            show_and_activate_topmost(hwnd, wx, wy, ww, wh);
        } else {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                wx,
                wy,
                ww,
                wh,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            // 首次从隐藏态显示时 DWM 可能在 ShowWindow 后才产生真实边框内缩，立即二次对齐
            if pad_l == 0 && pad_r == 0 && pad_b == 0 {
                let (p2l, p2t, p2r, p2b) = measure_dwm_pad(hwnd);
                if p2l > 0 || p2r > 0 || p2b > 0 {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        x - p2l,
                        y - p2t,
                        width + p2l + p2r,
                        h + p2t + p2b,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
        }
        expand_upward
    }
}

/// 将焦点安全交还给目标文件对话框
pub fn focus_hwnd(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let h = HWND(hwnd_raw as *mut _);
        if IsWindow(Some(h)).as_bool() {
            let _ = SetForegroundWindow(h);
        }
    }
}

pub fn hide_hwnd(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let _ = ShowWindow(HWND(hwnd_raw as *mut _), SW_HIDE);
    }
}

pub fn is_hwnd_visible(hwnd_raw: isize) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    unsafe { IsWindowVisible(HWND(hwnd_raw as *mut _)).as_bool() }
}

/// 隐藏指定窗口但不改变 Z 序（用于启动初始化）
pub fn init_hide_hwnd(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// 按引号感知切分命令行参数模板（如 `/O /T /L="D:\My Work"` -> `["/O", "/T", "/L=D:\My Work"]`）
fn split_cmd_args(template: &str, dir: &str, file: Option<&str>) -> Vec<String> {
    let mut expanded = template.replace("{dir}", dir);
    if let Some(f) = file {
        expanded = expanded.replace("{file}", f);
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in expanded.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ' ' | '\t' if !in_quotes => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

/// 按配置的自定义文件管理器模板打开目录或定位文件；exe 不存在时自动兜底到 Explorer
fn launch_file_manager(fm: &FileManagerEntry, dir: &str, file_for_reveal: Option<&str>) {
    let exe = fm.exe.trim();
    if exe.is_empty() || !Path::new(exe).exists() {
        if let Some(f) = file_for_reveal {
            reveal_in_explorer(f);
        } else {
            open_with_shell(dir);
        }
        return;
    }

    let tmpl = if file_for_reveal.is_some() && !fm.reveal_args.trim().is_empty() {
        fm.reveal_args.trim()
    } else if !fm.open_args.trim().is_empty() {
        fm.open_args.trim()
    } else {
        "\"{dir}\""
    };

    let expanded_raw = {
        let mut s = tmpl.replace("{dir}", dir);
        if let Some(f) = file_for_reveal {
            s = s.replace("{file}", f);
        }
        s
    };
    if is_current_process_elevated() {
        let work_dir = Path::new(exe).parent().and_then(|p| p.to_str());
        if unsafe { shell_execute_unelevated(None, exe, Some(&expanded_raw), work_dir) } {
            return;
        }
    }

    let args = split_cmd_args(tmpl, dir, file_for_reveal);
    let mut cmd = Command::new(exe);
    if args.is_empty() {
        cmd.arg(dir);
    } else {
        cmd.args(args);
    }
    let _ = cmd.spawn();
}

/// 按配置极速打开目标（文件夹走默认管理器；Explorer 直走 ShellExecuteW 进程内调度，免冷启 explorer.exe）
pub fn open_target(target: &str, kind: &ShortcutKind, cfg: &AppConfig) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return;
    }

    match kind {
        ShortcutKind::Folder if !Path::new(trimmed).is_file() => {
            if let Some(fm) = cfg.active_file_manager() {
                launch_file_manager(fm, trimmed, None);
                return;
            }
            // 兼容旧配置直接写了 exe 路径但未注册的情况
            let raw_fm = cfg.file_manager.trim();
            if !raw_fm.is_empty()
                && !raw_fm.eq_ignore_ascii_case("explorer")
                && Path::new(raw_fm).exists()
            {
                let quoted = format!("\"{}\"", trimmed.replace('"', ""));
                if is_current_process_elevated()
                    && unsafe { shell_execute_unelevated(None, raw_fm, Some(&quoted), None) }
                {
                    return;
                }
                let _ = Command::new(raw_fm).arg(trimmed).spawn();
                return;
            }
            open_with_shell(trimmed);
        }
        ShortcutKind::Cmd => {
            // 带参数命令直接拆给 ShellExecuteExW（如 rundll32.exe sysdm.cpl,...），绝不闪黑框 cmd
            if let Some((prog, args)) = trimmed.split_once(' ') {
                open_with_shell_args(prog.trim(), args.trim());
            } else {
                open_with_shell(trimmed);
            }
        }
        ShortcutKind::Folder | ShortcutKind::Url | ShortcutKind::App => {
            open_with_shell(trimmed);
        }
    }
}

/// 使用当前默认文件管理器打开文件/程序的所在目录（若默认是 Explorer 则精准定位选中该文件）
pub fn open_parent_with_default_manager(target: &str, cfg: &AppConfig) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some(fm) = cfg.active_file_manager() {
        let parent_dir = Path::new(trimmed)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| trimmed.to_string());
        launch_file_manager(fm, &parent_dir, Some(trimmed));
    } else {
        reveal_in_explorer(trimmed);
    }
}

pub fn reveal_in_explorer(path: &str) {
    let safe_path = path.replace('"', "");
    let arg_str = format!("/select,\"{}\"", safe_path);
    if is_current_process_elevated()
        && unsafe { shell_execute_unelevated(None, "explorer.exe", Some(&arg_str), None) }
    {
        return;
    }
    let _ = Command::new("explorer.exe").raw_arg(arg_str).spawn();
}

/// 当 QuickJump 运行在管理员模式（High-IL）时，通过 Explorer Desktop COM (`IShellDispatch2::ShellExecute`)
/// 以普通桌面用户权限（Medium-IL）启动目标文件/目录/程序，防止打开的软件无故继承管理员权限！
unsafe fn shell_execute_unelevated(
    verb: Option<&str>,
    file: &str,
    args: Option<&str>,
    work_dir: Option<&str>,
) -> bool {
    let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    let ok = (|| -> Option<()> {
        let shell_windows: IShellWindows =
            CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
        let loc = windows::Win32::System::Variant::VARIANT::from(CSIDL_DESKTOP as i32);
        let empty = windows::Win32::System::Variant::VARIANT::default();
        let mut desktop_hwnd: i32 = 0;
        let disp = shell_windows
            .FindWindowSW(
                &loc,
                &empty,
                SWC_DESKTOP,
                &mut desktop_hwnd,
                SWFO_NEEDDISPATCH,
            )
            .ok()?;
        let sp: IServiceProvider = disp.cast().ok()?;
        let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser).ok()?;
        let view = browser.QueryActiveShellView().ok()?;
        let folder_view: IShellFolderViewDual = view.GetItemObject(SVGIO_BACKGROUND).ok()?;
        let app_disp = folder_view.Application().ok()?;
        let shell_disp: IShellDispatch2 = app_disp.cast().ok()?;

        let bstr_file = BSTR::from(file);
        let v_args = args
            .map(windows::Win32::System::Variant::VARIANT::from)
            .unwrap_or_default();
        let v_dir = work_dir
            .map(windows::Win32::System::Variant::VARIANT::from)
            .unwrap_or_default();
        let v_verb = verb
            .map(windows::Win32::System::Variant::VARIANT::from)
            .unwrap_or_default();
        let v_show = windows::Win32::System::Variant::VARIANT::from(SW_SHOW.0);
        shell_disp
            .ShellExecute(&bstr_file, &v_args, &v_dir, &v_verb, &v_show)
            .ok()?;
        Some(())
    })()
    .is_some();
    if com_hr.is_ok() {
        CoUninitialize();
    }
    ok
}

/// 严格对齐 Windows 资源管理器双击行为：
/// 1. 若当前进程处于管理员模式且未显式要求 `runas`，优先经 Explorer Desktop COM 降权为普通用户启动；
/// 2. 否则在 STA COM 上下文内调用 `ShellExecuteExW(..., SEE_MASK_NOASYNC)`，保证 UWP/Photos/DelegateExecute 正常激活；
/// 3. `verb = None` 传 `NULL` 自动走扩展名默认动词，无默认关联时回退系统原生 `openas` 对话框。
fn shell_execute(verb: Option<&str>, file: &str, args: Option<&str>) -> bool {
    let p = Path::new(file);
    let dir_str = if p.is_file() {
        p.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(|d| d.to_string_lossy().to_string())
    } else {
        None
    };

    if is_current_process_elevated()
        && !verb.is_some_and(|v| v.eq_ignore_ascii_case("runas"))
        && unsafe { shell_execute_unelevated(verb, file, args, dir_str.as_deref()) }
    {
        return true;
    }

    let verb_w = verb.map(to_wide);
    let verb_ptr = verb_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let file_w = to_wide(file);
    let args_w = args.map(to_wide);
    let args_ptr = args_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let dir_w = dir_str.as_deref().map(to_wide);
    let dir_ptr = dir_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));

    unsafe {
        let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC,
            lpVerb: verb_ptr,
            lpFile: PCWSTR(file_w.as_ptr()),
            lpParameters: args_ptr,
            lpDirectory: dir_ptr,
            nShow: SW_SHOW.0,
            ..Default::default()
        };
        let mut ok = ShellExecuteExW(&mut sei).is_ok();
        if !ok && verb.is_none() && p.is_file() {
            let openas_w = to_wide("openas");
            sei.lpVerb = PCWSTR(openas_w.as_ptr());
            ok = ShellExecuteExW(&mut sei).is_ok();
        }
        if com_hr.is_ok() {
            CoUninitialize();
        }
        ok
    }
}

pub fn run_as_admin(target: &str) {
    let trimmed = target.trim();
    // 兼容带参数的系统命令（如 rundll32.exe sysdm.cpl,...），仅当整体非现有文件路径时拆分参数
    if !Path::new(trimmed).exists() {
        if let Some((prog, args)) = trimmed.split_once(' ') {
            shell_execute(Some("runas"), prog.trim(), Some(args.trim()));
            return;
        }
    }
    shell_execute(Some("runas"), trimmed, None);
}

pub fn open_properties(path: &str) {
    let verb = to_wide("properties");
    let file = to_wide(path);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_INVOKEIDLIST,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            nShow: SW_SHOW.0,
            ..Default::default()
        };
        let _ = ShellExecuteExW(&mut sei);
        CoUninitialize();
    }
}

pub fn open_terminal_in_dir(dir: &str) {
    let target_dir = if Path::new(dir).is_file() {
        Path::new(dir)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| dir.to_string())
    } else {
        dir.to_string()
    };
    if is_current_process_elevated() {
        let safe_dir = target_dir.replace('"', "");
        let has_wt = std::env::var("LOCALAPPDATA")
            .ok()
            .map(|l| Path::new(&l).join(r"Microsoft\WindowsApps\wt.exe").exists())
            .unwrap_or(false);
        if has_wt
            && unsafe {
                shell_execute_unelevated(
                    None,
                    "wt.exe",
                    Some(&format!("-d \"{}\"", safe_dir)),
                    Some(&target_dir),
                )
            }
        {
            return;
        }
        let escaped = target_dir.replace('\'', "''");
        let ps_args = format!("-NoExit -Command \"Set-Location -LiteralPath '{}'\"", escaped);
        if unsafe {
            shell_execute_unelevated(None, "powershell.exe", Some(&ps_args), Some(&target_dir))
        } {
            return;
        }
    }
    if Command::new("wt.exe").args(["-d", &target_dir]).spawn().is_ok() {
        return;
    }
    let escaped = target_dir.replace('\'', "''");
    let _ = Command::new("powershell.exe")
        .args([
            "-NoExit",
            "-Command",
            &format!("Set-Location -LiteralPath '{}'", escaped),
        ])
        .spawn();
}

pub fn open_with_shell(target: &str) {
    let _ = shell_execute(None, target, None);
}

pub fn open_with_shell_args(file: &str, args: &str) {
    let _ = shell_execute(None, file, Some(args));
}

/// 枚举 Windows 注册表 App Paths（HKLM + HKCU）中已注册的可执行程序（供软件索引使用）
pub fn list_registered_app_paths() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let subkey = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths";
    unsafe {
        for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                root,
                PCWSTR(to_wide(subkey).as_ptr()),
                Some(0),
                KEY_READ,
                &mut hkey,
            )
            .is_err()
            {
                continue;
            }
            let mut idx: u32 = 0;
            let mut name_buf = [0u16; 260];
            loop {
                let mut name_len = name_buf.len() as u32;
                if RegEnumKeyExW(
                    hkey,
                    idx,
                    Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
                .is_err()
                {
                    break;
                }
                idx += 1;
                let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let mut app_key = HKEY::default();
                if RegOpenKeyExW(
                    hkey,
                    PCWSTR(to_wide(&sub_name).as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut app_key,
                )
                .is_ok()
                {
                    let mut val_buf = [0u16; 520];
                    let mut val_bytes = (val_buf.len() * 2) as u32;
                    if RegQueryValueExW(
                        app_key,
                        PCWSTR::null(),
                        None,
                        None,
                        Some(val_buf.as_mut_ptr() as *mut u8),
                        Some(&mut val_bytes),
                    )
                    .is_ok()
                        && val_bytes >= 2
                    {
                        let u16_len = (val_bytes as usize / 2).min(val_buf.len());
                        let raw = String::from_utf16_lossy(&val_buf[..u16_len]);
                        let clean = raw
                            .trim_matches('\0')
                            .trim()
                            .trim_matches('"')
                            .to_string();
                        if !clean.is_empty() && Path::new(&clean).exists() {
                            let disp = sub_name
                                .strip_suffix(".exe")
                                .or_else(|| sub_name.strip_suffix(".EXE"))
                                .unwrap_or(&sub_name)
                                .to_string();
                            if !disp.is_empty() {
                                out.push((disp, clean));
                            }
                        }
                    }
                    let _ = RegCloseKey(app_key);
                }
            }
            let _ = RegCloseKey(hkey);
        }
    }
    out
}

pub fn copy_to_clipboard(text: &str) {
    let wide = to_wide(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(None).is_ok() {
            let _ = EmptyClipboard();
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
                let ptr = GlobalLock(hmem) as *mut u16;
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                    let _ = GlobalUnlock(hmem);
                    // CF_UNICODETEXT = 13
                    let _ = SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(hmem.0)));
                }
            }
            let _ = CloseClipboard();
        }
    }
}

const AUTOSTART_REG_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VAL_NAME: &str = "QuickJump";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 生成无 72 小时限流、支持电池启动、免 UAC 登录自启的 Windows Task Scheduler UTF-16 XML
fn build_elevated_task_xml(user_sid: &str, exe_path: &str, work_dir: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
  <RegistrationInfo>\r\n\
    <Description>QuickJump 管理员权限静默自启（支持在 Argus、任务管理器等高权限窗口上双击 Ctrl 呼出）</Description>\r\n\
  </RegistrationInfo>\r\n\
  <Triggers>\r\n\
    <LogonTrigger>\r\n\
      <Enabled>true</Enabled>\r\n\
      <UserId>{sid}</UserId>\r\n\
    </LogonTrigger>\r\n\
  </Triggers>\r\n\
  <Principals>\r\n\
    <Principal id=\"Author\">\r\n\
      <UserId>{sid}</UserId>\r\n\
      <LogonType>InteractiveToken</LogonType>\r\n\
      <RunLevel>HighestAvailable</RunLevel>\r\n\
    </Principal>\r\n\
  </Principals>\r\n\
  <Settings>\r\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
    <AllowHardTerminate>false</AllowHardTerminate>\r\n\
    <StartWhenAvailable>true</StartWhenAvailable>\r\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\r\n\
    <IdleSettings>\r\n\
      <StopOnIdleEnd>false</StopOnIdleEnd>\r\n\
      <RestartOnIdle>false</RestartOnIdle>\r\n\
    </IdleSettings>\r\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\r\n\
    <Enabled>true</Enabled>\r\n\
    <Hidden>false</Hidden>\r\n\
    <RunOnlyIfIdle>false</RunOnlyIfIdle>\r\n\
    <WakeToRun>false</WakeToRun>\r\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
    <Priority>5</Priority>\r\n\
  </Settings>\r\n\
  <Actions Context=\"Author\">\r\n\
    <Exec>\r\n\
      <Command>{cmd}</Command>\r\n\
      <WorkingDirectory>{dir}</WorkingDirectory>\r\n\
    </Exec>\r\n\
  </Actions>\r\n\
</Task>\r\n",
        sid = xml_escape(user_sid),
        cmd = xml_escape(exe_path),
        dir = xml_escape(work_dir),
    )
}

pub fn is_elevated_autostart_task_present() -> bool {
    Command::new("schtasks.exe")
        .args(["/Query", "/TN", ELEVATED_TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn install_elevated_autostart_task() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(sid) = current_user_sid() else {
        return false;
    };
    let exe_str = exe.to_string_lossy().to_string();
    let dir_str = exe
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let xml = build_elevated_task_xml(&sid, &exe_str, &dir_str);

    // 写入 UTF-16LE + BOM 临时 XML 供 schtasks /Create /XML 使用，完成后立刻清理
    let tmp_path = std::env::temp_dir().join(format!("qj_elev_{}.xml", std::process::id()));
    let mut bytes = Vec::with_capacity(xml.len() * 2 + 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    if std::fs::write(&tmp_path, &bytes).is_err() {
        return false;
    }
    let ok = Command::new("schtasks.exe")
        .args([
            "/Create",
            "/TN",
            ELEVATED_TASK_NAME,
            "/XML",
            &tmp_path.to_string_lossy(),
            "/F",
        ])
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = std::fs::remove_file(&tmp_path);
    if ok {
        // 移除普通权限 HKCU\Run 防止双启动竞态
        let _ = set_hkcu_autostart(false);
    }
    ok
}

pub fn delete_elevated_autostart_task() -> bool {
    Command::new("schtasks.exe")
        .args(["/Delete", "/TN", ELEVATED_TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn is_hkcu_autostart_enabled() -> bool {
    unsafe {
        let mut hkey = Default::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(to_wide(AUTOSTART_REG_PATH).as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let exists = RegQueryValueExW(
            hkey,
            PCWSTR(to_wide(AUTOSTART_VAL_NAME).as_ptr()),
            None,
            None,
            None,
            None,
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

pub fn set_hkcu_autostart(enable: bool) -> bool {
    unsafe {
        let mut hkey = Default::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(to_wide(AUTOSTART_REG_PATH).as_ptr()),
            Some(0),
            KEY_WRITE,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let ok = if enable {
            let exe = std::env::current_exe()
                .map(|p| format!("\"{}\"", p.to_string_lossy()))
                .unwrap_or_default();
            let wide = to_wide(&exe);
            let bytes =
                std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(
                hkey,
                PCWSTR(to_wide(AUTOSTART_VAL_NAME).as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
            .is_ok()
        } else {
            RegDeleteValueW(hkey, PCWSTR(to_wide(AUTOSTART_VAL_NAME).as_ptr())).is_ok()
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub fn is_autostart_enabled() -> bool {
    if is_current_process_elevated() {
        is_elevated_autostart_task_present() || is_hkcu_autostart_enabled()
    } else {
        is_hkcu_autostart_enabled() || is_elevated_autostart_task_present()
    }
}

pub fn set_autostart(enable: bool) -> bool {
    if is_current_process_elevated() {
        if enable {
            install_elevated_autostart_task()
        } else {
            let a = delete_elevated_autostart_task();
            let b = set_hkcu_autostart(false);
            a || b || !is_autostart_enabled()
        }
    } else {
        set_hkcu_autostart(enable)
    }
}

/// 触发一次 UAC 提权重启自身并接管当前实例（供设置页「管理员 · 关 -> 开」调用，需在后台线程执行）
pub fn relaunch_elevated_enable(keep_autostart: bool) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe_str = exe.to_string_lossy().to_string();
    let args = if keep_autostart {
        "--elevated-enable --autostart=1 --open-settings"
    } else {
        "--elevated-enable --autostart=0 --open-settings"
    };
    shell_execute(Some("runas"), &exe_str, Some(args))
}

/// 通过 Explorer Desktop COM 零 UAC 降权重启为普通用户模式（供设置页「管理员 · 开 -> 关」调用）
pub fn relaunch_unelevated_for_takeover() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe_str = exe.to_string_lossy().to_string();
    let dir_str = exe.parent().map(|p| p.to_string_lossy().to_string());
    unsafe {
        shell_execute_unelevated(
            None,
            &exe_str,
            Some("--wait-takeover --open-settings"),
            dir_str.as_deref(),
        )
    }
}

/// 枚举本机全部固定 NTFS 分区盘符（如 `["C:\\", "D:\\"]`），供设置页「索引目录」一键勾选整盘
pub fn list_fixed_ntfs_drives() -> Vec<String> {
    const DRIVE_FIXED_VAL: u32 = 3;
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u8 {
        if (mask & (1u32 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let root = format!("{}:\\", letter);
        let root_w = to_wide(&root);
        if unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) } != DRIVE_FIXED_VAL {
            continue;
        }
        let mut fs_buf = [0u16; 32];
        let ok = unsafe {
            GetVolumeInformationW(
                PCWSTR(root_w.as_ptr()),
                None,
                None,
                None,
                None,
                Some(&mut fs_buf),
            )
            .is_ok()
        };
        if ok {
            let len = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
            if String::from_utf16_lossy(&fs_buf[..len]).eq_ignore_ascii_case("NTFS") {
                out.push(root);
            }
        }
    }
    out
}

/// 基于官方 Windows Shell 接口为本地文件/目录构建原生 `IDataObject`
/// （内含 CF_HDROP、Shell IDList Array 与原生缩略图拖拽预览，兼容微信/浏览器/资源管理器/Arke/邮件等所有投递目标）
unsafe fn build_shell_data_object(path: &str) -> Option<IDataObject> {
    let wide = to_wide(path);
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    SHParseDisplayName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>, &mut pidl, 0, None).ok()?;
    if pidl.is_null() {
        return None;
    }
    let mut child_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    let res = SHBindToParent::<IShellFolder>(pidl as *const ITEMIDLIST, Some(&mut child_pidl))
        .ok()
        .and_then(|parent| {
            if child_pidl.is_null() {
                return None;
            }
            let apidl = [child_pidl as *const ITEMIDLIST];
            parent
                .GetUIObjectOf::<IDataObject>(HWND::default(), &apidl, None)
                .ok()
        });
    CoTaskMemFree(Some(pidl as *const _));
    res
}

pub fn is_left_mouse_button_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 }
}

/// 在 GPUI 主线程微任务中执行原生 Windows Shell `SHDoDragDrop`：
/// - 必须与收到 `WM_LBUTTONDOWN` 同一线程（本线程已由 GPUI `OleInitialize` 且同步 `GetKeyState(VK_LBUTTON)` 为按下态）
/// - 拖放前将主窗体移出可见屏幕 `(-32000, -32000)` 而不先 `SW_HIDE`，既 0ms 露出身后的微信/浏览器/桌面，又保住前台鼠标捕获权
/// - 仅授权 `COPY | LINK`（禁止 `MOVE` 防误移原文件），拖放结束立刻隐藏主窗体
pub fn run_native_file_drag_on_ui_thread(path: &str, launcher_hwnd: isize) -> bool {
    if !Path::new(path).exists() {
        hide_hwnd(launcher_hwnd);
        return false;
    }
    if DRAG_IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }

    let dropped = unsafe {
        if !is_left_mouse_button_down() {
            false
        } else if let Some(data_obj) = build_shell_data_object(path) {
            let _ = ReleaseCapture();
            if launcher_hwnd != 0 {
                let _ = SetWindowPos(
                    HWND(launcher_hwnd as *mut _),
                    None,
                    -32000,
                    -32000,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            matches!(
                SHDoDragDrop(
                    None,
                    &data_obj,
                    None::<&IDropSource>,
                    DROPEFFECT_COPY | DROPEFFECT_LINK,
                ),
                Ok(effect) if effect.0 != 0
            )
        } else {
            false
        }
    };

    hide_hwnd(launcher_hwnd);
    DRAG_IN_FLIGHT.store(false, Ordering::SeqCst);
    dropped
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize, CF_HDROP};

    #[test]
    fn test_build_shell_data_object_real_file_and_dir() {
        let cargo_toml = format!("{}\\Cargo.toml", env!("CARGO_MANIFEST_DIR"));
        let manifest_dir = env!("CARGO_MANIFEST_DIR").to_string();
        assert!(Path::new(&cargo_toml).exists());
        assert!(Path::new(&manifest_dir).is_dir());

        let (file_hdrop, dir_hdrop) = std::thread::spawn(move || unsafe {
            let _ = OleInitialize(None);
            let fmt = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let f_ok = build_shell_data_object(&cargo_toml)
                .is_some_and(|obj| obj.QueryGetData(&fmt).is_ok());
            let d_ok = build_shell_data_object(&manifest_dir)
                .is_some_and(|obj| obj.QueryGetData(&fmt).is_ok());
            OleUninitialize();
            (f_ok, d_ok)
        })
        .join()
        .unwrap();

        assert!(file_hdrop, "真实文件 IDataObject 应包含 CF_HDROP");
        assert!(dir_hdrop, "真实目录 IDataObject 应包含 CF_HDROP");
    }

    #[test]
    fn test_extract_candidate_paths_for_third_party_file_managers() {
        assert_eq!(
            extract_candidate_paths("D:\\Tools\\quick-jump\\*.*"),
            vec!["D:\\Tools\\quick-jump"]
        );
        assert_eq!(
            extract_candidate_paths("XYplorer - C:\\Users\\Alice\\Desktop\\Projects"),
            vec!["C:\\Users\\Alice\\Desktop\\Projects"]
        );
        assert_eq!(
            extract_candidate_paths("C:\\Windows\\System32 - OneCommander"),
            vec!["C:\\Windows\\System32"]
        );
        assert_eq!(
            extract_candidate_paths("地址: D:\\OneDrive\\工作文件"),
            vec!["D:\\OneDrive\\工作文件"]
        );
        assert_eq!(
            extract_candidate_paths(r"\\192.168.1.10\share\plc - FreeCommander"),
            vec![r"\\192.168.1.10\share\plc"]
        );
    }

    #[test]
    fn test_split_cmd_args_presets() {
        assert_eq!(
            split_cmd_args("/O /T /L=\"{dir}\"", r"D:\My Work\Proj", None),
            vec!["/O", "/T", r"/L=D:\My Work\Proj"]
        );
        assert_eq!(
            split_cmd_args("\"{dir}\"", r"D:\Tools\quick-jump", None),
            vec![r"D:\Tools\quick-jump"]
        );
        assert_eq!(
            split_cmd_args(
                "/select=\"{file}\"",
                r"D:\Tools",
                Some(r"D:\Tools\readme.md")
            ),
            vec![r"/select=D:\Tools\readme.md"]
        );
    }

    #[test]
    fn test_elevated_task_xml_and_user_sid() {
        let sid = current_user_sid().expect("should read current user SID");
        assert!(sid.starts_with("S-1-"), "unexpected SID: {}", sid);
        let xml = build_elevated_task_xml(
            &sid,
            r"C:\Program Files\QuickJump\quick-jump.exe",
            r"C:\Program Files\QuickJump",
        );
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains(&format!("<UserId>{}</UserId>", sid)));
        assert!(xml.contains(r"<Command>C:\Program Files\QuickJump\quick-jump.exe</Command>"));
    }

    #[test]
    #[ignore]
    fn live_test_open_png_default_app() {
        let png = r"D:\Tools\quick-jump\assets\app_icon_256.png";
        assert!(Path::new(png).exists());
        let ok = std::thread::spawn(move || shell_execute(None, png, None))
            .join()
            .unwrap();
        assert!(ok, "ShellExecuteExW(NULL verb) failed to open PNG!");
    }
}
