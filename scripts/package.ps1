# Builds a Windows package: dist/Framecut/ with Framecut.exe, the FFmpeg DLLs it imports,
# FFmpeg's license and build notes, and a zip next to it.
# Usage: powershell -ExecutionPolicy Bypass -File scripts/package.ps1 [-SkipBuild]
#
# The package needs no system FFmpeg: the app resolves the DLLs from its own folder and never
# launches ffmpeg.exe or ffprobe.exe.

param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$FfmpegBin = Join-Path $Root 'third_party\ffmpeg\bin'
$Dist = Join-Path $Root 'dist\Framecut'

if (-not (Test-Path (Join-Path $FfmpegBin 'avcodec-63.dll'))) {
    throw "FFmpeg not found in $FfmpegBin. Run scripts/fetch-ffmpeg.ps1 first."
}

if (-not $SkipBuild) {
    Push-Location $Root
    try {
        # Static C runtime: a clean Windows install may lack VCRUNTIME140.dll. Separate target
        # dir so this doesn't invalidate everyday builds.
        $env:RUSTFLAGS = '-C target-feature=+crt-static'
        cargo build --release -p fc-app --target-dir target/package
        $ok = $LASTEXITCODE -eq 0
        Remove-Item Env:RUSTFLAGS
        if (-not $ok) { throw "cargo build failed" }
    } finally {
        Pop-Location
    }
}

$Exe = Join-Path $Root 'target\package\release\framecut.exe'
if (-not (Test-Path $Exe)) { throw "missing $Exe" }

if (Test-Path $Dist) { Remove-Item -Recurse -Force $Dist }
New-Item -ItemType Directory -Force $Dist | Out-Null
Copy-Item $Exe (Join-Path $Dist 'Framecut.exe')

# Copy only the FFmpeg DLLs Framecut imports, plus the FFmpeg DLLs those import, by reading
# each PE import table (no external tools needed).
function Get-PeImports([string]$Path) {
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    $magic = [BitConverter]::ToUInt16($bytes, $pe + 24)
    $dirOffset = if ($magic -eq 0x20B) { $pe + 24 + 112 } else { $pe + 24 + 96 }
    $importRva = [BitConverter]::ToInt32($bytes, $dirOffset + 8)
    $sections = [BitConverter]::ToUInt16($bytes, $pe + 6)
    $optSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
    $secTable = $pe + 24 + $optSize
    function RvaToOffset([int]$rva) {
        for ($i = 0; $i -lt $sections; $i++) {
            $s = $secTable + $i * 40
            $va = [BitConverter]::ToInt32($bytes, $s + 12)
            $size = [BitConverter]::ToInt32($bytes, $s + 16)
            $raw = [BitConverter]::ToInt32($bytes, $s + 20)
            if ($rva -ge $va -and $rva -lt $va + [Math]::Max($size, 1)) { return $rva - $va + $raw }
        }
        return -1
    }
    $names = @()
    $off = RvaToOffset $importRva
    if ($off -lt 0) { return $names }
    while ($true) {
        $nameRva = [BitConverter]::ToInt32($bytes, $off + 12)
        if ($nameRva -eq 0) { break }
        $n = RvaToOffset $nameRva
        $end = $n
        while ($bytes[$end] -ne 0) { $end++ }
        $names += [System.Text.Encoding]::ASCII.GetString($bytes, $n, $end - $n)
        $off += 20
    }
    return $names
}

$queue = New-Object System.Collections.Queue
$queue.Enqueue((Join-Path $Dist 'Framecut.exe'))
$copied = @{}
while ($queue.Count -gt 0) {
    foreach ($dll in Get-PeImports $queue.Dequeue()) {
        $src = Join-Path $FfmpegBin $dll
        if ((Test-Path $src) -and -not $copied.ContainsKey($dll.ToLower())) {
            Copy-Item $src $Dist
            $copied[$dll.ToLower()] = $true
            $queue.Enqueue($src)
        }
    }
}
if ($copied.Count -eq 0) { throw "Framecut.exe imports no FFmpeg DLLs; check the build" }

Copy-Item (Join-Path $Root 'third_party\ffmpeg\LICENSE.txt') (Join-Path $Dist 'FFmpeg-LICENSE.txt')
Copy-Item (Join-Path $Root 'third_party\README.md') (Join-Path $Dist 'THIRD-PARTY.md')
Copy-Item (Join-Path $Root 'crates\fc-titles\fonts\LICENSE.txt') (Join-Path $Dist 'Inter-LICENSE.txt')
Copy-Item (Join-Path $Root 'crates\fc-titles\fonts\Noto*-LICENSE.txt') $Dist

$Zip = Join-Path $Root 'dist\Framecut-windows-x64.zip'
if (Test-Path $Zip) { Remove-Item $Zip }
Compress-Archive -Path $Dist -DestinationPath $Zip
Write-Host "Packaged $($copied.Count) FFmpeg DLLs: $($copied.Keys -join ', ')"
Write-Host "Package: $Dist"
Write-Host "Zip: $Zip"
