param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('ai', 'gc9a01')]
    [string]$Board
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Host "Selecting board: $Board"
Remove-Item -Force -ErrorAction SilentlyContinue "$root\sdkconfig", "$root\sdkconfig.old"
if (Test-Path "$root\build\CMakeCache.txt") {
    # Drop cached BAR_FACE_BOARD / SDKCONFIG_DEFAULTS
    Remove-Item -Recurse -Force "$root\build" -ErrorAction SilentlyContinue
}

$bat = @"
@echo off
call C:\esp\esp-idf-v5.5.1\export.bat
cd /d "$root"
set PATH=$PSScriptRoot;%PATH%
idf.py -DBAR_FACE_BOARD=$Board reconfigure
if errorlevel 1 exit /b 1
idf.py build
exit /b %ERRORLEVEL%
"@
$batPath = Join-Path $PSScriptRoot "_select_board_once.bat"
Set-Content -Path $batPath -Value $bat -Encoding ASCII
cmd /c $batPath
exit $LASTEXITCODE
