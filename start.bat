@echo off
rem Starts TinyASR Tool. The first run downloads the model and builds the program.
rem --rebuild builds it again. All other arguments, such as a path to a file, go to the program.
setlocal EnableExtensions
chcp 65001 >nul
title TinyASR Tool

set "ROOT=%~dp0"
if "%ROOT:~-1%"=="\" set "ROOT=%ROOT:~0,-1%"
set "EXE=%ROOT%\tinyasr-web\target\release\tinyasr-tool.exe"
set "MANIFEST=%ROOT%\tinyasr-web\Cargo.toml"

set "REBUILD=0"
set "APP_ARGS="

:parse_args
if "%~1"=="" goto :args_done
if /I "%~1"=="--rebuild" goto :flag_rebuild
set "APP_ARGS=%APP_ARGS% %1"
shift
goto :parse_args

:flag_rebuild
set "REBUILD=1"
shift
goto :parse_args

:args_done
powershell -NoProfile -ExecutionPolicy Bypass -File "%ROOT%\prepare.ps1"
if errorlevel 1 goto :err_prepare
if not exist "%EXE%" set "REBUILD=1"
if "%REBUILD%"=="0" goto :launch

where cargo.exe >nul 2>&1
if errorlevel 1 if exist "%USERPROFILE%\.cargo\bin\cargo.exe" set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where cargo.exe >nul 2>&1
if errorlevel 1 goto :err_no_cargo

echo Building, this takes a couple of minutes...
cargo build --release --locked --manifest-path "%MANIFEST%"
if errorlevel 1 goto :err_build

:launch
start "" "%EXE%" --models-dir "%ROOT%\tinyasr\models" --data-dir "%ROOT%\data"%APP_ARGS%
exit /b 0

:err_prepare
echo.
echo Could not prepare the model, see the reason above.
pause
exit /b 1

:err_no_cargo
echo cargo.exe not found: Rust is needed to build the program, https://rustup.rs
pause
exit /b 1

:err_build
echo.
echo The build failed, see the reason above. If TinyASR Tool is open now, close it and try again.
pause
exit /b 1
