@echo off
rem Double-click to install Inkling Duet on Windows through WSL2.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1" %*
pause
