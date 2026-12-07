# Publishes a new version: builds "Rec Setup.exe" (tools\package.ps1) and uploads it
# as a GitHub release of the public installers-only repo that installed copies of
# Rec check for updates (update::REPO in src\update.rs). Only the installer is
# uploaded; the source code stays here.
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

gh auth status *> $null
if ($LASTEXITCODE) { throw 'Sign in to GitHub first: gh auth login' }

# First release: make the repo (public, so installed copies can download from it).
gh repo view $repo *> $null
if ($LASTEXITCODE) {
    gh repo create $repo --public --add-readme --description 'Rec installers. Rec checks here for updates.'
    if ($LASTEXITCODE) { throw "couldn't create $repo" }
}

gh release view $tag --repo $repo *> $null
if (-not $LASTEXITCODE) { throw "$tag is already out. Raise the version in Cargo.toml first." }

& (Join-Path $PSScriptRoot 'package.ps1')
$setup = Join-Path $root 'dist\Rec-Setup.exe'  # the name update.rs looks for
Copy-Item (Join-Path $root 'dist\Rec Setup.exe') $setup -Force

if (-not $Notes) { $Notes = "Rec $ver" }
gh release create $tag $setup --repo $repo --title "Rec $ver" --notes $Notes
if ($LASTEXITCODE) { throw 'upload failed' }
"Released $tag to https://github.com/$repo/releases/tag/$tag"
