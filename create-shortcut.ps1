# Creates a TinyASR Tool shortcut on the desktop. Files can be dropped on it.
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$exe = Join-Path $PSScriptRoot 'tinyasr-web\target\release\tinyasr-tool.exe'
if (-not (Test-Path $exe)) {
    Write-Host 'The program is not built yet. Run start.bat first'
    exit 1
}
$dir = if ($env:TINYASR_TOOL_LINK_DIR) { $env:TINYASR_TOOL_LINK_DIR } else { [Environment]::GetFolderPath('Desktop') }
$link = Join-Path $dir 'TinyASR Tool.lnk'

$s = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
$s.TargetPath = $exe
$s.WorkingDirectory = $PSScriptRoot
$s.IconLocation = "$exe,0"
$s.Description = 'Offline speech-to-text for audio and video'
$s.Save()
Write-Host "Shortcut created: $link"
