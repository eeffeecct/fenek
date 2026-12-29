# Creates a Fenek shortcut on the desktop. Files can be dropped on it.
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$exe = Join-Path $PSScriptRoot 'tinyasr-web\target\release\fenek.exe'
if (-not (Test-Path $exe)) {
    Write-Host 'The program is not built yet. Run start.bat first'
    exit 1
}
$dir = if ($env:FENEK_LINK_DIR) { $env:FENEK_LINK_DIR } else { [Environment]::GetFolderPath('Desktop') }
$link = Join-Path $dir 'Fenek.lnk'

$s = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
$s.TargetPath = $exe
$s.WorkingDirectory = $PSScriptRoot
$s.IconLocation = "$exe,0"
$s.Description = 'Offline speech-to-text for audio and video'
$s.Save()
Write-Host "Shortcut created: $link"
