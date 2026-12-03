@echo off
rem Double-click to install Inkling Dots on Windows through WSL2.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1" %*
pause
