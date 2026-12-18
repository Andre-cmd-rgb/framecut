# Builds the Windows distribution:
#   dist/Framecut/                        the installed layout, also usable as a portable folder
#   dist/Framecut-windows-x64.zip         that folder, zipped
#   dist/Framecut-Setup-windows-x64.exe   the per-user installer: one file, no administrator rights
#   dist/test-tools/, test-tools.zip     framecut-pack.exe and the bare setup for
#                                         scripts/installer-test.ps1 (not for users)
#
# Usage: powershell -ExecutionPolicy Bypass -File scripts/package.ps1 [-SkipBuild] [-TargetDir <dir>]
#
# Layout (crates/fc-installer/src/lib.rs explains it):
#   Framecut.exe        the launcher (fc-installer's framecut-launcher): checks app\, starts the app
#   app\framecut.exe    the app, with a static C runtime (a clean Windows may lack VCRUNTIME140.dll),
#                       linked to load its DLLs only from app\ and System32 (never PATH)
#   app\*.dll           only the FFmpeg DLLs the app imports, found by reading PE import tables
#   uninstall.exe       the setup without program files (fc-installer's framecut-setup)
#   licenses\           our notice, FFmpeg's license and build notes, font licenses, Rust crates
#   build.txt           version, commit, toolchain, and the system DLLs each module imports
#   manifest.txt        every file's size and SHA-256; the launcher checks app\ against it
#
# Signing is optional and needs the owner's code-signing certificate and signtool.exe (Windows
# SDK). Set FRAMECUT_SIGN_PFX (a .pfx file) and FRAMECUT_SIGN_PASSWORD, or
# FRAMECUT_SIGN_THUMBPRINT (a certificate in the current user's store); FRAMECUT_SIGN_TIMESTAMP
# overrides the RFC 3161 timestamp server. Our executables are signed before the manifest is
# written, the setup after its program files are appended. Without the variables nothing is
# signed and Windows SmartScreen warns about the download.
#
# The package needs no system FFmpeg: the app resolves the DLLs from its own folder and never
# launches ffmpeg.exe or ffprobe.exe.

param([switch]$SkipBuild, [string]$TargetDir = 'target/package')
$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$FfmpegBin = Join-Path $Root 'third_party\ffmpeg\bin'
$DistRoot = Join-Path $Root 'dist'
$Dist = Join-Path $DistRoot 'Framecut'
$Release = Join-Path (Join-Path $Root $TargetDir) 'release'

if (-not (Test-Path (Join-Path $FfmpegBin 'avcodec-63.dll'))) {
    throw "FFmpeg not found in $FfmpegBin. Run scripts/fetch-ffmpeg.ps1 first."
}

if (-not $SkipBuild) {
    Push-Location $Root
    try {
        # Static C runtime; a separate target dir so this doesn't invalidate everyday builds.
        # FRAMECUT_PACKAGE links the app so its imports load only from app\ and System32
        # (crates/fc-app/build.rs); checked below.
        $env:RUSTFLAGS = '-C target-feature=+crt-static'
        $env:FRAMECUT_PACKAGE = '1'
        cargo build --release -p fc-app -p fc-installer --target-dir $TargetDir
        $ok = $LASTEXITCODE -eq 0
        Remove-Item Env:RUSTFLAGS, Env:FRAMECUT_PACKAGE
        if (-not $ok) { throw "cargo build failed" }
    } finally {
        Pop-Location
    }
}

$AppExe = Join-Path $Release 'framecut.exe'
$Launcher = Join-Path $Release 'framecut-launcher.exe'
$Stub = Join-Path $Release 'framecut-setup.exe'
$Pack = Join-Path $Release 'framecut-pack.exe'
foreach ($f in $AppExe, $Launcher, $Stub, $Pack) { if (-not (Test-Path $f)) { throw "missing $f" } }

# The launcher and setup need their application manifest (no elevation prompt for "setup",
# task dialogs). build.rs embeds it when the Windows SDK's resource compiler is present.
foreach ($f in $Launcher, $Stub) {
    $text = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($f))
    if (-not $text.Contains('requestedExecutionLevel')) {
        throw "$f has no application manifest: install the Windows SDK (rc.exe) and rebuild"
    }
}

function Invoke-Pack([string[]]$PackArgs) {
    & $Pack @PackArgs
    if ($LASTEXITCODE -ne 0) { throw "framecut-pack $($PackArgs[0]) failed" }
}

function Find-SignTool {
    $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $found = Get-ChildItem $kits -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName -Descending | Select-Object -First 1
    if ($found) { return $found.FullName }
    throw 'signtool.exe not found: install the Windows SDK signing tools, or unset FRAMECUT_SIGN_*'
}

$Signing = [bool]($env:FRAMECUT_SIGN_PFX -or $env:FRAMECUT_SIGN_THUMBPRINT)
function Invoke-Signing([string[]]$Files) {
    if (-not $Signing) { return }
    $tool = Find-SignTool
    $stamp = if ($env:FRAMECUT_SIGN_TIMESTAMP) { $env:FRAMECUT_SIGN_TIMESTAMP } else { 'http://timestamp.digicert.com' }
    $signArgs = @('sign', '/fd', 'SHA256', '/tr', $stamp, '/td', 'SHA256', '/d', 'Framecut')
    if ($env:FRAMECUT_SIGN_PFX) {
        $signArgs += @('/f', $env:FRAMECUT_SIGN_PFX)
        if ($env:FRAMECUT_SIGN_PASSWORD) { $signArgs += @('/p', $env:FRAMECUT_SIGN_PASSWORD) }
    } else {
        $signArgs += @('/sha1', $env:FRAMECUT_SIGN_THUMBPRINT)
    }
    & $tool @signArgs @Files
    if ($LASTEXITCODE -ne 0) { throw "signtool sign failed" }
    & $tool verify /pa @Files
    if ($LASTEXITCODE -ne 0) { throw "signtool verify failed" }
}

if (Test-Path $Dist) { Remove-Item -Recurse -Force $Dist }
$AppDir = Join-Path $Dist 'app'
$Licenses = Join-Path $Dist 'licenses'
New-Item -ItemType Directory -Force $AppDir, $Licenses | Out-Null
Copy-Item $Launcher (Join-Path $Dist 'Framecut.exe')
Copy-Item $Stub (Join-Path $Dist 'uninstall.exe')
Copy-Item $AppExe (Join-Path $AppDir 'framecut.exe')

# What packaging checks in a PE file (no external tools needed): the DLLs it imports, delay-
# loaded ones included, and the DependentLoadFlags of its load configuration (where Windows
# looks for those DLLs; $null when not set).
function Read-Pe([string]$Path) {
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    $magic = [BitConverter]::ToUInt16($bytes, $pe + 24)
    $dirOffset = if ($magic -eq 0x20B) { $pe + 24 + 112 } else { $pe + 24 + 96 }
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
    function Read-Name([int]$rva) {
        $n = RvaToOffset $rva
        $end = $n
        while ($bytes[$end] -ne 0) { $end++ }
        return [System.Text.Encoding]::ASCII.GetString($bytes, $n, $end - $n)
    }
    function Get-DirRva([int]$index) { return [BitConverter]::ToInt32($bytes, $dirOffset + 8 * $index) }
    $names = @()
    # Import descriptors (directory 1): 20 bytes each, the DLL name's RVA at +12.
    # Delay-load descriptors (directory 13): 32 bytes each, the DLL name's RVA at +4.
    foreach ($table in @(@(1, 20, 12), @(13, 32, 4))) {
        $rva = Get-DirRva $table[0]
        if ($rva -eq 0) { continue }
        $off = RvaToOffset $rva
        if ($off -lt 0) { continue }
        while ($true) {
            $nameRva = [BitConverter]::ToInt32($bytes, $off + $table[2])
            if ($nameRva -eq 0) { break }
            $names += Read-Name $nameRva
            $off += $table[1]
        }
    }
    # Load configuration (directory 10); DependentLoadFlags is the 16-bit field at 0x4E of the
    # 64-bit structure, whose first field is its size.
    $flags = $null
    $cfgRva = Get-DirRva 10
    if ($magic -eq 0x20B -and $cfgRva -ne 0) {
        $cfg = RvaToOffset $cfgRva
        if ($cfg -ge 0 -and [BitConverter]::ToUInt32($bytes, $cfg) -ge 0x50) {
            $flags = [BitConverter]::ToUInt16($bytes, $cfg + 0x4E)
        }
    }
    return @{ Imports = $names; DependentLoadFlags = $flags }
}

# Where Windows may look for each executable's imports: the app only in app\ and System32
# (never the current folder or PATH, which may hold another FFmpeg), the launcher and the
# setup only in System32 (no DLL planted next to a downloaded setup). The linker drops the
# flag silently in some cases, so check what it wrote.
foreach ($expected in @(@('app\framecut.exe', 0xA00), @('Framecut.exe', 0x800), @('uninstall.exe', 0x800))) {
    $flags = (Read-Pe (Join-Path $Dist $expected[0])).DependentLoadFlags
    if ($flags -ne $expected[1]) {
        throw ("$($expected[0]) has DependentLoadFlags {0}, expected 0x{1:X} (built without FRAMECUT_PACKAGE=1?)" -f $(if ($null -eq $flags) { 'none' } else { '0x{0:X}' -f $flags }), $expected[1])
    }
}

# Copy the FFmpeg DLLs the app imports, and the FFmpeg DLLs those import. Record every other
# import: it must be part of Windows (System32 or an API set), never a redistributable.
$queue = New-Object System.Collections.Queue
$queue.Enqueue((Join-Path $AppDir 'framecut.exe'))
$copied = @{}
$systemImports = [ordered]@{}
$system32 = Join-Path $env:SystemRoot 'System32'
while ($queue.Count -gt 0) {
    $module = $queue.Dequeue()
    $moduleName = Split-Path -Leaf $module
    $external = @()
    foreach ($dll in (Read-Pe $module).Imports) {
        $src = Join-Path $FfmpegBin $dll
        if (Test-Path $src) {
            if (-not $copied.ContainsKey($dll.ToLower())) {
                Copy-Item $src $AppDir
                $copied[$dll.ToLower()] = $true
                $queue.Enqueue((Join-Path $AppDir $dll))
            }
        } else {
            $external += $dll
            $isApiSet = $dll -match '^(api|ext)-ms-'
            if (-not $isApiSet -and -not (Test-Path (Join-Path $system32 $dll))) {
                throw "$moduleName imports $dll, which is neither packaged nor part of Windows"
            }
            # The build machine's System32 holds more than a clean Windows: Visual C++
            # redistributables, and DLLs that come with GPU drivers or old DirectX runtimes.
            if ($dll -match '^(vcruntime|msvcp|concrt|vcomp|vccorlib|mfc\d|msvcr\d|ucrtbased)') {
                throw "$moduleName imports ${dll}: build with the static C runtime"
            }
            if ($dll -match '^(opencl|vulkan-1|nvcuda|nvencodeapi|nvml|amfrt|libmfx|libvpl|d3dx|xinput1_[1-3]|xaudio2_[0-7]|x3daudio|d3dcompiler_(3\d|4[0-6])\.)') {
                throw "$moduleName imports $dll, which comes with drivers or redistributables, not with every Windows"
            }
        }
    }
    # Keyed by relative path: the keys are case-insensitive, and app\framecut.exe isn't Framecut.exe.
    $systemImports["app\$moduleName"] = ($external | Sort-Object -Unique) -join ', '
}
if ($copied.Count -eq 0) { throw "framecut.exe imports no FFmpeg DLLs; check the build" }
foreach ($exe in 'Framecut.exe', 'uninstall.exe') {
    $systemImports[$exe] = ((Read-Pe (Join-Path $Dist $exe)).Imports | Sort-Object -Unique) -join ', '
}

Copy-Item (Join-Path $Root 'crates\fc-installer\res\NOTICE.txt') (Join-Path $Licenses 'NOTICE.txt')
Copy-Item (Join-Path $Root 'third_party\ffmpeg\LICENSE.txt') (Join-Path $Licenses 'FFmpeg-LICENSE.txt')
Copy-Item (Join-Path $Root 'third_party\README.md') (Join-Path $Licenses 'THIRD-PARTY.md')
Copy-Item (Join-Path $Root 'crates\fc-titles\fonts\LICENSE.txt') (Join-Path $Licenses 'Inter-LICENSE.txt')
Copy-Item (Join-Path $Root 'crates\fc-titles\fonts\Noto*-LICENSE.txt') $Licenses
Push-Location $Root
try {
    Invoke-Pack @('notices', '--out', (Join-Path $Licenses 'RUST-CRATES.txt'), '--root', 'fc-app', '--root', 'fc-installer')
} finally {
    Pop-Location
}

# Build record.
$commit = (git -C $Root rev-parse HEAD).Trim()
$status = git -C $Root status --porcelain --untracked-files=no
$dirty = if ($status) { " (with uncommitted changes)" } else { "" }
$rustc = (rustc -V).Trim()
$ffmpegLine = (Select-String -Path (Join-Path $Root 'third_party\README.md') -Pattern '^\| Version \|' | Select-Object -First 1).Line
$build = @(
    "Framecut build record",
    "",
    "Built      $((Get-Date).ToUniversalTime().ToString('yyyy-MM-dd HH:mm')) UTC",
    "Commit     $commit$dirty",
    "Toolchain  $rustc, static C runtime",
    "FFmpeg     $($ffmpegLine -replace '^\| Version \| ', '' -replace ' \|$', '')",
    "Signed     $(if ($Signing) { 'yes' } else { 'no' })",
    "",
    "System DLLs each module imports (all part of Windows):"
)
foreach ($k in $systemImports.Keys) { $build += "  ${k}: $($systemImports[$k])" }
Set-Content -Path (Join-Path $Dist 'build.txt') -Value $build -Encoding UTF8

Invoke-Signing @((Join-Path $Dist 'Framecut.exe'), (Join-Path $Dist 'uninstall.exe'), (Join-Path $AppDir 'framecut.exe'))
Invoke-Pack @('manifest', $Dist)

$Zip = Join-Path $DistRoot 'Framecut-windows-x64.zip'
if (Test-Path $Zip) { Remove-Item $Zip }
Compress-Archive -Path $Dist -DestinationPath $Zip

$Setup = Join-Path $DistRoot 'Framecut-Setup-windows-x64.exe'
Invoke-Pack @('setup', '--stub', $Stub, '--dir', $Dist, '--out', $Setup)
Invoke-Signing @($Setup)
Invoke-Pack @('verify', $Setup) | Select-Object -Last 1

# What scripts/installer-test.ps1 needs to build a newer setup for its update test.
$TestTools = Join-Path $DistRoot 'test-tools'
if (Test-Path $TestTools) { Remove-Item -Recurse -Force $TestTools }
New-Item -ItemType Directory -Force $TestTools | Out-Null
Copy-Item $Pack, $Stub $TestTools
$TestZip = Join-Path $DistRoot 'test-tools.zip'
if (Test-Path $TestZip) { Remove-Item $TestZip }
Compress-Archive -Path (Join-Path $TestTools '*') -DestinationPath $TestZip

Write-Host "Packaged $($copied.Count) FFmpeg DLLs: $($copied.Keys -join ', ')"
Write-Host "Folder: $Dist"
Write-Host "Zip:    $Zip"
Write-Host "Setup:  $Setup$(if (-not $Signing) { ' (unsigned)' })"
