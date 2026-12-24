# Build a release binary and the installer that ships it, under dist\.
#
#   scripts\package.ps1
#
# Produces dist\interlace-<version>-setup.exe, the only file of a release.
# Updates look for exactly that name (src\update.rs). Nothing is uploaded.
# Needs Inno Setup 6: winget install JRSoftware.InnoSetup
# Run from anywhere; paths are resolved relative to the repo root.

$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# Read the crate version out of Cargo.toml
$version = (Select-String -Path "$root\Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
Write-Host "Packaging interlace v$version" -ForegroundColor Cyan

# Look for the compiler first, rather than after minutes of building
$iscc = "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc)
{
    throw "Inno Setup 6 is missing. Install it with: winget install JRSoftware.InnoSetup"
}

# A running instance of this build would lock the exe; stop it first. An
# installed interlace runs from elsewhere and is left alone.
$exe = "$root\target\release\interlace.exe"
Get-Process interlace -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe } | Stop-Process -Force

Write-Host "Building release..." -ForegroundColor Cyan
# Panic messages would otherwise contain this computer's paths
$flags = $env:RUSTFLAGS
$env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~ --remap-path-prefix=$root=interlace"
# Cargo reports progress on the error stream, which is not a failure
$ErrorActionPreference = 'Continue'
cargo build --release --locked
$built = $LASTEXITCODE
$ErrorActionPreference = 'Stop'
$env:RUSTFLAGS = $flags
if ($built -ne 0)
{
    throw "cargo build --release failed"
}

# Stage the payload
$stage = "$root\target\installer"
if (Test-Path $stage)
{
    Remove-Item -Recurse -Force $stage
}

New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item $exe, "$root\README.md", "$root\LICENSE" $stage

# An update refuses a program that calls itself anything else. Piping makes
# PowerShell wait, which it otherwise doesn't for a windowed program.
$said = (& "$stage\interlace.exe" --version | Out-String).Trim()
if ($said -ne "interlace $version")
{
    throw "the program calls itself '$said' instead of 'interlace $version'"
}

& $iscc /Qp "/DVersion=$version" "/DSource=$stage" "/DOutput=$root\dist" "$PSScriptRoot\installer.iss"
if ($LASTEXITCODE -ne 0)
{
    throw "the installer could not be compiled"
}

$installer = "$root\dist\interlace-$version-setup.exe"
$size = "{0:N1} MB" -f ((Get-Item $installer).Length / 1MB)
Write-Host "Wrote $installer ($size)" -ForegroundColor Green
Write-Host "Release it on GitHub with the tag v$version and this file attached under the same name."
