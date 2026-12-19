# Builds the Stocks app and produces a repeatable distributable package:
#   dist/Stocks/{stocks.exe, stocks.ico, README.txt}  +  Desktop\Stocks.lnk
#
# Usage:  powershell -ExecutionPolicy Bypass -File scripts/package.ps1
# Idempotent: re-running rebuilds and overwrites the package in place.
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

$root    = Split-Path -Parent $PSScriptRoot
$distDir = Join-Path $root 'dist\Stocks'
$exeSrc  = Join-Path $root 'target\release\stocks.exe'
$icoSrc  = Join-Path $root 'assets\stocks.ico'

function Write-Step { param([string]$Message) Write-Host "==> $Message" -ForegroundColor Cyan }

# --- 0. Preconditions -------------------------------------------------------
if (-not (Test-Path $icoSrc)) {
    throw "Missing $icoSrc - run scripts\make-icon.ps1 first."
}
$cargo = Get-Command cargo -ErrorAction SilentlyContinue |
    Select-Object -ExpandProperty Source
if (-not $cargo) {
    $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
}
if (-not (Test-Path $cargo)) {
    throw 'cargo.exe not found on PATH or in %USERPROFILE%\.cargo\bin.'
}

# --- 1. Release build -------------------------------------------------------
Write-Step "cargo build --release --locked  (in $root)"
Push-Location $root
try {
    & $cargo build --release --locked
    $buildExit = $LASTEXITCODE
} finally {
    Pop-Location
}
if ($buildExit -ne 0) {
    throw "cargo build failed with exit code $buildExit. If the release exe is locked, close the running Stocks app and retry."
}
if (-not (Test-Path $exeSrc)) {
    throw "Build succeeded but $exeSrc is missing."
}
Write-Host "    built: $exeSrc"

# --- 2. Package folder ------------------------------------------------------
Write-Step "Assembling package in $distDir"
if (-not (Test-Path $distDir)) {
    New-Item -ItemType Directory -Path $distDir -Force | Out-Null
    Write-Host "    created: $distDir"
}
try {
    Copy-Item -Path $exeSrc -Destination (Join-Path $distDir 'stocks.exe') -Force
} catch {
    throw "Could not copy stocks.exe (is the packaged app running?). Close it and retry. Details: $_"
}
Copy-Item -Path $icoSrc -Destination (Join-Path $distDir 'stocks.ico') -Force
Write-Host '    copied: stocks.exe, stocks.ico'

$readme = @'
Stocks - desktop stock watchlist for Windows
============================================

What it is
  A macOS Stocks-style desktop app built with Rust + Slint: watchlists,
  quotes, charts and a detail pane for every symbol.

Data source
  Quotes, charts and symbol search come from Yahoo Finance's public
  endpoints. An internet connection is required for live data.

Where your data lives
  Watchlists are stored locally on this machine at:
    %APPDATA%\stocks\watchlists.json
  Nothing else is written outside that folder.

How to launch
  Double-click stocks.exe in this folder, or use the Stocks shortcut on
  your Desktop.
'@
Set-Content -Path (Join-Path $distDir 'README.txt') -Value $readme -Encoding UTF8
Write-Host '    wrote: README.txt'

# --- 3. Desktop shortcut ----------------------------------------------------
Write-Step 'Updating Desktop shortcut'
$desktop = [Environment]::GetFolderPath('Desktop')
$lnkPath = Join-Path $desktop 'Stocks.lnk'
$exeDst  = Join-Path $distDir 'stocks.exe'
$icoDst  = Join-Path $distDir 'stocks.ico'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($lnkPath)
$shortcut.TargetPath       = $exeDst
$shortcut.WorkingDirectory = $distDir
$shortcut.IconLocation     = "$icoDst,0"
$shortcut.Description      = 'Stocks - desktop stock watchlist'
$shortcut.Save()
Write-Host "    saved: $lnkPath"
Write-Host "    target: $exeDst"
Write-Host "    icon:   $icoDst"

Write-Step 'Done'
Write-Host "Package:  $distDir"
Write-Host "Shortcut: $lnkPath"
