@echo off
rem Creates a TinyASR Tool shortcut on the desktop. Files can be dropped on it.
chcp 65001 >nul
title TinyASR Tool: shortcut
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0create-shortcut.ps1"
if /I not "%~1"=="--no-pause" pause
