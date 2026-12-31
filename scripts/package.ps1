# Builds the Stocks app and produces a repeatable distributable package:
#   dist/Stocks/{stocks.exe, stocks.ico, README.txt}
#
# Usage:  powershell -ExecutionPolicy Bypass -File scripts/package.ps1
#         powershell -ExecutionPolicy Bypass -File scripts/package.ps1 -Fast
# Idempotent: re-running rebuilds and overwrites the package in place.
# -Fast uses the release-fast profile (no LTO, 16 codegen units, incremental)
# and writes dist\Stocks-fast. Use it while iterating; run without -Fast for
# the shipping build. No Desktop or Start Menu shortcut is created.
[CmdletBinding()]
param([switch]$Fast)

$ErrorActionPreference = 'Stop'

$root    = Split-Path -Parent $PSScriptRoot
$profileName = if ($Fast) { 'release-fast' } else { 'release' }
$distName = if ($Fast) { 'Stocks-fast' } else { 'Stocks' }
$distDir = Join-Path $root "dist\$distName"
$exeSrc  = Join-Path $root "target\$profileName\stocks.exe"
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

# --- 1. Build ---------------------------------------------------------------
Write-Step "cargo build --profile $profileName --locked  (in $root)"
Push-Location $root
try {
    & $cargo build --profile $profileName --locked
    $buildExit = $LASTEXITCODE
} finally {
    Pop-Location
}
if ($buildExit -ne 0) {
    throw "cargo build failed with exit code $buildExit. If the packaged exe is locked, close the running Stocks app and retry."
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
Stocks for Windows - macOS Stocks-style watchlist for Windows
=============================================================

What it is
  A native desktop app built with Rust + Slint: watchlists, quotes, charts,
  stats, news and tabs.

Data source
  Quotes, charts and symbol search come from Yahoo Finance's public
  endpoints; news comes from Yahoo Finance and CNBC feeds. An internet
  connection is required for live data.

Disclaimer
  Unofficial project, not affiliated with or endorsed by Apple Inc. Market data
  may be delayed or inaccurate. For personal viewing only - not financial
  advice; no warranty. Built with the help of AI coding assistants. See the
  repository README for details. Licensed under GPL-3.0.

Where your data lives
  Watchlists and settings are stored locally at:
    %APPDATA%\stocks\
  No account is needed and no telemetry is collected.

How to launch
  Double-click stocks.exe in this folder.
'@
Set-Content -Path (Join-Path $distDir 'README.txt') -Value $readme -Encoding UTF8
Write-Host '    wrote: README.txt'

Write-Step 'Done'
Write-Host "Package:  $distDir"
Write-Host "Run:      $(Join-Path $distDir 'stocks.exe')"
