<#
.SYNOPSIS
    Build and package the Windows release of daro-rs, locally.

.DESCRIPTION
    1) Build release binaries with the VS developer environment (needed by cc-rs
       for libz-sys / bundled SQLite) and a limited job count (avoids rustc OOM).
    2) Produce the portable zip (daro-rs.portable marks data-dir next to the exe).
    3) Produce SHA256SUMS.txt for all release artifacts.
    4) Build the Inno Setup installer only when ISCC.exe is found; otherwise skip.

.EXAMPLE
    .\scripts\package-release.ps1
    .\scripts\package-release.ps1 -Jobs 2
    .\scripts\package-release.ps1 -SkipBuild -SkipInstaller
#>
[CmdletBinding()]
param(
    # Rustc parallel jobs. The default 4 is verified on a 12-core / 32 GB machine;
    # lower to 2 if rustc still runs out of memory.
    [int]$Jobs = 4,
    # Reuse existing target/release binaries instead of rebuilding.
    [switch]$SkipBuild,
    # Do not try to build the Inno Setup installer.
    [switch]$SkipInstaller,
    # Path to VsDevCmd.bat (VS 18 BuildTools by default).
    [string]$VsDevCmd = 'C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\Common7\Tools\VsDevCmd.bat'
)

$ErrorActionPreference = 'Stop'

# scripts/ -> daro-rs/
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Write-Step($msg) { Write-Host "`n=== $msg ===" -ForegroundColor Cyan }

# ---- 0. preflight ---------------------------------------------------------
Write-Step 'Preflight'

$manifest = Join-Path $root 'Cargo.toml'
$ver = (Select-String -Path $manifest -Pattern '^version = "([^"]+)"' |
        Select-Object -First 1).Matches.Groups[1].Value
if (-not $ver) { throw 'Cannot read version from Cargo.toml' }

$lock = Join-Path $root 'Cargo.lock'
if (-not (Test-Path $lock)) {
    throw 'Cargo.lock is missing. Run: cargo generate-lockfile'
}
if (-not (Test-Path $VsDevCmd)) {
    throw "VsDevCmd.bat not found: $VsDevCmd (edit -VsDevCmd or install VS BuildTools)"
}

Write-Host "Version : $ver"
Write-Host "Root    : $root"
Write-Host "Jobs    : $Jobs"

# ---- 1. build -------------------------------------------------------------
if (-not $SkipBuild) {
    Write-Step "Building release binaries (this takes 15-25 minutes)"

    # A .cmd wrapper is the reliable way to inherit the MSVC/SDK environment
    # set by VsDevCmd.bat into cargo.
    $bat = Join-Path $env:TEMP "daro-release-build-$PID.cmd"
    @"
@echo off
call "$VsDevCmd" -arch=x64 -host_arch=x64 >nul 2>&1
cd /d "$root"
cargo build --release --locked -j $Jobs --bin daro-rs --bin daro-mcpd
"@ | Set-Content -Path $bat -Encoding ASCII

    & cmd.exe /d /c $bat
    $code = $LASTEXITCODE
    Remove-Item $bat -ErrorAction SilentlyContinue
    if ($code -ne 0) {
        throw "cargo build failed (exit $code). If it says 'lock file needs to be updated', run: cargo update -p mongodb --precise 2.8.2"
    }
    Write-Host 'Build OK' -ForegroundColor Green
} else {
    Write-Step 'Skipping build (-SkipBuild)'
}

$exe1 = Join-Path $root 'target\release\daro-rs.exe'
$exe2 = Join-Path $root 'target\release\daro-mcpd.exe'
foreach ($f in @($exe1, $exe2)) {
    if (-not (Test-Path $f)) { throw "Missing binary: $f" }
}

# ---- 2. portable zip ------------------------------------------------------
Write-Step 'Packaging portable zip'

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null

$name = "daro-rs-$ver-windows-x64-portable"
$dir  = Join-Path $dist $name
Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $dir | Out-Null

Copy-Item $exe1, $exe2 $dir
# Portable marker: data goes to ./daro-rs-data next to the exe.
New-Item -ItemType File (Join-Path $dir 'daro-rs.portable') | Out-Null

$zip = Join-Path $dist "$name.zip"
# 不用 Compress-Archive：Windows PowerShell 5.1 的实现会因刚复制的大 exe 被
# Defender 实时扫描占用而报 PermissionDenied。系统自带 bsdtar 更稳，且能重试。
function New-ZipArchive([string]$sourceDir, [string]$zipPath) {
    Remove-Item $zipPath -ErrorAction SilentlyContinue
    $tar = (Get-Command tar.exe -ErrorAction SilentlyContinue).Source
    if ($tar) {
        $parent = Split-Path -Parent $sourceDir
        $leaf = Split-Path -Leaf $sourceDir
        for ($attempt = 1; $attempt -le 3; $attempt++) {
            Push-Location $parent
            try {
                & $tar -a -c -f $zipPath $leaf
                if ($LASTEXITCODE -eq 0) { return }
            } finally { Pop-Location }
            Start-Sleep -Seconds (2 * $attempt)
        }
        throw "tar failed to create $zipPath"
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::CreateFromDirectory($sourceDir, $zipPath)
}
New-ZipArchive $dir $zip
Write-Host "Portable : $zip" -ForegroundColor Green

# ---- 3. installer (optional) ----------------------------------------------
if (-not $SkipInstaller) {
    Write-Step 'Building Inno Setup installer'

    $iscc = $env:ISCC
    if (-not $iscc) {
        $candidates = @(
            'C:\Program Files\Inno Setup 7\ISCC.exe',
            'C:\Program Files (x86)\Inno Setup 7\ISCC.exe',
            'C:\Program Files\Inno Setup 6\ISCC.exe',
            'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
            (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
            (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 7\ISCC.exe')
        )
        $iscc = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    }

    if (-not $iscc -or -not (Test-Path $iscc)) {
        Write-Warning 'ISCC.exe not found - installer skipped. Install Inno Setup 6/7 or pass -ISCC, then rerun with -SkipBuild.'
    } else {
        $iss = Join-Path $root 'packaging\inno\daro-rs.iss'
        & $iscc /Q "/DAppVersion=$ver" $iss
        if ($LASTEXITCODE -ne 0) {
            throw "ISCC failed (exit $LASTEXITCODE)"
        }
        Write-Host "Installer: packaging\dist\daro-rs-setup-$ver-x64.exe" -ForegroundColor Green
    }
} else {
    Write-Step 'Skipping installer (-SkipInstaller)'
}

# ---- 4. checksums ---------------------------------------------------------
Write-Step 'Writing SHA256SUMS.txt'

$sums = Join-Path $dist 'SHA256SUMS.txt'
Remove-Item $sums -ErrorAction SilentlyContinue

$artifacts = Get-ChildItem $dist -File | Where-Object { $_.Name -ne 'SHA256SUMS.txt' }
$lines = @(Get-ChildItem (Join-Path $root 'packaging\dist') -File -ErrorAction SilentlyContinue |
           Where-Object { $_.Name -like '*.exe' })
$lines += $artifacts
$text = $lines | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.Name
}
Set-Content -Path $sums -Value $text -Encoding UTF8

# ---- 5. summary -----------------------------------------------------------
Write-Step 'Done'
Write-Host "Artifacts in: $dist"
Get-ChildItem $dist -File | Select-Object Name, @{n='MB';e={[math]::Round($_.Length/1MB,2)}} |
    Format-Table -AutoSize
Get-Content $sums
