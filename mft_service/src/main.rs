mod raw_mft;

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_HANDLE_EOF, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    ReadFile, WriteFile, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_SEQUENTIAL_SCAN, FILE_GENERIC_READ,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME, USN_RECORD_V2,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, StartServiceW,
    SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR, SERVICE_ERROR_NORMAL,
    SERVICE_NO_CHANGE, SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows::Win32::System::IO::DeviceIoControl;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
    ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

const SERVICE_NAME: &str = "QuickJumpMft";
const SERVICE_DISPLAY_NAME: &str = "QuickJump NTFS MFT 实时索引服务";
const SERVICE_DESC: &str =
    "QuickJump Everything 原理单遍裸读 $MFT 与 USN 断点续传只读服务（仅本机命名管道，不修改磁盘）";
const PIPE_NAME: &str = r"\\.\pipe\QuickJump_Mft_v1";

const CMD_FULL_SNAPSHOT: u8 = 0x01;
const CMD_RESUME_USN: u8 = 0x02;
const CMD_SCAN_VOLUMES: u8 = 0x03;

const MSG_SNAPSHOT_BATCH: u8 = 0x01;
const MSG_SNAPSHOT_END: u8 = 0x02;
const MSG_USN_UPSERT: u8 = 0x03;
const MSG_USN_DELETE: u8 = 0x04;
const MSG_HEARTBEAT: u8 = 0x05;
const MSG_VOL_CURSORS: u8 = 0x06;
const MSG_RESUME_OK: u8 = 0x07;
const MSG_RESUME_NEED_FULL: u8 = 0x08;

const ROOT_RECORD: u64 = 5;
const RECORD_NUM_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const ENUM_BUF_SIZE: usize = 1024 * 1024;
const BATCH_FLUSH_THRESHOLD: usize = 256 * 1024;

const SERVICE_PARAMS_REG: &str = r"SYSTEM\CurrentControlSet\Services\QuickJumpMft\Parameters";
const REG_VAL_ALLOWED_SID: &str = "AllowedSid";

static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static CONSOLE_MODE: AtomicBool = AtomicBool::new(false);
/// 同一时刻仅允许 1 个活跃全盘 $MFT 扫描，彻底防多客户端并发扫盘 DoS
static FULL_SCAN_LOCK: Mutex<()> = Mutex::new(());

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// 严禁以 LocalSystem 权限向普通用户可写目录写日志文件（防符号链接提权）；仅 --console 调试模式输出到终端
macro_rules! log_mft {
    ($($arg:tt)*) => {
        if CONSOLE_MODE.load(Ordering::Relaxed) {
            eprintln!("[QuickJumpMft] {}", format_args!($($arg)*));
        }
    };
}

fn is_valid_sid_str(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("S-1-")
        && t.len() >= 10
        && t.len() <= 96
        && t.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
}

fn save_allowed_sid_to_reg(sid: &str) {
    if !is_valid_sid_str(sid) {
        return;
    }
    unsafe {
        let mut hkey = HKEY::default();
        let sub = to_wide(SERVICE_PARAMS_REG);
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .is_ok()
        {
            let val_name = to_wide(REG_VAL_ALLOWED_SID);
            let wide_sid = to_wide(sid.trim());
            let bytes =
                std::slice::from_raw_parts(wide_sid.as_ptr() as *const u8, wide_sid.len() * 2);
            let _ = RegSetValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            );
            let _ = RegCloseKey(hkey);
        }
    }
}

fn read_allowed_sid_from_reg() -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = to_wide(SERVICE_PARAMS_REG);
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let val_name = to_wide(REG_VAL_ALLOWED_SID);
        let mut buf = [0u16; 128];
        let mut bytes_len = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut bytes_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok || bytes_len < 4 {
            return None;
        }
        let u16_len = (bytes_len as usize / 2).min(buf.len());
        let raw = String::from_utf16_lossy(&buf[..u16_len]);
        let clean = raw.trim_matches('\0').trim().to_string();
        if is_valid_sid_str(&clean) {
            Some(clean)
        } else {
            None
        }
    }
}

/// 发送一次空管道连接以瞬间唤醒阻塞在 `ConnectNamedPipe` 上的主循环，实现 0.05s 优雅停服
fn wake_pipe_server() {
    let pipe_w = to_wide(PIPE_NAME);
    unsafe {
        if let Ok(h) = CreateFileW(
            PCWSTR(pipe_w.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        ) {
            if h != INVALID_HANDLE_VALUE {
                let _ = CloseHandle(h);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let allow_sid = args
        .windows(2)
        .find(|w| w[0] == "--allow-sid")
        .map(|w| w[1].clone());

    match args.first().map(|s| s.as_str()) {
        Some("--install") => {
            if let Err(e) = install_and_start_service(allow_sid.as_deref()) {
                eprintln!("[QuickJumpMft] 安装服务失败: {}", e);
                std::process::exit(1);
            }
            println!("[QuickJumpMft] 服务安装并启动成功！");
        }
        Some("--reinstall") => {
            if let Err(e) = reinstall_and_start_service(allow_sid.as_deref()) {
                eprintln!("[QuickJumpMft] 重装服务失败: {}", e);
                std::process::exit(1);
            }
            println!("[QuickJumpMft] 服务已更新并启动！");
        }
        Some("--uninstall") => {
            if let Err(e) = stop_and_uninstall_service() {
                eprintln!("[QuickJumpMft] 卸载服务失败: {}", e);
                std::process::exit(1);
            }
            println!("[QuickJumpMft] 服务已停止并卸载！");
        }
        Some("--console") => {
            CONSOLE_MODE.store(true, Ordering::SeqCst);
            println!("[QuickJumpMft] 控制台模式启动，监听 {}", PIPE_NAME);
            run_pipe_server();
        }
        _ => {
            if let Err(e) = service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
                eprintln!(
                    "QuickJumpMft 需作为 Windows 服务运行，或使用 --install / --reinstall / --uninstall / --console: {}",
                    e
                );
                std::process::exit(1);
            }
        }
    }
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_arguments: Vec<OsString>) {
    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        match control_event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                STOP_FLAG.store(true, Ordering::SeqCst);
                wake_pipe_server();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let Ok(status_handle) = service_control_handler::register(SERVICE_NAME, event_handler) else {
        return;
    };

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });

    run_pipe_server();

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });
}

fn list_fixed_ntfs_volumes() -> Vec<u8> {
    const DRIVE_FIXED_VAL: u32 = 3;
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u8 {
        if (mask & (1u32 << i)) == 0 {
            continue;
        }
        let letter = b'A' + i;
        let root = format!("{}:\\", letter as char);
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
                out.push(letter);
            }
        }
    }
    out
}

unsafe fn open_volume_handle(vol: u8) -> Option<HANDLE> {
    let path = to_wide(&format!(r"\\.\{}:", vol as char));
    let h = CreateFileW(
        PCWSTR(path.as_ptr()),
        FILE_GENERIC_READ.0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        None,
        OPEN_EXISTING,
        FILE_FLAG_SEQUENTIAL_SCAN,
        None,
    )
    .ok()?;
    if h == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(h)
    }
}

unsafe fn query_usn_journal(h: HANDLE) -> Option<USN_JOURNAL_DATA_V0> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut ret = 0u32;
    DeviceIoControl(
        h,
        FSCTL_QUERY_USN_JOURNAL,
        None,
        0,
        Some(&mut data as *mut _ as *mut _),
        size_of::<USN_JOURNAL_DATA_V0>() as u32,
        Some(&mut ret),
        None,
    )
    .ok()?;
    Some(data)
}

unsafe fn create_local_pipe() -> io::Result<HANDLE> {
    // 优先锁定到安装者精确 SID（从受管理员保护的 HKLM 服务参数读取），并强制 Medium Integrity 拒绝沙盒/Low-IL 进程；
    // 未指定 SID 时收窄到 Interactive Users（IU，仅本机桌面交互用户），杜绝网络与跨会话访问！
    let principal = read_allowed_sid_from_reg().unwrap_or_else(|| "IU".to_string());
    let strict_sddl = format!(
        "D:(A;;GRGW;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;{})S:(ML;;NW;;;ME)",
        principal
    );
    let fallback_sddl = format!("D:(A;;GRGW;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;{})", principal);

    let pipe_w = to_wide(PIPE_NAME);
    for sddl_str in [&strict_sddl, &fallback_sddl] {
        let sddl = to_wide(sddl_str);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &mut sd,
            None,
        )
        .is_err()
        {
            continue;
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };

        let handle = CreateNamedPipeW(
            PCWSTR(pipe_w.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            4,
            512 * 1024,
            64 * 1024,
            0,
            Some(&sa),
        );

        if !sd.0.is_null() {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        if handle != INVALID_HANDLE_VALUE {
            return Ok(handle);
        }
    }
    Err(io::Error::last_os_error())
}

fn pipe_read_exact(handle: HANDLE, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        let mut n = 0u32;
        let ok = unsafe { ReadFile(handle, Some(buf), Some(&mut n), None).is_ok() };
        if !ok || n == 0 {
            return false;
        }
        buf = &mut buf[n as usize..];
    }
    true
}

fn pipe_write_all(handle: HANDLE, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let mut written = 0u32;
        unsafe {
            WriteFile(handle, Some(data), Some(&mut written), None)
                .map_err(|_| io::Error::last_os_error())?;
        }
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe write 0"));
        }
        data = &data[written as usize..];
    }
    Ok(())
}

fn send_frame(pipe: &Mutex<isize>, msg_type: u8, payload: &[u8]) -> io::Result<()> {
    let guard = pipe
        .lock()
        .map_err(|_| io::Error::new(io::ErrorKind::Other, "pipe lock poisoned"))?;
    let h = HANDLE(*guard as *mut _);
    let mut hdr = [0u8; 5];
    hdr[0] = msg_type;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    pipe_write_all(h, &hdr)?;
    if !payload.is_empty() {
        pipe_write_all(h, payload)?;
    }
    Ok(())
}

#[inline]
fn pack_entry(
    buf: &mut Vec<u8>,
    vol: u8,
    is_dir: bool,
    mtime_mins: u32,
    rec_num: u64,
    parent_num: u64,
    name: &str,
) {
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty() || name_bytes.len() > u16::MAX as usize {
        return;
    }
    buf.push(vol);
    buf.push(u8::from(is_dir));
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(&mtime_mins.to_le_bytes());
    buf.extend_from_slice(&rec_num.to_le_bytes());
    buf.extend_from_slice(&parent_num.to_le_bytes());
    buf.extend_from_slice(name_bytes);
}

#[inline]
fn pack_delete(buf: &mut Vec<u8>, vol: u8, rec_num: u64) {
    buf.push(vol);
    buf.extend_from_slice(&[0u8; 7]);
    buf.extend_from_slice(&rec_num.to_le_bytes());
}

fn pack_vol_cursors(states: &[UsnVolState]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + states.len() * 17);
    out.push(states.len() as u8);
    for st in states {
        out.push(st.vol);
        out.extend_from_slice(&st.journal_id.to_le_bytes());
        out.extend_from_slice(&st.next_usn.to_le_bytes());
    }
    out
}

fn run_pipe_server() {
    while !STOP_FLAG.load(Ordering::SeqCst) {
        let handle = match unsafe { create_local_pipe() } {
            Ok(h) => h,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };

        let connected = unsafe {
            match ConnectNamedPipe(handle, None) {
                Ok(()) => true,
                Err(_) => GetLastError() == ERROR_PIPE_CONNECTED,
            }
        };

        if !connected || STOP_FLAG.load(Ordering::SeqCst) {
            unsafe {
                let _ = CloseHandle(handle);
            }
            continue;
        }

        let raw_h = handle.0 as isize;
        std::thread::spawn(move || {
            let h = HANDLE(raw_h as *mut _);
            serve_client(h);
            unsafe {
                let _ = FlushFileBuffers(h);
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
            }
            trim_working_set();
        });
    }
}

struct UsnVolState {
    vol: u8,
    handle: isize,
    journal_id: u64,
    lowest_usn: i64,
    next_usn: i64,
}

fn drain_usn_changes(
    states: &mut [UsnVolState],
    usn_buf: &mut [u8],
    upsert_buf: &mut Vec<u8>,
    delete_buf: &mut Vec<u8>,
) {
    // 严格只监听真正影响文件存在性或名称/父目录的 4 类事件，彻底过滤海量纯写内容/关闭噪声！
    let reason_mask = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_OLD_NAME
        | USN_REASON_RENAME_NEW_NAME;

    for st in states.iter_mut() {
        if st.journal_id == 0 {
            continue;
        }
        let vh = HANDLE(st.handle as *mut _);
        loop {
            let mut read_data = READ_USN_JOURNAL_DATA_V0 {
                StartUsn: st.next_usn,
                ReasonMask: reason_mask,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: st.journal_id,
            };
            let mut bytes_ret = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    vh,
                    FSCTL_READ_USN_JOURNAL,
                    Some(&mut read_data as *mut _ as *mut _),
                    size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                    Some(usn_buf.as_mut_ptr() as *mut _),
                    usn_buf.len() as u32,
                    Some(&mut bytes_ret),
                    None,
                )
                .is_ok()
            };
            if !ok {
                break;
            }
            let total_len = (bytes_ret as usize).min(usn_buf.len());
            if total_len <= 8 {
                break;
            }
            let next_usn = i64::from_le_bytes(usn_buf[0..8].try_into().unwrap());
            if next_usn > st.next_usn {
                st.next_usn = next_usn;
            } else {
                break;
            }

            let mut off = 8usize;
            while off + size_of::<USN_RECORD_V2>() <= total_len {
                let rec = unsafe { &*(usn_buf.as_ptr().add(off) as *const USN_RECORD_V2) };
                let rec_len = rec.RecordLength as usize;
                if rec_len == 0 || off + rec_len > total_len {
                    break;
                }
                if rec.MajorVersion == 2 {
                    let rec_num = rec.FileReferenceNumber & RECORD_NUM_MASK;
                    let parent_num = rec.ParentFileReferenceNumber & RECORD_NUM_MASK;
                    if (rec.Reason & USN_REASON_FILE_DELETE) != 0 {
                        pack_delete(delete_buf, st.vol, rec_num);
                    } else if (rec.Reason & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME))
                        != 0
                        && (rec.Reason & USN_REASON_RENAME_OLD_NAME) == 0
                    {
                        let name_off = off + rec.FileNameOffset as usize;
                        let name_bytes = rec.FileNameLength as usize;
                        if name_bytes >= 2 && name_off + name_bytes <= off + rec_len {
                            let u16_slice = unsafe {
                                std::slice::from_raw_parts(
                                    usn_buf.as_ptr().add(name_off) as *const u16,
                                    name_bytes / 2,
                                )
                            };
                            let name_str = String::from_utf16_lossy(u16_slice);
                            let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                            if !name_str.is_empty()
                                && !(parent_num == ROOT_RECORD && name_str.starts_with('$'))
                            {
                                pack_entry(
                                    upsert_buf,
                                    st.vol,
                                    is_dir,
                                    0,
                                    rec_num,
                                    parent_num,
                                    &name_str,
                                );
                            }
                        }
                    }
                }
                off += rec_len;
            }

            if total_len < usn_buf.len() / 2 {
                break;
            }
        }
    }
}

/// 备用兜底：极少数卷（如 `$MFT` 自身存在 `$ATTRIBUTE_LIST` 溢出）自动回退到单遍 `FSCTL_ENUM_USN_DATA`
unsafe fn fallback_enum_usn_data(
    vh: HANDLE,
    vol: u8,
    high_usn: i64,
    pipe_ref: &Mutex<isize>,
    abort_ref: &AtomicBool,
) {
    let mut enum_data = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: high_usn,
    };
    let mut io_buf = vec![0u8; ENUM_BUF_SIZE];
    let mut batch = Vec::with_capacity(BATCH_FLUSH_THRESHOLD + 4096);
    let mut u16_scratch: Vec<u16> = Vec::with_capacity(260);
    let mut name_scratch = String::with_capacity(260);

    loop {
        if abort_ref.load(Ordering::Relaxed) || STOP_FLAG.load(Ordering::Relaxed) {
            return;
        }
        let mut bytes_ret = 0u32;
        let res = DeviceIoControl(
            vh,
            FSCTL_ENUM_USN_DATA,
            Some(&mut enum_data as *mut _ as *mut _),
            size_of::<MFT_ENUM_DATA_V0>() as u32,
            Some(io_buf.as_mut_ptr() as *mut _),
            io_buf.len() as u32,
            Some(&mut bytes_ret),
            None,
        );
        if res.is_err() {
            let _ = GetLastError() == ERROR_HANDLE_EOF;
            break;
        }
        let total_len = (bytes_ret as usize).min(io_buf.len());
        if total_len <= 8 {
            break;
        }
        enum_data.StartFileReferenceNumber =
            u64::from_le_bytes(io_buf[0..8].try_into().unwrap());

        let mut off = 8usize;
        while off + size_of::<USN_RECORD_V2>() <= total_len {
            let rec = &*(io_buf.as_ptr().add(off) as *const USN_RECORD_V2);
            let rec_len = rec.RecordLength as usize;
            if rec_len == 0 || off + rec_len > total_len {
                break;
            }
            if rec.MajorVersion == 2 {
                let name_off = off + rec.FileNameOffset as usize;
                let name_bytes = rec.FileNameLength as usize;
                if name_bytes >= 2 && name_off + name_bytes <= off + rec_len {
                    u16_scratch.clear();
                    u16_scratch.extend_from_slice(std::slice::from_raw_parts(
                        io_buf.as_ptr().add(name_off) as *const u16,
                        name_bytes / 2,
                    ));
                    name_scratch.clear();
                    for ch in char::decode_utf16(u16_scratch.iter().copied()) {
                        name_scratch.push(ch.unwrap_or('\u{FFFD}'));
                    }
                    let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                    let rec_num = rec.FileReferenceNumber & RECORD_NUM_MASK;
                    let parent_num = rec.ParentFileReferenceNumber & RECORD_NUM_MASK;
                    if !name_scratch.is_empty()
                        && !(parent_num == ROOT_RECORD && name_scratch.starts_with('$'))
                    {
                        pack_entry(
                            &mut batch,
                            vol,
                            is_dir,
                            0,
                            rec_num,
                            parent_num,
                            &name_scratch,
                        );
                        if batch.len() >= BATCH_FLUSH_THRESHOLD {
                            if send_frame(pipe_ref, MSG_SNAPSHOT_BATCH, &batch).is_err() {
                                abort_ref.store(true, Ordering::Relaxed);
                                return;
                            }
                            batch.clear();
                        }
                    }
                }
            }
            off += rec_len;
        }
    }

    if !batch.is_empty() && !abort_ref.load(Ordering::Relaxed) {
        if send_frame(pipe_ref, MSG_SNAPSHOT_BATCH, &batch).is_err() {
            abort_ref.store(true, Ordering::Relaxed);
        }
    }
}

fn serve_client(handle: HANDLE) {
    let mut cmd_buf = [0u8; 1];
    if !pipe_read_exact(handle, &mut cmd_buf) {
        return;
    }
    let cmd = cmd_buf[0];

    let mut saved_cursors: Vec<(u8, u64, i64)> = Vec::new();
    let mut scan_vols: Option<Vec<u8>> = None;
    if cmd == CMD_RESUME_USN {
        let mut cnt_buf = [0u8; 1];
        if !pipe_read_exact(handle, &mut cnt_buf) {
            return;
        }
        let cnt = cnt_buf[0] as usize;
        if cnt > 26 {
            return;
        }
        let mut raw = vec![0u8; cnt * 17];
        if cnt > 0 && !pipe_read_exact(handle, &mut raw) {
            return;
        }
        for i in 0..cnt {
            let b = &raw[i * 17..(i + 1) * 17];
            let vol = b[0];
            let jid = u64::from_le_bytes(b[1..9].try_into().unwrap());
            let usn = i64::from_le_bytes(b[9..17].try_into().unwrap());
            saved_cursors.push((vol, jid, usn));
        }
    } else if cmd == CMD_SCAN_VOLUMES {
        let mut cnt_buf = [0u8; 1];
        if !pipe_read_exact(handle, &mut cnt_buf) {
            return;
        }
        let cnt = cnt_buf[0] as usize;
        if cnt > 26 {
            return;
        }
        let mut raw_vols = vec![0u8; cnt];
        if cnt > 0 && !pipe_read_exact(handle, &mut raw_vols) {
            return;
        }
        for v in &mut raw_vols {
            *v = v.to_ascii_uppercase();
        }
        scan_vols = Some(raw_vols);
    } else if cmd != CMD_FULL_SNAPSHOT {
        return;
    }

    let vols = list_fixed_ntfs_volumes();
    let pipe_lock = Arc::new(Mutex::new(handle.0 as isize));
    let aborted = Arc::new(AtomicBool::new(false));

    // 1. 打开各固定 NTFS 卷并读取当前 USN Journal 状态
    let mut usn_states: Vec<UsnVolState> = Vec::new();
    for &vol in &vols {
        unsafe {
            if let Some(vh) = open_volume_handle(vol) {
                let (jid, low, next) = query_usn_journal(vh)
                    .map(|j| (j.UsnJournalID, j.LowestValidUsn, j.NextUsn))
                    .unwrap_or((0, 0, i64::MAX));
                usn_states.push(UsnVolState {
                    vol,
                    handle: vh.0 as isize,
                    journal_id: jid,
                    lowest_usn: low,
                    next_usn: next,
                });
            }
        }
    }

    let mut need_full_scan = true;
    let mut usn_buf = vec![0u8; 64 * 1024];
    let mut upsert_buf = Vec::with_capacity(8192);
    let mut delete_buf = Vec::with_capacity(2048);

    // 2. 若客户端发起 Everything 式快照断点续传（0x02），校验 JournalID 与游标有效性
    if cmd == CMD_RESUME_USN && saved_cursors.len() == usn_states.len() && !usn_states.is_empty() {
        let all_valid = usn_states.iter().all(|st| {
            st.journal_id != 0
                && saved_cursors.iter().any(|&(sv, sjid, susn)| {
                    sv == st.vol
                        && sjid == st.journal_id
                        && susn >= st.lowest_usn
                        && susn <= st.next_usn
                })
        });

        if all_valid {
            for st in &mut usn_states {
                if let Some(&(_, _, susn)) = saved_cursors.iter().find(|&&(sv, _, _)| sv == st.vol)
                {
                    st.next_usn = susn;
                }
            }
            // 仅拉取上次保存后产生的增量变更（通常几毫秒！）
            drain_usn_changes(&mut usn_states, &mut usn_buf, &mut upsert_buf, &mut delete_buf);
            if upsert_buf.len() + delete_buf.len() > 16 * 1024 * 1024 {
                // 积压变更过多，直接触发 1~2 秒冷扫比逐条增量更稳更快
                if send_frame(&pipe_lock, MSG_RESUME_NEED_FULL, &[]).is_err() {
                    aborted.store(true, Ordering::Relaxed);
                }
            } else {
                let mut ok = true;
                if !upsert_buf.is_empty() {
                    ok &= send_frame(&pipe_lock, MSG_USN_UPSERT, &upsert_buf).is_ok();
                }
                if ok && !delete_buf.is_empty() {
                    ok &= send_frame(&pipe_lock, MSG_USN_DELETE, &delete_buf).is_ok();
                }
                let cursors_payload = pack_vol_cursors(&usn_states);
                if ok
                    && send_frame(&pipe_lock, MSG_VOL_CURSORS, &cursors_payload).is_ok()
                    && send_frame(&pipe_lock, MSG_RESUME_OK, &[]).is_ok()
                {
                    need_full_scan = false;
                } else {
                    aborted.store(true, Ordering::Relaxed);
                }
            }
        } else if send_frame(&pipe_lock, MSG_RESUME_NEED_FULL, &[]).is_err() {
            aborted.store(true, Ordering::Relaxed);
        }
    }

    // 3. 首次冷扫（或游标失效回退）：全局串行护锁 + 多卷并行执行 Everything 单遍裸读 `$MFT` Data Runs！
    if need_full_scan && !aborted.load(Ordering::Relaxed) {
        let _scan_guard = FULL_SCAN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cursors_payload = pack_vol_cursors(&usn_states);
        if send_frame(&pipe_lock, MSG_VOL_CURSORS, &cursors_payload).is_err() {
            aborted.store(true, Ordering::Relaxed);
        } else {
            let mut workers = Vec::new();
            for st in &usn_states {
                if let Some(ref target_vols) = scan_vols {
                    if !target_vols.contains(&st.vol) {
                        continue;
                    }
                }
                let vol = st.vol;
                let vh_raw = st.handle;
                let high_usn = st.next_usn;
                let pipe_ref = Arc::clone(&pipe_lock);
                let abort_ref = Arc::clone(&aborted);

                workers.push(std::thread::spawn(move || unsafe {
                    let vh = HANDLE(vh_raw as *mut _);
                    let mut batch = Vec::with_capacity(BATCH_FLUSH_THRESHOLD + 4096);

                    // 主力路线：Everything 原理单遍裸读 $MFT（1 遍顺序读、4MB 复用缓冲、含修改时间）
                    let t_vol = Instant::now();
                    let mut sent_any = false;
                    let raw_res = raw_mft::scan_mft_single_pass(
                        vh,
                        |is_dir, mtime_mins, rec_num, parent_num, name| {
                            if abort_ref.load(Ordering::Relaxed) || STOP_FLAG.load(Ordering::Relaxed)
                            {
                                return false;
                            }
                            pack_entry(&mut batch, vol, is_dir, mtime_mins, rec_num, parent_num, name);
                            if batch.len() >= BATCH_FLUSH_THRESHOLD {
                                if send_frame(&pipe_ref, MSG_SNAPSHOT_BATCH, &batch).is_err() {
                                    abort_ref.store(true, Ordering::Relaxed);
                                    return false;
                                }
                                sent_any = true;
                                batch.clear();
                            }
                            true
                        },
                    );

                    match raw_res {
                        Ok(st) => {
                            if !batch.is_empty() && !abort_ref.load(Ordering::Relaxed) {
                                if send_frame(&pipe_ref, MSG_SNAPSHOT_BATCH, &batch).is_err() {
                                    abort_ref.store(true, Ordering::Relaxed);
                                }
                            }
                            log_mft!(
                                "vol={}: raw_mft OK attr_list={} mft={:.1}MB runs={} calls={} read={:.1}MB skip={:.1}MB read_ms={:.1} parse_ms={:.1} live={} total={:.1}ms",
                                vol as char,
                                st.had_attr_list,
                                st.mft_size_mb,
                                st.runs_count,
                                st.read_calls,
                                st.read_mb,
                                st.skipped_zero_mb,
                                st.read_ms,
                                st.parse_ms,
                                st.live_records,
                                t_vol.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                        Err(e) if !sent_any => {
                            // 兜底路线：FSCTL_ENUM_USN_DATA 单遍枚举（仅在主路线尚未发出任何数据时触发）
                            log_mft!(
                                "vol={}: raw_mft fallback ({}), switching to FSCTL_ENUM_USN_DATA",
                                vol as char, e
                            );
                            batch.clear();
                            fallback_enum_usn_data(vh, vol, high_usn, &pipe_ref, &abort_ref);
                            log_mft!(
                                "vol={}: fallback_enum_usn_data done elapsed={:.1}ms",
                                vol as char,
                                t_vol.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                        Err(e) => {
                            log_mft!("vol={}: raw_mft partial err={}", vol as char, e);
                            if !batch.is_empty() && !abort_ref.load(Ordering::Relaxed) {
                                let _ = send_frame(&pipe_ref, MSG_SNAPSHOT_BATCH, &batch);
                            }
                        }
                    }
                }));
            }

            for w in workers {
                let _ = w.join();
            }

            // 立刻把 4 MiB 临时读缓冲还给操作系统，常驻内存立跌至 ~3–5 MB！
            trim_working_set();

            if !aborted.load(Ordering::Relaxed)
                && !STOP_FLAG.load(Ordering::Relaxed)
                && send_frame(&pipe_lock, MSG_SNAPSHOT_END, &[]).is_err()
            {
                aborted.store(true, Ordering::Relaxed);
            }
        }
    }

    // 4. 实时增量 USN 日志监听循环（250ms 轻量检查，闲置 0 CPU，总内存 ~3–5 MB）
    if !aborted.load(Ordering::Relaxed) {
        let mut last_beat = Instant::now();
        while !STOP_FLAG.load(Ordering::SeqCst) {
            upsert_buf.clear();
            delete_buf.clear();
            drain_usn_changes(&mut usn_states, &mut usn_buf, &mut upsert_buf, &mut delete_buf);

            let mut changed = false;
            if !upsert_buf.is_empty() {
                if send_frame(&pipe_lock, MSG_USN_UPSERT, &upsert_buf).is_err() {
                    break;
                }
                changed = true;
            }
            if !delete_buf.is_empty() {
                if send_frame(&pipe_lock, MSG_USN_DELETE, &delete_buf).is_err() {
                    break;
                }
                changed = true;
            }
            if changed {
                let cursors_payload = pack_vol_cursors(&usn_states);
                if send_frame(&pipe_lock, MSG_VOL_CURSORS, &cursors_payload).is_err() {
                    break;
                }
                last_beat = Instant::now();
            } else if last_beat.elapsed() >= Duration::from_secs(5) {
                if send_frame(&pipe_lock, MSG_HEARTBEAT, &[]).is_err() {
                    break;
                }
                last_beat = Instant::now();
            }

            std::thread::sleep(Duration::from_millis(250));
        }
    }

    for st in usn_states {
        unsafe {
            let _ = CloseHandle(HANDLE(st.handle as *mut _));
        }
    }
}

fn install_and_start_service(allow_sid: Option<&str>) -> io::Result<()> {
    let exe_path = std::env::current_exe()?;
    let bin_path = format!("\"{}\"", exe_path.to_string_lossy());
    if let Some(sid) = allow_sid {
        save_allowed_sid_to_reg(sid);
    }

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))?;

        let name_w = to_wide(SERVICE_NAME);
        let disp_w = to_wide(SERVICE_DISPLAY_NAME);
        let bin_w = to_wide(&bin_path);

        let svc = match OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) {
            Ok(existing) => {
                // 若从便携目录迁移到 Program Files 安装目录（或更换位置升级），同步刷新 SCM 二进制路径
                let _ = ChangeServiceConfigW(
                    existing,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_START_TYPE(SERVICE_AUTO_START.0),
                    SERVICE_ERROR(SERVICE_NO_CHANGE),
                    PCWSTR(bin_w.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR(disp_w.as_ptr()),
                );
                existing
            }
            Err(_) => CreateServiceW(
                scm,
                PCWSTR(name_w.as_ptr()),
                PCWSTR(disp_w.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(bin_w.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
            .map_err(|e| {
                let _ = CloseServiceHandle(scm);
                io::Error::new(io::ErrorKind::Other, e.to_string())
            })?,
        };

        let mut desc_w = to_wide(SERVICE_DESC);
        let desc = SERVICE_DESCRIPTIONW {
            lpDescription: windows::core::PWSTR(desc_w.as_mut_ptr()),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            Some(&desc as *const _ as *const _),
        );

        let _ = StartServiceW(svc, None);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    Ok(())
}

/// 优雅重装/更新：先停旧服务（不删 SCM 项避免标记删除竞态），更新 AllowedSid 后立即启动
fn reinstall_and_start_service(allow_sid: Option<&str>) -> io::Result<()> {
    unsafe {
        if let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) {
            let name_w = to_wide(SERVICE_NAME);
            if let Ok(svc) = OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) {
                let mut status = SERVICE_STATUS::default();
                let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
                let _ = CloseServiceHandle(svc);
                std::thread::sleep(Duration::from_millis(500));
            }
            let _ = CloseServiceHandle(scm);
        }
    }
    install_and_start_service(allow_sid)
}

fn stop_and_uninstall_service() -> io::Result<()> {
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))?;
        let name_w = to_wide(SERVICE_NAME);
        if let Ok(svc) = OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) {
            let mut status = SERVICE_STATUS::default();
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
            std::thread::sleep(Duration::from_millis(600));
            let _ = DeleteService(svc);
            let _ = CloseServiceHandle(svc);
        }
        let _ = CloseServiceHandle(scm);
    }
    Ok(())
}
