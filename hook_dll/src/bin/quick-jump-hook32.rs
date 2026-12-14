#![windows_subsystem = "windows"]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, RegisterWindowMessageW, SendMessageTimeoutW, SetWindowsHookExW,
    UnhookWindowsHookEx, HOOKPROC, SMTO_ABORTIFHUNG, WH_CALLWNDPROC,
};

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 极轻按需 32 位定向钩子中继器（平时不驻留，仅在 64 位主程序需要瞬跳 32 位文件对话框时启动 ~15ms 后即退）
/// 用法：`quick-jump-hook32.exe <dlg_hwnd_hex> <dlg_tid_dec>`
fn main() {
    let mut args = std::env::args().skip(1);
    let Some(hwnd_hex) = args.next() else {
        std::process::exit(2);
    };
    let Some(tid_str) = args.next() else {
        std::process::exit(2);
    };

    let Ok(hwnd_val) = u32::from_str_radix(hwnd_hex.trim(), 16) else {
        std::process::exit(2);
    };
    let Ok(dlg_tid) = tid_str.trim().parse::<u32>() else {
        std::process::exit(2);
    };
    if hwnd_val == 0 || dlg_tid == 0 {
        std::process::exit(2);
    }

    let ok = unsafe { run_hook_32(HWND(hwnd_val as usize as *mut _), dlg_tid) };
    std::process::exit(if ok { 0 } else { 1 });
}

unsafe fn run_hook_32(dlg: HWND, dlg_tid: u32) -> bool {
    if !IsWindow(Some(dlg)).as_bool() {
        return false;
    }

    let Ok(exe_path) = std::env::current_exe() else {
        return false;
    };
    let Some(exe_dir) = exe_path.parent() else {
        return false;
    };
    let dll_path = exe_dir.join("quick_jump_hook_x86.dll");
    if !dll_path.exists() {
        return false;
    }

    let dll_w = to_wide(&dll_path.to_string_lossy());
    let Ok(hmod) = LoadLibraryW(PCWSTR(dll_w.as_ptr())) else {
        return false;
    };

    // 32 位 MSVC stdcall 可能带 `@12` 修饰，优先查无修饰名，自动兼容修饰名
    let proc_raw = GetProcAddress(hmod, PCSTR(b"QuickJumpCallWndProc\0".as_ptr()))
        .or_else(|| GetProcAddress(hmod, PCSTR(b"_QuickJumpCallWndProc@12\0".as_ptr())));
    let Some(proc_fn) = proc_raw else {
        return false;
    };
    let hook_proc: HOOKPROC = Some(std::mem::transmute(proc_fn));

    let nav_msg = RegisterWindowMessageW(PCWSTR(to_wide("QuickJump_BrowseObject_v1").as_ptr()));
    if nav_msg == 0 {
        return false;
    }

    let Ok(hook) = SetWindowsHookExW(
        WH_CALLWNDPROC,
        hook_proc,
        Some(HINSTANCE(hmod.0)),
        dlg_tid,
    ) else {
        return false;
    };

    let mut _res: usize = 0;
    let sent = SendMessageTimeoutW(
        dlg,
        nav_msg,
        WPARAM(dlg.0 as usize),
        LPARAM(0),
        SMTO_ABORTIFHUNG,
        1500,
        Some(&mut _res),
    );
    let _ = UnhookWindowsHookEx(hook);
    sent.0 != 0
}
