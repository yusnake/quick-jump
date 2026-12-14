use crate::config::ShortcutKind;
use crate::win32_bridge::{to_wide, AppEvent};
use flume::Sender;
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::smallvec;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

#[derive(Clone)]
struct IconJob {
    cache_key: String,
    target: String,
    kind: ShortcutKind,
}

struct WorkQueue {
    /// LIFO 栈式队列：用户快速连续打字时，最新搜索结果的图标永远插队优先加载，绝不被旧查询的慢 .lnk 堵死！
    stack: Mutex<(Vec<IconJob>, HashSet<String>)>,
    cv: Condvar,
}

static ICON_CACHE: OnceLock<RwLock<HashMap<String, Option<Arc<RenderImage>>>>> = OnceLock::new();
static WORK_QUEUE: OnceLock<WorkQueue> = OnceLock::new();
static NOTIFY_TX: OnceLock<Sender<AppEvent>> = OnceLock::new();
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static REFRESH_GATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

fn refresh_gate() -> &'static (Mutex<bool>, Condvar) {
    REFRESH_GATE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn cache() -> &'static RwLock<HashMap<String, Option<Arc<RenderImage>>>> {
    ICON_CACHE.get_or_init(|| RwLock::new(HashMap::with_capacity(128)))
}

fn queue() -> &'static WorkQueue {
    WORK_QUEUE.get_or_init(|| WorkQueue {
        stack: Mutex::new((Vec::with_capacity(64), HashSet::with_capacity(64))),
        cv: Condvar::new(),
    })
}

/// 启动后台 2 线程异步图标提取池，并预热 4 个通用原生 Windows 兜底图标（0 磁盘 IO）。
/// 保证 UI 主线程 render() 永远 0ms、绝不调用 SHGetFileInfoW！
pub fn init_icon_worker(event_tx: Sender<AppEvent>) {
    let _ = NOTIFY_TX.set(event_tx);
    if WORKER_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    // 单一常驻防抖合并通知线程：20ms 内多批图标就绪合并发 1 次 UI 刷新，0 短命线程抖动、静置 0 CPU
    std::thread::Builder::new()
        .name("qj-icon-notify".into())
        .spawn(|| {
            let (mu, cv) = refresh_gate();
            loop {
                {
                    let mut pending = match mu.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    while !*pending {
                        pending = match cv.wait(pending) {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
                if let Ok(mut pending) = mu.lock() {
                    *pending = false;
                }
                if let Some(tx) = NOTIFY_TX.get() {
                    let _ = tx.send(AppEvent::IconsUpdated);
                }
            }
        })
        .ok();

    // 启动 2 个 STA 后台图标工作线程：即便某个异常 .lnk/OneDrive 占位符阻塞了其中一个线程，另一线程仍毫秒级出图
    for worker_idx in 0..2 {
        std::thread::Builder::new()
            .name(format!("qj-icon-{}", worker_idx))
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }

                // 0 号线程启动瞬间预热 4 个全通用系统兜底图标（走 SHGFI_USEFILEATTRIBUTES，纯内存 <2ms）
                if worker_idx == 0 {
                    prewarm_universal_fallbacks();
                }

                let q = queue();
                loop {
                    let job = {
                        let mut guard = match q.stack.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        while guard.0.is_empty() {
                            guard = match q.cv.wait(guard) {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                        }
                        // LIFO：永远弹出最新入队的图标请求
                        guard.0.pop()
                    };

                    let Some(job) = job else {
                        continue;
                    };

                    // 可能已被另一工作线程抢先缓存
                    let already_cached = cache()
                        .read()
                        .map(|g| g.contains_key(&job.cache_key))
                        .unwrap_or(false);

                    if !already_cached {
                        let (query_path, use_attrs, attrs) =
                            resolve_icon_query_bg(&job.cache_key, &job.target, &job.kind);
                        let extracted = extract_sh_icon(&query_path, use_attrs, attrs);

                        if let Ok(mut guard) = cache().write() {
                            // 防止长期运行缓存无限膨胀（最多 320 个图标，内存 < 1.5 MB）
                            if guard.len() > 320 {
                                guard.retain(|k, _| k.starts_with("__") || k.starts_with("ext:"));
                            }
                            guard.insert(job.cache_key.clone(), extracted);
                        }
                        schedule_ui_refresh();
                    }

                    if let Ok(mut guard) = q.stack.lock() {
                        guard.1.remove(&job.cache_key);
                    }
                }
            })
            .ok();
    }
}

fn prewarm_universal_fallbacks() {
    let presets = [
        ("__folder__", r"C:\Windows", true, FILE_ATTRIBUTE_DIRECTORY.0),
        ("__app__", "app.exe", true, FILE_ATTRIBUTE_NORMAL.0),
        ("__file__", "file.txt", true, FILE_ATTRIBUTE_NORMAL.0),
        ("__url__", "quickjump.url", true, FILE_ATTRIBUTE_NORMAL.0),
    ];
    for (key, path, use_attrs, attrs) in presets {
        let img = extract_sh_icon(path, use_attrs, attrs);
        if let Ok(mut guard) = cache().write() {
            guard.insert(key.to_string(), img);
        }
    }
    schedule_ui_refresh();
}

/// 合并图标就绪刷新通知（唤醒单一常驻合并线程，0 短命线程创建）
fn schedule_ui_refresh() {
    let (mu, cv) = refresh_gate();
    if let Ok(mut pending) = mu.lock() {
        if !*pending {
            *pending = true;
            cv.notify_one();
        }
    }
}

/// UI 线程专用的 0ms 零阻塞取图标接口：
/// - 0 磁盘 IO、0 `Path::exists()`、0 `SHGetFileInfoW`！
/// - 命中内存缓存直接纳秒返回；未命中立即后台入队并先返回已预热的通用原生图标占位，就绪后自动热刷。
pub fn get_icon(target: &str, kind: &ShortcutKind) -> Option<Arc<RenderImage>> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (cache_key, fallback_key) = classify_icon_key_fast(trimmed, kind);

    if let Ok(guard) = cache().read() {
        if let Some(hit) = guard.get(&cache_key) {
            return hit.clone();
        }
        // 未命中：先拿通用兜底图标，同时投递后台异步提取
        let fallback = guard.get(fallback_key).cloned().flatten();
        drop(guard);
        enqueue_icon_job(cache_key, trimmed, kind);
        return fallback;
    }

    enqueue_icon_job(cache_key, trimmed, kind);
    None
}

fn enqueue_icon_job(cache_key: String, target: &str, kind: &ShortcutKind) {
    let q = queue();
    if let Ok(mut guard) = q.stack.lock() {
        if guard.1.contains(&cache_key) {
            return;
        }
        // 队列过长时淘汰最旧的未消费任务，优先保证用户当前眼前结果的图标秒出
        if guard.0.len() >= 64 {
            let dropped = guard.0.remove(0);
            guard.1.remove(&dropped.cache_key);
        }
        guard.1.insert(cache_key.clone());
        guard.0.push(IconJob {
            cache_key,
            target: target.to_string(),
            kind: kind.clone(),
        });
        q.cv.notify_one();
    }
}

/// 纯字符串分类（严禁调用任何文件系统 syscall），返回 (cache_key, fallback_key)
fn classify_icon_key_fast(target: &str, kind: &ShortcutKind) -> (String, &'static str) {
    let low = target.to_lowercase();

    if *kind == ShortcutKind::Folder {
        return ("__folder__".into(), "__folder__");
    }
    if *kind == ShortcutKind::Url || low.starts_with("http://") || low.starts_with("https://") {
        return ("__url__".into(), "__url__");
    }
    if low.starts_with("ms-settings:") {
        return ("__ms_settings__".into(), "__app__");
    }
    if low.starts_with("ms-screenclip:") {
        return ("__snip__".into(), "__app__");
    }
    if low.starts_with("shell:") {
        return ("__explorer__".into(), "__folder__");
    }
    if *kind == ShortcutKind::Cmd {
        return (format!("cmd:{}", low), "__app__");
    }
    if !target.contains('\\') && !target.contains('/') {
        return (format!("sys:{}", low), "__app__");
    }
    if low.ends_with(".exe")
        || low.ends_with(".lnk")
        || low.ends_with(".ico")
        || low.ends_with(".cpl")
        || low.ends_with(".msc")
    {
        return (format!("path:{}", low), "__app__");
    }
    if let Some(ext) = Path::new(target).extension().and_then(|e| e.to_str()) {
        let ext_low = ext.to_lowercase();
        return (format!("ext:{}", ext_low), "__file__");
    }
    ("__file__".into(), "__file__")
}

/// 仅在后台工作线程调用：将缓存键解析为 `SHGetFileInfoW` 所需路径与属性
fn resolve_icon_query_bg(
    cache_key: &str,
    target: &str,
    _kind: &ShortcutKind,
) -> (String, bool, u32) {
    match cache_key {
        "__folder__" => (r"C:\Windows".into(), true, FILE_ATTRIBUTE_DIRECTORY.0),
        "__url__" => ("quickjump.url".into(), true, FILE_ATTRIBUTE_NORMAL.0),
        "__app__" => ("app.exe".into(), true, FILE_ATTRIBUTE_NORMAL.0),
        "__file__" => ("file.txt".into(), true, FILE_ATTRIBUTE_NORMAL.0),
        "__ms_settings__" => {
            let sys_settings = r"C:\Windows\ImmersiveControlPanel\SystemSettings.exe";
            if Path::new(sys_settings).exists() {
                (sys_settings.into(), false, 0)
            } else {
                (r"C:\Windows\System32\control.exe".into(), false, 0)
            }
        }
        "__snip__" => {
            let snip = r"C:\Windows\System32\SnippingTool.exe";
            if Path::new(snip).exists() {
                (snip.into(), false, 0)
            } else {
                (r"C:\Windows\System32\mspaint.exe".into(), false, 0)
            }
        }
        "__explorer__" => (r"C:\Windows\explorer.exe".into(), false, 0),
        _ => {
            if let Some(ext) = cache_key.strip_prefix("ext:") {
                return (format!("file.{}", ext), true, FILE_ATTRIBUTE_NORMAL.0);
            }
            if cache_key.starts_with("cmd:") {
                let low = target.to_lowercase();
                if low.contains("sysdm.cpl") {
                    return (r"C:\Windows\System32\sysdm.cpl".into(), false, 0);
                }
                if let Some((prog, _)) = target.split_once(' ') {
                    let sys_prog = format!(r"C:\Windows\System32\{}", prog.trim());
                    if Path::new(&sys_prog).exists() {
                        return (sys_prog, false, 0);
                    }
                }
                return ("app.exe".into(), true, FILE_ATTRIBUTE_NORMAL.0);
            }
            if cache_key.starts_with("sys:") {
                let sys_path = format!(r"C:\Windows\System32\{}", target);
                if Path::new(&sys_path).exists() {
                    return (sys_path, false, 0);
                }
                return ("app.exe".into(), true, FILE_ATTRIBUTE_NORMAL.0);
            }
            // path: 对应真实磁盘上的 .exe / .lnk / .ico / .cpl / .msc
            (target.to_string(), false, 0)
        }
    }
}

fn extract_sh_icon(path: &str, use_attrs: bool, attrs: u32) -> Option<Arc<RenderImage>> {
    unsafe {
        let wide = to_wide(path);
        let mut shfi = SHFILEINFOW::default();
        let mut flags = SHGFI_ICON | SHGFI_LARGEICON;
        if use_attrs {
            flags |= SHGFI_USEFILEATTRIBUTES;
        }
        let res = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(attrs),
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        if res == 0 || shfi.hIcon.is_invalid() {
            return None;
        }
        let img = hicon_to_render_image(shfi.hIcon);
        let _ = DestroyIcon(shfi.hIcon);
        img
    }
}

unsafe fn hicon_to_render_image(hicon: HICON) -> Option<Arc<RenderImage>> {
    let mut ii = ICONINFO::default();
    if GetIconInfo(hicon, &mut ii).is_err() {
        return None;
    }

    let result = (|| -> Option<Arc<RenderImage>> {
        if ii.hbmColor.is_invalid() {
            return None;
        }
        let mut bmp = BITMAP::default();
        if GetObjectW(
            ii.hbmColor.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut _ as *mut _),
        ) == 0
        {
            return None;
        }
        let w = bmp.bmWidth.clamp(1, 256) as u32;
        let h = bmp.bmHeight.clamp(1, 256) as u32;

        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return None;
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc,
            ii.hbmColor,
            0,
            h,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        if lines == 0 {
            let _ = ReleaseDC(None, hdc);
            return None;
        }

        // 兼容无 Alpha 通道的传统老式 ICO：如果所有 alpha 均为 0，用 hbmMask 恢复透明度
        let has_alpha = pixels.chunks_exact(4).any(|px| px[3] != 0);
        if !has_alpha && !ii.hbmMask.is_invalid() {
            let mut mask_pixels = vec![0u8; (w * h * 4) as usize];
            let mask_lines = GetDIBits(
                hdc,
                ii.hbmMask,
                0,
                h,
                Some(mask_pixels.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if mask_lines > 0 {
                for (px, mpx) in pixels.chunks_exact_mut(4).zip(mask_pixels.chunks_exact(4)) {
                    px[3] = if mpx[0] == 0 { 255 } else { 0 };
                }
            } else {
                for px in pixels.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }

        let _ = ReleaseDC(None, hdc);

        // GPUI RenderImage 原生期望 BGRA 字节序，而 Win32 GetDIBits 32bpp BI_RGB 输出本身就是 BGRA！
        let rgba_buf = RgbaImage::from_raw(w, h, pixels)?;
        let frame = Frame::new(rgba_buf);
        Some(Arc::new(RenderImage::new(smallvec![frame])))
    })();

    if !ii.hbmColor.is_invalid() {
        let _ = DeleteObject(ii.hbmColor.into());
    }
    if !ii.hbmMask.is_invalid() {
        let _ = DeleteObject(ii.hbmMask.into());
    }
    result
}
