# Builds "Rec Setup.exe": rec.exe with ffmpeg (and its licence) compressed onto its
# end by `rec.exe --pack`. Run, it notices the payload and installs itself per user,
# no admin (see src/install.rs).
#
#   powershell -ExecutionPolicy Bypass -File tools\package.ps1 [-Ffmpeg path\to\ffmpeg.exe]
param([string]$Ffmpeg)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$dist = Join-Path $root 'dist'
$stage = Join-Path $dist 'stage'

if (-not $Ffmpeg) {
    $cmd = (Get-Command ffmpeg -ErrorAction Stop).Source
    $item = Get-Item $cmd
    $Ffmpeg = if ($item.Target) { $item.Target } else { $cmd }  # winget installs a link
}
$ffDir = Split-Path (Split-Path $Ffmpeg)

# Its own target folder, so a running Rec (target\release\rec.exe) doesn't block it.
$env:CARGO_TARGET_DIR = Join-Path $root 'target\package'
Push-Location $root
try { cargo build --release --offline; if ($LASTEXITCODE) { throw 'cargo build failed' } } finally { Pop-Location }

New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item (Join-Path $env:CARGO_TARGET_DIR 'release\rec.exe') $stage -Force
Copy-Item $Ffmpeg (Join-Path $stage 'ffmpeg.exe') -Force
$lic = Join-Path $ffDir 'LICENSE'
if (Test-Path $lic) { Copy-Item $lic (Join-Path $stage 'ffmpeg-LICENSE.txt') -Force }
else { Set-Content (Join-Path $stage 'ffmpeg-LICENSE.txt') 'FFmpeg is licensed under the GPL. Source: https://ffmpeg.org' }

$target = Join-Path $dist 'Rec Setup.exe'
if (Test-Path $target) { Remove-Item $target -Force }
# rec.exe is a windowed app: piping makes PowerShell wait for it.
& (Join-Path $stage 'rec.exe') --pack $target (Join-Path $stage 'ffmpeg.exe') (Join-Path $stage 'ffmpeg-LICENSE.txt') | Out-Null
if ($LASTEXITCODE -or -not (Test-Path $target)) { throw 'packing failed' }
"{0}  ({1:N0} MB)" -f $target, ((Get-Item $target).Length / 1MB)
