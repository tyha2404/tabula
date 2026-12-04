#!/usr/bin/env pwsh
<#
.SYNOPSIS
  Build Windows release packages into dist/:
    tabula-<version>-windows-x86_64.zip
    tabula-<version>-windows-x86_64-setup.exe  (when Inno Setup `iscc` is available)
    SHA256SUMS.windows.txt
#>
param(
    [switch]$NoBuild
)

$ErrorActionPreference = "Stop"

$Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $Root

$VersionMatch = Select-String -Path (Join-Path $Root "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $VersionMatch) {
    throw "Could not determine version from Cargo.toml"
}
$Version = $VersionMatch.Matches[0].Groups[1].Value

if (-not $NoBuild) {
    cargo build --release -p tabula-app
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
}

$Bin = Join-Path $Root "target\release\tabula.exe"
if (-not (Test-Path $Bin)) {
    throw "Missing $Bin (build first)"
}

$Dist = Join-Path $Root "dist"
New-Item -ItemType Directory -Force -Path $Dist | Out-Null

# Portable zip
$StageDir = Join-Path $Dist "tabula-$Version-windows-x86_64"
if (Test-Path $StageDir) {
    Remove-Item -Recurse -Force $StageDir
}
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
Copy-Item $Bin (Join-Path $StageDir "tabula.exe")
Copy-Item (Join-Path $Root "README.md") (Join-Path $StageDir "README.md")

$ZipPath = Join-Path $Dist "tabula-$Version-windows-x86_64.zip"
if (Test-Path $ZipPath) {
    Remove-Item -Force $ZipPath
}
Compress-Archive -Path "$StageDir\*" -DestinationPath $ZipPath
Remove-Item -Recurse -Force $StageDir
Write-Host "built $ZipPath"

# Inno Setup installer (.exe) when iscc is installed
$Iscc = Get-Command iscc -ErrorAction SilentlyContinue
if (-not $Iscc) {
    $DefaultIscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
    if (Test-Path $DefaultIscc) {
        $Iscc = $DefaultIscc
    }
}

if ($Iscc) {
    $IssPath = Join-Path $Root "packaging\windows\tabula.iss"
    & $Iscc "/DMyAppVersion=$Version" $IssPath
    if ($LASTEXITCODE -ne 0) {
        throw "Inno Setup failed with exit code $LASTEXITCODE"
    }
    Write-Host "built $Dist\tabula-$Version-windows-x86_64-setup.exe"
} else {
    Write-Host "Inno Setup (iscc) not found; skipping Windows installer .exe"
}

# Checksums
$Checksums = Get-ChildItem -Path $Dist -File | Where-Object { $_.Name -match '\.(zip|exe)$' } | ForEach-Object {
    $Hash = (Get-FileHash -Algorithm SHA256 -Path $_.FullName).Hash.ToLowerInvariant()
    "$Hash  $($_.Name)"
}
$ChecksumFile = Join-Path $Dist "SHA256SUMS.windows.txt"
$Checksums | Set-Content -Path $ChecksumFile -Encoding UTF8
Write-Host "checksums in $ChecksumFile"
