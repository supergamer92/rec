# Takes the README's pictures of the clips window, with a made-up library
# (tools\screenshots\mock.js) in place of yours. The page is drawn by Microsoft
# Edge without opening a window. Pictures go to docs\ unless -Out says otherwise.
#
#   powershell -ExecutionPolicy Bypass -File tools\screenshots.ps1 [-Shots library,settings] [-Out folder] [-Scale 1]
param(
    [string[]]$Shots = @('library', 'settings'),
    [string]$Out,
    [double]$Scale = 1
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
# "powershell -File" hands over "a,b" as one name.
$Shots = @($Shots | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
if (-not $Out) { $Out = Join-Path $root 'docs' }
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path

$edge = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $edge) { throw 'Microsoft Edge is needed to draw the page' }

$work = Join-Path ([IO.Path]::GetTempPath()) "rec-screenshots-$PID"
New-Item -ItemType Directory -Force $work | Out-Null
try {
    # The page as the app serves it, with the stand-in backend loaded first and
    # nothing moving: a picture can be taken before an animation's first frame.
    $utf8 = New-Object Text.UTF8Encoding $false
    $page = [IO.File]::ReadAllText((Join-Path $root 'ui\library.html'))
    $mock = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'screenshots\mock.js'))
    $notices = [IO.File]::ReadAllText((Join-Path $root 'THIRD-PARTY-NOTICES.md')) | ConvertTo-Json
    $still = '<style>*, *::before, *::after { animation: none !important; transition: none !important; }</style>'
    $at = $page.IndexOf('<script>')
    if ($at -lt 0) { throw 'ui\library.html has no <script>' }
    $inject = "$still`n<script>window.NOTICES = $notices;</script>`n<script>`n$mock`n</script>`n"
    $html = Join-Path $work 'page.html'
    [IO.File]::WriteAllText($html, $page.Substring(0, $at) + $inject + $page.Substring($at), $utf8)
    $url = 'file:///' + $html.Replace('\', '/').Replace(' ', '%20')

    foreach ($shot in $Shots) {
        $png = Join-Path $Out "$shot.png"
        if (Test-Path $png) { Remove-Item $png -Force }
        $arguments = @(
            '--headless=new', '--disable-gpu', '--hide-scrollbars', '--no-first-run', '--allow-file-access-from-files',
            "--user-data-dir=`"$work\profile`"", '--window-size=1320,840', "--force-device-scale-factor=$Scale",
            '--virtual-time-budget=6000', "--screenshot=`"$png`"", "$url`?shot=$shot"
        )
        Start-Process -FilePath $edge -ArgumentList $arguments -Wait -WindowStyle Hidden
        if (-not (Test-Path $png)) { throw "no picture for '$shot'" }
        "{0}  ({1:N0} KB)" -f $png, ((Get-Item $png).Length / 1KB)
    }
} finally {
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
