# Publishes a new version: builds "Rec Setup.exe" (tools\package.ps1) and uploads it
# as a GitHub release of the public installers-only repo that installed copies of
# Rec check for updates (update::REPO in src\update.rs). Only the installer is
# uploaded there; the source code has its own repo (github.com/supergamer92/rec).
#
# Once: install the GitHub CLI and sign in (gh auth login).
# Each release: raise `version` in Cargo.toml, then
#   powershell -ExecutionPolicy Bypass -File tools\release.ps1 -Notes "What's new"
param([string]$Notes = '')
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot

$repo = (Select-String -Path (Join-Path $root 'src\update.rs') -Pattern 'pub const REPO: &str = "(.+)"').Matches[0].Groups[1].Value
$ver = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$tag = "v$ver"

# Runs gh and says whether it worked, without its error output stopping the script
# (Windows PowerShell treats a native command's stderr as an error).
function Test-Gh {
    $old = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    & gh @args 2>&1 | Out-Null
    $ok = $LASTEXITCODE -eq 0
    $ErrorActionPreference = $old
    $ok
}

# Runs gh, showing its output; throws `$why` if it fails.
function Invoke-Gh([string]$why) {
    $old = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    & gh @args 2>&1 | ForEach-Object { "$_" }
    $code = $LASTEXITCODE
    $ErrorActionPreference = $old
    if ($code) { throw $why }
}

# Signed in with gh auth login, or a token in GH_TOKEN (public_repo scope is enough).
if (-not (Test-Gh api user)) { throw 'Sign in to GitHub first: gh auth login (or set GH_TOKEN)' }

# First release: make the repo (public, so installed copies can download from it).
if (-not (Test-Gh repo view $repo)) {
    Invoke-Gh "couldn't create $repo" repo create $repo --public --add-readme --description 'Rec installers. Rec checks here for updates.'
}

if (Test-Gh release view $tag --repo $repo) { throw "$tag is already out. Raise the version in Cargo.toml first." }

& (Join-Path $PSScriptRoot 'package.ps1')
$setup = Join-Path $root 'dist\Rec-Setup.exe'  # the name update.rs looks for
Copy-Item (Join-Path $root 'dist\Rec Setup.exe') $setup -Force

if (-not $Notes) { $Notes = "Rec $ver" }
# FFmpeg is GPL software: say which build is inside and where its source is.
$ffmpeg = (& (Join-Path $root 'dist\stage\ffmpeg.exe') -version | Select-Object -First 1) -replace ' Copyright.*', ''
$Notes += "`n`nThe installer includes $ffmpeg (GPL v3 or later). Source code: https://ffmpeg.org/download.html and the site of the build named in that version."
Invoke-Gh 'upload failed' release create $tag $setup --repo $repo --title "Rec $ver" --notes $Notes
"Released $tag to https://github.com/$repo/releases/tag/$tag"
