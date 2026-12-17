; QuickJump v1.2.0 Windows 安装包构建脚本（Inno Setup 6）

#define MyAppName "QuickJump"
#define MyAppVersion "1.2.0"
#define MyAppPublisher "yusnake"
#define MyAppURL "https://github.com/yusnake/quick-jump"
#define MyAppExeName "quick-jump.exe"

[Setup]
AppId={{B9F3C4E2-8A1D-4D7E-9B6F-3C2A8E1F0A47}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
VersionInfoVersion={#MyAppVersion}.0
AppVerName={#MyAppName} {#MyAppVersion}
UsedUserAreasWarning=no
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
LicenseFile=..\LICENSE
OutputDir=..\dist
OutputBaseFilename=QuickJump-v{#MyAppVersion}-Setup
SetupIconFile=..\assets\app.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName} {#MyAppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
CloseApplications=yes
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "compiler:Default.isl,ChineseSimplified.isl"

[Tasks]
Name: "installmft"; Description: "安装 NTFS MFT 实时索引服务（推荐，毫秒级全盘检索与 USN 实时监听）"; GroupDescription: "核心加速服务："
Name: "autostart"; Description: "开机自动启动 QuickJump"; GroupDescription: "常用选项："
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "常用选项："

[Files]
Source: "..\dist\stage\quick-jump.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\quick-jump-mft.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\quick_jump_hook.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\quick_jump_hook_x86.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\quick-jump-hook32.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\安装MFT服务.bat"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\卸载MFT服务.bat"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\stage\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{autoprograms}\{#MyAppName}\安装或修复 MFT 实时服务"; Filename: "{app}\安装MFT服务.bat"
Name: "{autoprograms}\{#MyAppName}\卸载 {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "QuickJump"; ValueData: """{app}\{#MyAppExeName}"""; Flags: uninsdeletevalue; Tasks: autostart; Check: not ElevatedTaskExists

[Run]
; 锁定服务与 32/64 位钩子文件 ACL 并安装/启动 QuickJumpMft 只读服务
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""$dir = '{app}'; $sid = ([System.Security.Principal.WindowsIdentity]::GetCurrent()).User.Value; foreach ($n in @('quick-jump-mft.exe','quick_jump_hook.dll','quick_jump_hook_x86.dll','quick-jump-hook32.exe')) {{ $p = Join-Path $dir $n; if (Test-Path $p) {{ & icacls $p /inheritance:r /grant:r '*S-1-5-18:(F)' '*S-1-5-32-544:(F)' '*S-1-5-32-545:(RX)' | Out-Null } }; & (Join-Path $dir 'quick-jump-mft.exe') --reinstall --allow-sid $sid"""; StatusMsg: "正在锁定文件权限并安装 NTFS MFT 实时索引服务..."; Flags: runhidden waituntilterminated; Tasks: installmft
; 若用户未开启管理员计划任务，以普通桌面用户身份启动；若已开启则通过计划任务恢复管理员模式
Filename: "{app}\{#MyAppExeName}"; Description: "立即启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent runasoriginaluser; Check: not ElevatedTaskExists
Filename: "schtasks.exe"; Parameters: "/Run /TN ""QuickJumpElevated"""; Description: "以管理员模式启动 {#MyAppName}"; Flags: runhidden nowait postinstall skipifsilent; Check: ElevatedTaskExists

[UninstallRun]
Filename: "taskkill.exe"; Parameters: "/F /IM quick-jump.exe"; Flags: runhidden waituntilterminated; RunOnceId: "StopQuickJump"
Filename: "schtasks.exe"; Parameters: "/Delete /TN ""QuickJumpElevated"" /F"; Flags: runhidden waituntilterminated; RunOnceId: "DeleteElevatedTask"
Filename: "{app}\quick-jump-mft.exe"; Parameters: "--uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallMftService"

[Code]
const
  WM_CLOSE = $0010;

function ElevatedTaskExists(): Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec('schtasks.exe', '/Query /TN "QuickJumpElevated"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
  TrayHwnd: HWND;
begin
  Result := '';
  // 先优雅发送 WM_CLOSE 通知旧实例落盘最新 index.qjc 快照并退出
  TrayHwnd := FindWindowByClassName('QuickJumpTrayMsgWnd');
  if TrayHwnd <> 0 then
  begin
    PostMessage(TrayHwnd, WM_CLOSE, 0, 0);
    Sleep(600);
  end;
  Exec('taskkill.exe', '/F /IM quick-jump.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  // 停止旧版 QuickJumpMft 服务释放文件锁（便于无缝原地升级或跨目录迁移）
  Exec('sc.exe', 'stop QuickJumpMft', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(500);
end;

function InitializeUninstall(): Boolean;
var
  ResultCode: Integer;
  TrayHwnd: HWND;
begin
  Result := True;
  TrayHwnd := FindWindowByClassName('QuickJumpTrayMsgWnd');
  if TrayHwnd <> 0 then
  begin
    PostMessage(TrayHwnd, WM_CLOSE, 0, 0);
    Sleep(500);
  end;
  Exec('taskkill.exe', '/F /IM quick-jump.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;
