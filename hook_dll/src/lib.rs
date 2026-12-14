#![allow(non_snake_case)]

use std::ffi::OsStr;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::sync::OnceLock;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
};
use windows::Win32::UI::Shell::{IShellBrowser, SHParseDisplayName, SBSP_SAMEBROWSER};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumChildWindows, RegisterWindowMessageW, SendMessageW, CWPSTRUCT,
};

const WM_GETISHELLBROWSER: u32 = 0x0407; // WM_USER + 7
const SHMEM_SIZE: usize = 4096;

static NAV_MSG_ID: OnceLock<u32> = OnceLock::new();

fn nav_msg_id() -> u32 {
    *NAV_MSG_ID.get_or_init(|| unsafe {
        let name: Vec<u16> = OsStr::new("QuickJump_BrowseObject_v1")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        RegisterWindowMessageW(PCWSTR(name.as_ptr()))
    })
}

/// 导出的定向 WH_CALLWNDPROC 钩子：仅响应由 QuickJump 发给目标文件对话框的自定义导航消息，
/// 在对话框所属线程内部拿到原生 IShellBrowser 指针并直接调用 BrowseObject，0 闪烁、不碰文件名、不抢焦点！
#[no_mangle]
pub unsafe extern "system" fn QuickJumpCallWndProc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let cwp = &*(lparam.0 as *const CWPSTRUCT);
        let target_msg = nav_msg_id();
        if target_msg != 0 && cwp.message == target_msg && cwp.wParam.0 == cwp.hwnd.0 as usize {
            handle_browse_request(cwp.hwnd);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// 共享内存布局（4096 字节）：
/// - bytes [0..4]: u32 状态码（0=未处理，1=BrowseObject 成功，2=未找到 IShellBrowser，3=SHParseDisplayName 失败，4=BrowseObject 失败）
/// - bytes [4..8]: u32 UTF-16 字符数（含结尾 0 或不含均可）
/// - bytes [8..]: UTF-16LE 路径（以 0 结尾）
unsafe fn handle_browse_request(dlg_hwnd: HWND) {
    // Windows 保证 HWND 句柄值在 32/64 位进程间低 32 位完全一致，统一格式化为 u32 十六进制跨架构共享内存名
    let map_name = format!("Local\\QuickJump_Nav_{:X}", dlg_hwnd.0 as usize as u32);
    let wide_name: Vec<u16> = OsStr::new(&map_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let Ok(hmap) = OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, PCWSTR(wide_name.as_ptr())) else {
        return;
    };

    let view = MapViewOfFile(hmap, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, SHMEM_SIZE);
    if !view.Value.is_null() {
        let base = view.Value as *mut u8;
        let status_ptr = base as *mut u32;
        let len_u16 = *(base.add(4) as *const u32) as usize;
        let max_u16 = (SHMEM_SIZE - 8) / 2;
        let actual_len = len_u16.min(max_u16.saturating_sub(1));

        if actual_len > 0 {
            let path_ptr = base.add(8) as *const u16;
            let mut path_buf = Vec::with_capacity(actual_len + 1);
            for i in 0..actual_len {
                let ch = *path_ptr.add(i);
                if ch == 0 {
                    break;
                }
                path_buf.push(ch);
            }
            path_buf.push(0);

            let code = browse_dialog_in_process(dlg_hwnd, &path_buf);
            *status_ptr = code;
        }
        let _ = UnmapViewOfFile(view);
    }
    let _ = CloseHandle(hmap);
}

unsafe fn find_ishellbrowser_raw(dlg_hwnd: HWND) -> *mut core::ffi::c_void {
    let direct = SendMessageW(dlg_hwnd, WM_GETISHELLBROWSER, None, None).0 as *mut core::ffi::c_void;
    if !direct.is_null() {
        return direct;
    }

    let mut found: *mut core::ffi::c_void = core::ptr::null_mut();
    unsafe extern "system" fn enum_child(child: HWND, lp: LPARAM) -> windows::core::BOOL {
        let out = &mut *(lp.0 as *mut *mut core::ffi::c_void);
        let p = SendMessageW(child, WM_GETISHELLBROWSER, None, None).0 as *mut core::ffi::c_void;
        if !p.is_null() {
            *out = p;
            return windows::core::BOOL(0);
        }
        windows::core::BOOL(1)
    }
    let _ = EnumChildWindows(
        Some(dlg_hwnd),
        Some(enum_child),
        LPARAM(&mut found as *mut _ as isize),
    );
    found
}

unsafe fn browse_dialog_in_process(dlg_hwnd: HWND, wide_path_nul: &[u16]) -> u32 {
    let raw_sb = find_ishellbrowser_raw(dlg_hwnd);
    if raw_sb.is_null() {
        return 2;
    }

    let mut pidl = core::ptr::null_mut();
    let mut sfgao_out = 0u32;
    if SHParseDisplayName(
        PCWSTR(wide_path_nul.as_ptr()),
        None,
        &mut pidl,
        0,
        Some(&mut sfgao_out),
    )
    .is_err()
        || pidl.is_null()
    {
        return 3;
    }

    // 关键：WM_GETISHELLBROWSER 返回的是借用指针（未 AddRef），必须用 ManuallyDrop 包装绝不可 Release！
    let sb = ManuallyDrop::new(IShellBrowser::from_raw(raw_sb));
    let res = sb.BrowseObject(pidl, SBSP_SAMEBROWSER);
    CoTaskMemFree(Some(pidl as *const _));

    if res.is_ok() {
        1
    } else {
        4
    }
}
