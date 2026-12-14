<div align="center">
  <img src="assets/app_icon_256.png" width="96" height="96" alt="QuickJump Logo" />
  <h1>QuickJump</h1>
  <p><b>基于 Rust + GPUI 的 Windows 极速全盘检索与文件对话框瞬跳工具</b></p>
  <p>Everything 级单遍裸读 <code>$MFT</code> · 24 字节紧凑索引 · 32/64 位原生对话框 0 闪烁瞬跳 · 完整中文拼音预测</p>
</div>

---

## 核心特性

### 1. 全局快速访问（双击 `Ctrl` 瞬开）
- **Rust + GPUI 原生 GPU 渲染**：Win11 原生深色 / 浅色 / 跟随系统自适应，双击 `Ctrl` 零跳拍瞬开。
- **全能中文拼音预测**：支持全拼、简拼、声母混拼、多音字（如重庆 `chongqing`/`zhongqing`）、输入法未上屏态（`zheng'ma`、`zheng ma`、`正m`）以及正序/倒序多关键词联合检索。
- **系统工具 + 已安装程序直达**：内置 30+ 常用 Windows 系统工具（计算器、控制面板、网络连接、设备管理器等），支持按拼音/英文缩写秒搜，以及底栏自定义快捷方式（`Alt+1~9` 直达）。
- **向右箭头动作菜单**：选中任意结果按 `→` 弹出动作菜单（默认管理器打开、资源管理器打开、定位上级目录、复制路径/文件名、在此处开终端、管理员运行、固定到快捷栏、属性），支持 `1~9` 单键执行。

### 2. 文件对话框智能吸合与原生秒跳（支持 64 位 & 32 位程序）
- **无感底部吸合**：打开任意 Windows 文件选择 / 保存对话框（现代 `IFileOpenDialog` 与传统 `#32770` 对话框）时，自动贴合于对话框底部，提供极简输入框，支持拼音搜索目录或一键选择已打开文件夹。
- **32/64 位原生 `IShellBrowser::BrowseObject` 瞬跳**：通过按需定向 `WH_CALLWNDPROC` 轻钩子在对话框线程内直接切换目录，**0 闪烁、不碰文件名框、不破坏剪贴板**；平时无 32 位常驻进程，遇到 32 位软件（WOW64）时按需毫秒级拉起 `quick-jump-hook32.exe` 跳完即退。
- **可配置多文件管理器 + 静默目录联动**：原生支持 Windows 资源管理器及 Arke、Files、OneCommander、Directory Opus、Total Commander、XYplorer、Double Commander、FreeCommander 等第三方文件管理器；开启联动后，切到已打开的管理器窗口即可后台静默同步对话框目录。

### 3. Everything 级单遍裸读 `$MFT` 索引引擎
- **零深度限制、单遍顺序读**：配套独立只读服务 `QuickJumpMft` 直接解析 NTFS `$MFT` Data Runs（含 `$ATTRIBUTE_LIST` 溢出与 `$BITMAP` 空洞跳过），单遍顺序读取并附带修改时间，自定义范围内的真实文件 100% 保留。
- **极致紧凑 24B 扁平内存架构**：24 字节定长 `ArenaNode` + 64-bit 字符/拼音位图预筛 + 8B/文件有序 FRN 查找表，57 万条全量索引单次检索延迟 `1~5 ms`。
- **毫秒级热启动与按卷差分更新**：索引持久化为 `index.qjc` 二进制快照，热启动 `~50 ms` 秒开并通过 USN Journal 断点续传补齐离线变更；增删单盘索引目录时仅定向重扫变动磁盘，未改动盘直接零 I/O 内存复用。
- **双模式自动切换**：未安装 MFT 服务时无缝降级为免权限 `WalkDir + ReadDirectoryChangesW` 增量监听模式。

### 4. 安全与低开销设计
- **只读最小权限服务**：`QuickJumpMft` 全程仅以只读方式访问卷元数据与 USN Journal，绝不修改磁盘文件、不落盘日志。
- **管道与二进制锁权**：命名管道强制绑定安装者精确 SID 与 Medium Integrity（`PIPE_REJECT_REMOTE_CLIENTS`），服务与钩子二进制默认锁定 `SYSTEM/Administrators:(F)`、`Users:(RX)`，防止本地低权篡改提权。
- **低占用常驻**：静置后台几乎 `0% CPU`，`QuickJumpMft` 服务常驻仅 `~1~2 MB` 私有内存、3 线程；防 SSD 磨损护盘刷盘策略（过滤纯写/关闭噪声，30 分钟或 2000 次有效变更 / 正常退出时才落盘快照）。

---

## 安装与使用

### 方式一：安装包（推荐）
下载 Release 中的 `QuickJump-v1.0.0-Setup.exe`，按向导安装即可：
- 可勾选自动安装 **NTFS MFT 实时索引服务**（含权限锁定）、**开机自启**、**桌面快捷方式**；
- 安装到 `C:\Program Files\QuickJump` 时，用户配置与索引快照自动存放于 `%LOCALAPPDATA%\QuickJump`，通过系统「应用和功能」可一键完整卸载。

### 方式二：绿色便携版
下载 `QuickJump-v1.0.0-win-x64-portable.zip` 解压至任意可写目录（如 `D:\Tools\quick-jump`）：
1. 直接双击 `quick-jump.exe` 即可以**免权限模式**运行（配置与索引保存在同目录，随拷随走）；
2. 如需开启 **NTFS MFT 实时全盘索引**，双击目录内的 `安装MFT服务.bat`（按提示授予一次管理员权限）即可自动升级为 MFT 模式；随时可运行 `卸载MFT服务.bat` 卸载服务。

### 常用快捷键

| 快捷键 | 作用 |
| --- | --- |
| 双击 `Ctrl` | 呼出 / 隐藏全局快速访问窗（有文件对话框时直接展开吸合栏） |
| `Ctrl + G` | 在文件对话框中展开 / 聚焦底部快速跳转栏 |
| `Enter` / `Shift + Enter` | 打开选中项 / 在资源管理器中定位所在目录 |
| `→`（向右箭头） | 打开选中项动作菜单（`1~9` 单键执行，`←` / `Esc` 返回） |
| `Alt + 1~9` | 一键直达底栏快捷方式 |
| `Ctrl + D` | 收藏 / 取消收藏当前选中项到快捷方式 |
| `Ctrl + Shift + C` | 复制当前选中项完整路径 |

---

## 从源码构建

环境要求：Windows 10/11 x64、Rust 工具链（含 `x86_64-pc-windows-msvc` 与 `i686-pc-windows-msvc` 目标）、Windows 10/11 SDK（提供 `rc.exe`）。

```powershell
# 1. 构建 64 位主程序
cargo build --release

# 2. 构建 NTFS MFT 只读服务
cd mft_service
cargo build --release

# 3. 构建 64 位与 32 位文件对话框定向钩子
cd ..\hook_dll
cargo build --release --lib
cargo build --release --target i686-pc-windows-msvc --lib --bin quick-jump-hook32
```

如需生成 Windows 安装包，安装 [Inno Setup 6](https://jrsoftware.org/isinfo.php) 后编译 `installer\QuickJump.iss` 即可。

---

## 许可证

本项目基于 [MIT License](LICENSE) 开源。
