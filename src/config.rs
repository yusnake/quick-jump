use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Dark,
    Light,
    System,
}

impl Default for ThemeMode {
    fn default() -> Self {
        Self::System
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ShortcutKind {
    Folder,
    App,
    Url,
    Cmd,
}

impl Default for ShortcutKind {
    fn default() -> Self {
        Self::Folder
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Shortcut {
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub kind: Option<ShortcutKind>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    /// 是否显示在主界面底部的「自定义快捷栏」（仅用户自己添加或显式开启的才显示，自动预置的文件夹默认不占底栏）
    #[serde(default)]
    pub in_quick_bar: bool,
}

impl Shortcut {
    pub fn resolved_kind(&self) -> ShortcutKind {
        if let Some(k) = &self.kind {
            return k.clone();
        }
        let t = self.target.trim();
        let low = t.to_ascii_lowercase();
        if low.starts_with("http://") || low.starts_with("https://") {
            return ShortcutKind::Url;
        }
        if low.ends_with(".exe")
            || low.ends_with(".lnk")
            || low.ends_with(".bat")
            || low.ends_with(".cmd")
            || low.ends_with(".msc")
            || low.ends_with(".cpl")
        {
            ShortcutKind::App
        } else {
            ShortcutKind::Folder
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileManagerEntry {
    /// 唯一标识（小写，如 "arke"、"onecommander"、"totalcmd"）
    pub id: String,
    /// 显示名称（如 "Arke"、"OneCommander"）
    pub name: String,
    /// 可执行文件完整路径
    pub exe: String,
    /// 打开目录参数模板（支持 `{dir}` 占位符，默认 `"{dir}"`）
    #[serde(default = "default_open_args")]
    pub open_args: String,
    /// 定位文件参数模板（支持 `{file}` / `{dir}`，留空则用 open_args 打开父目录）
    #[serde(default)]
    pub reveal_args: String,
    /// 是否参与文件对话框自动静默切目录 & 吸合栏「已打开」目录列表
    #[serde(default = "default_true")]
    pub auto_switch: bool,
}

fn default_open_args() -> String {
    "\"{dir}\"".to_string()
}

impl FileManagerEntry {
    pub fn process_name_lower(&self) -> String {
        Path::new(self.exe.trim())
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    }

    /// 根据 exe 路径自动识别主流文件管理器预设参数（未知软件默认 `"{dir}"`）
    pub fn from_exe_path(exe_path: &str, custom_name: Option<&str>) -> Self {
        let exe = exe_path.trim().trim_matches('"').to_string();
        let file_lower = Path::new(&exe)
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let stem = Path::new(&exe)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "自定义管理器".to_string());

        let (preset_id, preset_name, open_args, reveal_args) = match file_lower.as_str() {
            "arke.exe" => ("arke", "Arke", "\"{dir}\"", ""),
            "files.exe" | "files-stable.exe" | "files-preview.exe" | "files-dev.exe" => {
                ("files", "Files", "\"{dir}\"", "")
            }
            "onecommander.exe" => ("onecommander", "OneCommander", "\"{dir}\"", ""),
            "totalcmd64.exe" | "totalcmd.exe" => (
                "totalcmd",
                "Total Commander",
                "/O /T /L=\"{dir}\"",
                "/O /T /L=\"{file}\"",
            ),
            "dopus.exe" | "dopusrt.exe" => ("dopus", "Directory Opus", "\"{dir}\"", ""),
            "xyplorer.exe" => (
                "xyplorer",
                "XYplorer",
                "\"{dir}\"",
                "/select=\"{file}\"",
            ),
            "doublecmd.exe" => ("doublecmd", "Double Commander", "-C -T \"{dir}\"", ""),
            "freecommander.exe" => (
                "freecommander",
                "FreeCommander",
                "/C /T /L=\"{dir}\"",
                "",
            ),
            "q-dir.exe" | "q-dir_x64.exe" => ("qdir", "Q-Dir", "\"{dir}\"", ""),
            _ => ("", "", "\"{dir}\"", ""),
        };

        let user_name = custom_name.map(str::trim).filter(|s| !s.is_empty());
        let name = user_name
            .map(|s| s.to_string())
            .or_else(|| (!preset_name.is_empty()).then(|| preset_name.to_string()))
            .unwrap_or_else(|| stem.clone());

        let id = if !preset_id.is_empty() && user_name.is_none() {
            preset_id.to_string()
        } else {
            let slug: String = stem
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if slug.is_empty() {
                name.to_lowercase()
            } else {
                slug
            }
        };

        Self {
            id,
            name,
            exe,
            open_args: open_args.to_string(),
            reveal_args: reveal_args.to_string(),
            auto_switch: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// 界面主题："dark"（深色）、"light"（浅色）、"system"（跟随系统）
    #[serde(default)]
    pub theme: ThemeMode,
    /// 默认目录打开器："explorer"、已配置管理器的 id/名称，或兼容旧版的 exe 完整路径
    #[serde(default = "default_file_manager")]
    pub file_manager: String,
    /// 内置 Windows 资源管理器是否参与对话框自动后台切换 & 吸合栏「已打开」目录
    #[serde(default = "default_true")]
    pub explorer_auto_switch: bool,
    /// 已配置的第三方文件管理器列表（可分别设为默认 / 勾选参与自动联动）
    #[serde(default)]
    pub file_managers: Vec<FileManagerEntry>,
    /// 双击 Ctrl 判定窗口（毫秒）
    #[serde(default = "default_double_ctrl_ms")]
    pub double_ctrl_ms: u64,
    /// 是否启用文件对话框底部吸合工具栏
    #[serde(default = "default_true")]
    pub enable_dialog_dock: bool,
    /// 文件对话框打开期间，点击 Explorer 或 Arke 窗口时是否自动切换对话框目录（Listary 同款 Quick Switch）
    #[serde(default = "default_true")]
    pub enable_auto_switch: bool,
    /// 索引最大目录深度（防止过深缓存树吃内存）
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    /// 实时索引的根目录列表
    #[serde(default)]
    pub index_roots: Vec<String>,
    /// 排除的目录名称（大小写不敏感匹配）
    #[serde(default = "default_exclude_dirs")]
    pub exclude_dirs: Vec<String>,
    /// 双击 Ctrl 面板自定义快速访问路径与快捷方式
    #[serde(default)]
    pub shortcuts: Vec<Shortcut>,
}

fn default_file_manager() -> String {
    "explorer".to_string()
}

fn default_double_ctrl_ms() -> u64 {
    360
}

fn default_true() -> bool {
    true
}

fn default_max_depth() -> usize {
    6
}

fn default_exclude_dirs() -> Vec<String> {
    [
        "AppData",
        "Windows",
        "ProgramData",
        "node_modules",
        ".git",
        ".venv",
        "venv",
        "target",
        "__pycache__",
        "$Recycle.Bin",
        "System Volume Information",
        "xwechat_files",
        "Tencent Files",
        "WinSxS",
        "Cache",
        "Code Cache",
        "GPUCache",
        ".nuget",
        ".cargo",
        ".gradle",
        "Recovery",
        "PerfLogs",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

impl AppConfig {
    pub fn generate_default() -> Self {
        let userprofile = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Public".into());
        let desktop = format!("{}\\Desktop", userprofile);
        let downloads = format!("{}\\Downloads", userprofile);
        let documents = format!("{}\\Documents", userprofile);

        let mut index_roots = vec![desktop.clone(), downloads.clone(), documents.clone()];
        if Path::new("D:\\").exists() {
            index_roots.push("D:\\".to_string());
        }
        // 开始菜单程序目录（用于秒搜已安装软件）
        let start_menu_all = r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs";
        if Path::new(start_menu_all).exists() {
            index_roots.push(start_menu_all.to_string());
        }
        let start_menu_user = format!(
            "{}\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs",
            userprofile
        );
        if Path::new(&start_menu_user).exists() {
            index_roots.push(start_menu_user);
        }

        let mut shortcuts = vec![
            Shortcut {
                name: "桌面".into(),
                target: desktop.clone(),
                kind: Some(ShortcutKind::Folder),
                group: Some("常用".into()),
                alias: Some("zm".into()),
                in_quick_bar: false,
            },
            Shortcut {
                name: "下载目录".into(),
                target: downloads,
                kind: Some(ShortcutKind::Folder),
                group: Some("常用".into()),
                alias: Some("xz".into()),
                in_quick_bar: false,
            },
            Shortcut {
                name: "文档".into(),
                target: documents,
                kind: Some(ShortcutKind::Folder),
                group: Some("常用".into()),
                alias: Some("wd".into()),
                in_quick_bar: false,
            },
        ];

        // 自动检测本机常见目录，存在即预置方便开箱即用
        let mut maybe_folders: Vec<(&str, String, &str, &str)> = Vec::new();
        if let Ok(od) = std::env::var("OneDrive") {
            let trimmed = od.trim().to_string();
            if !trimmed.is_empty() {
                maybe_folders.push(("OneDrive", trimmed, "云盘", "onedrive"));
            }
        }
        maybe_folders.push(("D 盘根目录", r"D:\".into(), "磁盘", "d"));
        for (name, path, group, alias) in maybe_folders {
            if Path::new(&path).exists() {
                shortcuts.push(Shortcut {
                    name: name.into(),
                    target: path,
                    kind: Some(ShortcutKind::Folder),
                    group: Some(group.into()),
                    alias: Some(alias.into()),
                    in_quick_bar: false,
                });
            }
        }

        let arke_path = format!("{}\\AppData\\Local\\Programs\\Arke\\arke.exe", userprofile);
        if Path::new(&arke_path).exists() {
            shortcuts.push(Shortcut {
                name: "Arke 文件管理".into(),
                target: arke_path,
                kind: Some(ShortcutKind::App),
                group: Some("工具".into()),
                alias: Some("arke".into()),
                in_quick_bar: false,
            });
        }

        let mut cfg = Self {
            theme: ThemeMode::System,
            file_manager: default_file_manager(),
            explorer_auto_switch: true,
            file_managers: Vec::new(),
            double_ctrl_ms: default_double_ctrl_ms(),
            enable_dialog_dock: true,
            enable_auto_switch: true,
            max_depth: default_max_depth(),
            index_roots,
            exclude_dirs: default_exclude_dirs(),
            shortcuts,
        };
        cfg.discover_and_normalize_file_managers();
        cfg
    }

    /// 首次启动或旧版升级时自动发现本机已安装的常见第三方文件管理器（零手动迁移）
    pub fn discover_and_normalize_file_managers(&mut self) {
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        let pf86 =
            std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());

        // 仅当列表为空时执行开箱自动扫描（避免用户删掉某个管理器后下次重启又冒回来）
        if self.file_managers.is_empty() {
            let candidates = [
                format!(r"{}\Programs\Arke\arke.exe", local),
                format!(r"{}\Microsoft\WindowsApps\files-stable.exe", local),
                format!(r"{}\OneCommander\OneCommander.exe", local),
                format!(r"{}\OneCommander\OneCommander.exe", pf),
                r"C:\OneCommander\OneCommander.exe".to_string(),
                format!(r"{}\GPSoftware\Directory Opus\dopus.exe", pf),
                r"C:\totalcmd\TOTALCMD64.EXE".to_string(),
                format!(r"{}\totalcmd\TOTALCMD64.EXE", pf),
                format!(r"{}\XYplorer\XYplorer.exe", pf86),
                format!(r"{}\Double Commander\doublecmd.exe", pf),
                format!(r"{}\FreeCommander XE\FreeCommander.exe", pf),
            ];
            for path in candidates {
                if !path.is_empty() && Path::new(&path).exists() {
                    let entry = FileManagerEntry::from_exe_path(&path, None);
                    if !self
                        .file_managers
                        .iter()
                        .any(|m| m.exe.eq_ignore_ascii_case(&entry.exe) || m.id.eq_ignore_ascii_case(&entry.id))
                    {
                        self.file_managers.push(entry);
                    }
                }
            }
        }

        // 兼容旧配置：如果 file_manager 直接写了某个存在的 .exe 完整路径，自动收入列表
        let fm_trim = self.file_manager.trim().to_string();
        if !fm_trim.is_empty()
            && !fm_trim.eq_ignore_ascii_case("explorer")
            && (fm_trim.contains('\\') || fm_trim.contains('/'))
            && Path::new(&fm_trim).exists()
        {
            if let Some(existing) = self
                .file_managers
                .iter()
                .find(|m| m.exe.eq_ignore_ascii_case(&fm_trim))
            {
                self.file_manager = existing.id.clone();
            } else {
                let entry = FileManagerEntry::from_exe_path(&fm_trim, None);
                self.file_manager = entry.id.clone();
                self.file_managers.push(entry);
            }
        }
    }

    pub fn active_file_manager(&self) -> Option<&FileManagerEntry> {
        let key = self.file_manager.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("explorer") {
            return None;
        }
        self.file_managers.iter().find(|m| {
            m.id.eq_ignore_ascii_case(key)
                || m.name.eq_ignore_ascii_case(key)
                || m.exe.eq_ignore_ascii_case(key)
        })
    }

    pub fn is_default_explorer(&self) -> bool {
        self.active_file_manager().is_none()
    }

    pub fn active_file_manager_label(&self) -> String {
        self.active_file_manager()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| "Explorer".to_string())
    }

    /// 统一数据目录解析（双模自动适配）：
    /// 1. 开发/测试（位于 `target\...` 下）：项目根目录；
    /// 2. 绿色便携版（位于普通可写目录且不在 Program Files 下）：程序所在目录；
    /// 3. 安装包版（如 `C:\Program Files\QuickJump` 等只读目录）：自动落到 `%LOCALAPPDATA%\QuickJump`。
    pub fn data_dir() -> &'static Path {
        static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
        DATA_DIR.get_or_init(|| {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .unwrap_or_else(|| PathBuf::from("."));

            // 开发/测试阶段若运行在 target\... 目录下，优先使用项目根目录
            for anc in exe_dir.ancestors() {
                if anc.file_name().and_then(|n| n.to_str()) == Some("target") {
                    if let Some(proj_root) = anc.parent() {
                        if proj_root.join("Cargo.toml").exists() {
                            return proj_root.to_path_buf();
                        }
                    }
                }
            }

            let exe_low = exe_dir.to_string_lossy().to_lowercase();
            let in_program_files = exe_low.contains("\\program files\\")
                || exe_low.ends_with("\\program files")
                || exe_low.contains("\\program files (x86)\\")
                || exe_low.ends_with("\\program files (x86)");

            if !in_program_files && is_dir_writable(&exe_dir) {
                return exe_dir;
            }

            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                if !local.trim().is_empty() {
                    let app_data = PathBuf::from(local).join("QuickJump");
                    let _ = fs::create_dir_all(&app_data);
                    return app_data;
                }
            }
            exe_dir
        })
    }

    pub fn config_path() -> PathBuf {
        Self::data_dir().join("config.toml")
    }

    pub fn recent_path() -> PathBuf {
        Self::data_dir().join("recent.toml")
    }

    pub fn load_or_create() -> (Self, Option<SystemTime>) {
        let path = Self::config_path();
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(mut cfg) = toml::from_str::<AppConfig>(&content) {
                    let had_empty = cfg.file_managers.is_empty();
                    cfg.discover_and_normalize_file_managers();
                    if had_empty && !cfg.file_managers.is_empty() {
                        let _ = cfg.save();
                    }
                    let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
                    return (cfg, mtime);
                }
            }
        }
        let cfg = Self::generate_default();
        let _ = cfg.save();
        let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        (cfg, mtime)
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();
        let header = "# QuickJump 配置文件（保存后自动热重载，无需重启）\n\
# file_manager 可选：\"explorer\" 或下方 [[file_managers]] 中任意管理器的 id/名称\n\n";
        let body = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&path, format!("{}{}", header, body)).map_err(|e| e.to_string())
    }

    pub fn toggle_shortcut(&mut self, name: String, target: String, is_dir: bool) -> bool {
        let norm = target.trim().trim_end_matches('\\').to_lowercase();
        if let Some(pos) = self
            .shortcuts
            .iter()
            .position(|s| s.target.trim().trim_end_matches('\\').to_lowercase() == norm)
        {
            self.shortcuts.remove(pos);
            let _ = self.save();
            return false;
        }
        self.shortcuts.insert(
            0,
            Shortcut {
                name,
                target,
                kind: Some(if is_dir {
                    ShortcutKind::Folder
                } else {
                    ShortcutKind::App
                }),
                group: Some("收藏".into()),
                alias: None,
                in_quick_bar: true,
            },
        );
        let _ = self.save();
        true
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecentStore {
    #[serde(default)]
    pub paths: Vec<String>,
}

impl RecentStore {
    pub fn load() -> Self {
        let path = AppConfig::recent_path();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(store) = toml::from_str::<RecentStore>(&text) {
                return store;
            }
        }
        Self::default()
    }

    pub fn record(&mut self, target: &str) {
        let clean = target.trim().to_string();
        if clean.is_empty() {
            return;
        }
        let low = clean.to_lowercase();
        self.paths.retain(|p| p.to_lowercase() != low);
        self.paths.insert(0, clean);
        self.paths.truncate(20);
        if let Ok(body) = toml::to_string_pretty(self) {
            let path = AppConfig::recent_path();
            std::thread::spawn(move || {
                let _ = fs::write(path, body);
            });
        }
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".qj_probe_{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}
