@echo off
chcp 65001 >nul
setlocal
echo 正在停止并卸载 QuickJump NTFS MFT 实时索引服务...
set "APP_DIR=%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -Command "$exe = Join-Path ($env:APP_DIR.TrimEnd('\')) 'quick-jump-mft.exe'; Start-Process -FilePath $exe -ArgumentList '--uninstall' -Verb RunAs -Wait"
sc query QuickJumpMft
echo.
echo 服务已卸载，QuickJump 将自动降级回免权限扫描模式。
pause
