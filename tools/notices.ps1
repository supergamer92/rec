# Writes THIRD-PARTY-NOTICES.md: the notes below, then every crate that is linked
# into rec.exe with its licence text, read from Cargo's own copy of each crate.
# Rec shows the file under Settings > About > Acknowledgements. Run this after
# changing dependencies:
#
#   powershell -ExecutionPolicy Bypass -File tools\notices.ps1
#
# With -Check nothing is written: it fails if the file is out of date (CI does this).
param([switch]$Check)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$target = Join-Path $root 'THIRD-PARTY-NOTICES.md'

$head = @'
# Third-party notices

Rec is built with, and its installer includes, software and sounds made by other
people. This file lists them with their licences.

## FFmpeg

The Rec installer includes an unmodified build of FFmpeg (`ffmpeg.exe`). Rec runs
it as a separate program for the jobs its own recorder doesn't do; Rec itself
contains no FFmpeg code. FFmpeg is licensed under the GNU General Public License,
version 3 or later, and the licence text is installed next to it as
`ffmpeg-LICENSE.txt`.

The notes of each Rec release name the FFmpeg build that release includes. So
far that has been the "full" build published at
https://www.gyan.dev/ffmpeg/builds/, which lists the version of every library in
it and where their source code is. FFmpeg's own source code is at
https://ffmpeg.org/download.html.

Built from source, Rec uses whichever `ffmpeg.exe` is on your PATH.

## NVIDIA Video Codec SDK

Rec's recorder calls the video encoder of the NVIDIA graphics driver. The layout
of that interface was taken from the SDK's header file, `nvEncodeAPI.h`:

````text
Copyright (c) 2010-2023 NVIDIA Corporation

Permission is hereby granted, free of charge, to any person
obtaining a copy of this software and associated documentation
files (the "Software"), to deal in the Software without
restriction, including without limitation the rights to use,
copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the software, and to permit persons to whom the
software is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES
OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT
HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
OTHER DEALINGS IN THE SOFTWARE.
````

## Sounds

All of Rec's sounds come from public-domain (CC0) recordings, trimmed and
level-matched for Rec. Credit is given anyway:

- Saved: "GASP_UI_Confirm.wav", freesound.org/s/542044/
- Kill: "Yunon YN500 Camera Shutter", freesound.org/s/579884/
- Copied and error: "Interface Sounds" by Kenney, kenney.nl

## Microsoft Edge WebView2

The clips window is drawn by the WebView2 Runtime, which is part of Windows and
not included in Rec. The small loader that finds it is, from the WebView2 SDK:

````text
Copyright (C) Microsoft Corporation. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.
   * The name of Microsoft Corporation, or the names of its contributors
may not be used to endorse or promote products derived from this
software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
````

## Rust crates

Rec is written in Rust. These crates are compiled into `rec.exe`; the text of
each licence follows the list.

'@

Push-Location $root
try {
    $json = cargo metadata --format-version 1 --filter-platform x86_64-pc-windows-msvc --locked
    if ($LASTEXITCODE) { throw 'cargo metadata failed' }
} finally { Pop-Location }
$meta = ($json -join "`n") | ConvertFrom-Json

$packages = @{}
foreach ($p in $meta.packages) { $packages[$p.id] = $p }
$nodes = @{}
foreach ($n in $meta.resolve.nodes) { $nodes[$n.id] = $n }

# Everything Rec depends on to run: not what only build scripts or tests use.
$linked = New-Object 'System.Collections.Generic.HashSet[string]'
$stack = New-Object System.Collections.Stack
$stack.Push($meta.resolve.root)
while ($stack.Count) {
    $id = $stack.Pop()
    foreach ($dep in $nodes[$id].deps) {
        $normal = @($dep.dep_kinds | Where-Object { $null -eq $_.kind })
        if ($normal.Count -and $linked.Add($dep.pkg)) { $stack.Push($dep.pkg) }
    }
}

# Sorted by plain character codes: Sort-Object follows the language settings, which
# put "-" and "_" in a different order in Windows PowerShell and PowerShell 7, and
# then the file would differ between a PC and the build machine.
function Sort-Plain($items, [scriptblock]$key) {
    $sorted = @($items | Where-Object { $null -ne $_ })  # nothing in gives nothing out
    if ($sorted.Count -lt 2) { return $sorted }
    $keys = [string[]]@($sorted | ForEach-Object $key)
    # The positions are sorted along with the keys (PowerShell hands .NET a copy of
    # an array of objects, so sorting the items themselves would do nothing).
    $order = [int[]](0..($sorted.Count - 1))
    [Array]::Sort($keys, $order, [StringComparer]::Ordinal)
    $order | ForEach-Object { $sorted[$_] }
}
$crates = Sort-Plain ($linked | ForEach-Object { $packages[$_] }) { "$($_.name) $($_.version)" }

function Get-LicenceTitle([string]$text, [string]$file) {
    if ($file -match '\.spdx$') { return 'Licence summary (SPDX)' }
    if ($text -match 'Apache License') { return 'Apache License 2.0' }
    if ($text -match 'UNICODE LICENSE V3') { return 'Unicode License v3' }
    if ($text -match 'free and unencumbered software') { return 'The Unlicense' }
    if ($text -match 'Creative Commons Legal Code') { return 'CC0 1.0' }
    if ($text -match 'Permission to use, copy, modify, and/or distribute') { return 'BSD Zero Clause License' }
    if ($text -match 'Permission is hereby granted, free of charge') {
        if ($text -match 'The above copyright notice') { return 'MIT License' }
        return 'MIT No Attribution'
    }
    if ($text -match 'Altered source versions must be plainly marked') { return 'zlib License' }
    return "Licence note ($file)"
}

# For a crate published without a licence file of its own: the MIT License
# (every such crate so far offers it), in its authors' names.
$mit = @'
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
'@ -replace "`r`n?", "`n"

$sha = [Security.Cryptography.SHA256]::Create()
$texts = [ordered]@{}   # the same text is printed once, with every crate that uses it
$list = New-Object Text.StringBuilder
foreach ($c in $crates) {
    $line = "- **$($c.name)** $($c.version): $($c.license)"
    if ($c.repository) { $line += ", $($c.repository)" }
    [void]$list.Append($line).Append("`n")
    $dir = Split-Path $c.manifest_path
    $files = @(Sort-Plain (Get-ChildItem -LiteralPath $dir -File | Where-Object { $_.Name -match '^(LICEN[SC]E|COPYING|UNLICENSE|NOTICE|COPYRIGHT)' }) { $_.Name })
    $found = @($files | ForEach-Object { @{ Name = $_.Name; Text = [IO.File]::ReadAllText($_.FullName) } })
    if (-not $found.Count) {
        if ($c.license -notmatch '\bMIT\b') { throw "$($c.name) $($c.version) has no licence file and isn't offered under MIT: add its licence by hand" }
        # Names only: the e-mail addresses in Cargo's author lines stay out.
        $authors = @($c.authors | ForEach-Object { ($_ -replace '\s*<[^>]*>', '').Trim() } | Where-Object { $_ })
        if (-not $authors.Count) { $authors = @("the $($c.name) authors") }
        $found = @(@{ Name = 'MIT License'; Text = "Copyright (c) $($authors -join ', ')`n`n$mit" })
    }
    foreach ($f in $found) {
        $text = ($f.Text -replace "`r`n?", "`n").Trim()
        $key = [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes(($text -replace '\s+', ' '))))
        if (-not $texts.Contains($key)) {
            $texts[$key] = @{ Title = (Get-LicenceTitle $text $f.Name); Text = $text; Users = New-Object Collections.Generic.List[string] }
        }
        $who = "$($c.name) $($c.version)"
        if (-not $texts[$key].Users.Contains($who)) { $texts[$key].Users.Add($who) }
    }
}

$out = New-Object Text.StringBuilder
[void]$out.Append(($head -replace "`r`n?", "`n"))
[void]$out.Append($list.ToString())
[void]$out.Append("`n## Licence texts`n")
foreach ($t in $texts.Values) {
    [void]$out.Append("`n### $($t.Title)`n`n")
    [void]$out.Append("Used by: $($t.Users -join ', ').`n`n")
    [void]$out.Append('````text').Append("`n").Append($t.Text).Append("`n").Append('````').Append("`n")
}
$new = $out.ToString()

if ($Check) {
    $old = if (Test-Path $target) { [IO.File]::ReadAllText($target) -replace "`r`n?", "`n" } else { '' }
    if (-not [string]::Equals($old, $new, [StringComparison]::Ordinal)) {
        # Say where, so a difference that isn't a changed dependency can be found.
        $a = $old -split "`n"; $b = $new -split "`n"
        $i = 0
        while ($i -lt $a.Count -and $i -lt $b.Count -and [string]::Equals($a[$i], $b[$i], [StringComparison]::Ordinal)) { $i++ }
        "First difference at line $($i + 1) ($($a.Count) lines in the file, $($b.Count) expected):"
        "  in the file: $(if ($i -lt $a.Count) { $a[$i] } else { '(the end)' })"
        "  expected:    $(if ($i -lt $b.Count) { $b[$i] } else { '(the end)' })"
        throw 'THIRD-PARTY-NOTICES.md is out of date: run tools\notices.ps1'
    }
    'THIRD-PARTY-NOTICES.md is up to date'
} else {
    [IO.File]::WriteAllText($target, $new, (New-Object Text.UTF8Encoding $false))
    "{0}  ({1} crates, {2} licence texts, {3:N0} KB)" -f $target, @($crates).Count, $texts.Count, ($new.Length / 1KB)
}
