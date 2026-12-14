@echo off
chcp 65001 >nul
setlocal
echo 正在以管理员权限安装/更新 QuickJump NTFS MFT 实时索引服务并锁定文件权限...
for /f "tokens=2" %%i in ('whoami /user /fo list ^| findstr /i "SID:"') do set "USER_SID=%%i"
set "APP_DIR=%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -Command "$d = ($env:APP_DIR.TrimEnd('\')).Replace('''',''''''); $s = $env:USER_SID; $tpl = 'foreach ($n in @(''quick-jump-mft.exe'',''quick_jump_hook.dll'',''quick_jump_hook_x86.dll'',''quick-jump-hook32.exe'')) {{ $p = Join-Path ''{0}'' $n; if (Test-Path $p) {{ & icacls $p /inheritance:r /grant:r ''*S-1-5-18:(F)'' ''*S-1-5-32-544:(F)'' ''*S-1-5-32-545:(RX)'' | Out-Null }} }}; & (Join-Path ''{0}'' ''quick-jump-mft.exe'') --reinstall --allow-sid ''{1}''' -f $d,$s; $enc = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($tpl)); Start-Process -FilePath 'powershell.exe' -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-EncodedCommand',$enc -Verb RunAs -Wait"
sc query QuickJumpMft
echo.
echo 完成！服务权限与 32/64 位钩子文件 ACL 已锁定，QuickJump 将自动以 MFT 实时模式运行。
pause
