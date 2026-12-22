# Builds the Windows distribution:
#   dist/Framecut/                        the installed layout, also usable as a portable folder
#   dist/Framecut-windows-x64.zip         that folder, zipped
#   dist/Framecut-Setup-windows-x64.exe   the per-user installer: one file, no administrator rights
#   dist/Framecut-symbols-windows-x64.zip the debug symbols of exactly these executables, to read
#                                         crash reports with (not for users)
#   dist/test-tools/, test-tools.zip      framecut-pack.exe, the bare setup and a short movie and
#                                         project for scripts/installer-test.ps1 (not for users)
#
# Usage: powershell -ExecutionPolicy Bypass -File scripts/package.ps1 [-SkipBuild] [-TargetDir <dir>]
#
# Layout (crates/fc-installer/src/lib.rs explains it):
#   Framecut.exe        the launcher (fc-installer's framecut-launcher): checks app\, starts the app
#   app\framecut.exe    the app, with a static C runtime (a clean Windows may lack VCRUNTIME140.dll),
#                       linked to load its DLLs only from app\ and System32 (never PATH)
#   app\*.dll           the FFmpeg DLLs the app imports ($FfmpegDlls), found by reading PE import
#                       tables; checked to be the pinned LGPL build (third_party/ffmpeg.pin)
#   uninstall.exe       the setup without program files (fc-installer's framecut-setup)
#   licenses\           our notice; FFmpeg's license (LGPLv3 and the GPLv3 it builds on), source
#                       and libraries; font licenses; Rust crates and standard library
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

# The FFmpeg DLLs the package holds, no more and no less. A new one means new code from FFmpeg in
# the app: look at what it brings (size, licenses, system DLLs) before adding it here.
$FfmpegDlls = @('avcodec-63.dll', 'avformat-63.dll', 'avutil-61.dll', 'swresample-7.dll', 'swscale-10.dll')

$PinFile = Join-Path $Root 'third_party\ffmpeg.pin'
$Pin = @{}
foreach ($line in Get-Content $PinFile) {
    if ($line -match '^(FFMPEG_[A-Z0-9_]+)=(.+)$') { $Pin[$Matches[1]] = $Matches[2].Trim() }
}
foreach ($key in 'FFMPEG_VERSION', 'FFMPEG_COMMIT', 'FFMPEG_BUILD', 'FFMPEG_BUILDS_COMMIT', 'FFMPEG_URL', 'FFMPEG_MIRROR', 'FFMPEG_WIN64_FILE', 'FFMPEG_WIN64_SHA256') {
    if (-not $Pin[$key]) { throw "$PinFile has no $key" }
}
# fetch-ffmpeg.ps1 leaves the checksum of the archive it checked and unpacked.
$stamp = Join-Path $Root 'third_party\ffmpeg\framecut-pin.txt'
if (-not (Test-Path $stamp) -or (Get-Content $stamp -Raw).Trim() -ne $Pin['FFMPEG_WIN64_SHA256']) {
    throw "third_party\ffmpeg isn't the pinned FFmpeg build. Run scripts/fetch-ffmpeg.ps1 first."
}
$Libraries = Join-Path $Root 'third_party\ffmpeg-libraries.txt'
if (-not (Select-String -Path $Libraries -SimpleMatch "Build: $($Pin['FFMPEG_BUILD']) ($($Pin['FFMPEG_VERSION']))" -Quiet)) {
    throw "$Libraries is about another FFmpeg build: run scripts/ffmpeg-notices.sh and commit the result"
}

if (-not $SkipBuild) {
    Push-Location $Root
    try {
        # Static C runtime; a separate target dir so this doesn't invalidate everyday builds.
        # FRAMECUT_PACKAGE links the app so its imports load only from app\ and System32
        # (crates/fc-app/build.rs); checked below.
        # --locked: the package holds the crate versions Cargo.lock names, or doesn't build.
        $before = $env:RUSTFLAGS
        $env:RUSTFLAGS = '-C target-feature=+crt-static'
        $env:FRAMECUT_PACKAGE = '1'
        cargo build --locked --release -p fc-app -p fc-installer --target-dir $TargetDir
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    } finally {
        $env:RUSTFLAGS = $before
        $env:FRAMECUT_PACKAGE = $null
        Pop-Location
    }
}

$AppExe = Join-Path $Release 'framecut.exe'
$Launcher = Join-Path $Release 'framecut-launcher.exe'
$Stub = Join-Path $Release 'framecut-setup.exe'
$Pack = Join-Path $Release 'framecut-pack.exe'
foreach ($f in $AppExe, $Launcher, $Stub, $Pack) { if (-not (Test-Path $f)) { throw "missing $f" } }

# Each executable needs its application manifest (no elevation prompt for "setup", task dialogs,
# per-monitor DPI) and its version information (what Windows shows in Properties, Task Manager
# and Open with). The build scripts embed them when the Windows SDK's resource compiler is there.
$Version = $null
foreach ($f in $AppExe, $Launcher, $Stub) {
    $text = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($f))
    if (-not $text.Contains('requestedExecutionLevel')) {
        throw "$f has no application manifest: install the Windows SDK (rc.exe) and rebuild"
    }
    $info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($f)
    if ($info.ProductName -ne 'Framecut' -or -not $info.ProductVersion) {
        throw "$f has no version information: install the Windows SDK (rc.exe) and rebuild"
    }
    if ($Version -and $info.ProductVersion -ne $Version) {
        throw "$f is version $($info.ProductVersion), the app is $Version"
    }
    $Version = $info.ProductVersion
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
$difference = Compare-Object ($FfmpegDlls | Sort-Object) @($copied.Keys | Sort-Object)
if ($difference) {
    throw "the app needs the FFmpeg DLLs '$(($copied.Keys | Sort-Object) -join ', ')', not the ones this script lists in `$FfmpegDlls"
}

# FFmpeg's DLLs name their license and the options they were built with. Only an LGPL build may
# be shipped, and its version must be the one whose source the package points to.
$Configuration = $null
$versionSeen = $false
foreach ($dll in $FfmpegDlls) {
    $text = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes((Join-Path $AppDir $dll)))
    if (-not $text.Contains(' license: LGPL version 3 or later')) { throw "$dll isn't an LGPL version 3 build of FFmpeg" }
    foreach ($option in '--enable-gpl', '--enable-nonfree') {
        if ($text.Contains($option)) { throw "$dll was built with $option and can't be shipped" }
    }
    if ($text.Contains("FFmpeg version $($Pin['FFMPEG_VERSION'])")) { $versionSeen = $true }
    if ($dll -like 'avutil-*') {
        $at = $text.IndexOf('--enable-version3', [System.StringComparison]::Ordinal)
        if ($at -lt 0) { throw "$dll doesn't name its build options" }
        $start = $text.LastIndexOf([char]0, $at) + 1
        $Configuration = $text.Substring($start, $text.IndexOf([char]0, $at) - $start)
    }
}
if (-not $versionSeen) { throw "the FFmpeg DLLs aren't version $($Pin['FFMPEG_VERSION'])" }
foreach ($exe in 'Framecut.exe', 'uninstall.exe') {
    $systemImports[$exe] = ((Read-Pe (Join-Path $Dist $exe)).Imports | Sort-Object -Unique) -join ', '
}

Copy-Item (Join-Path $Root 'crates\fc-installer\res\NOTICE.txt') (Join-Path $Licenses 'NOTICE.txt')
# The LGPL version 3 is written as additions to the GPL version 3 and asks for both texts.
Copy-Item (Join-Path $Root 'third_party\ffmpeg\LICENSE.txt') (Join-Path $Licenses 'FFmpeg-LICENSE.txt')
Copy-Item (Join-Path $Root 'crates\fc-installer\res\GPL-3.0.txt') (Join-Path $Licenses 'GPL-3.0.txt')
foreach ($text in @('FFmpeg-LICENSE.txt', 'GNU LESSER GENERAL PUBLIC LICENSE'), @('GPL-3.0.txt', 'GNU GENERAL PUBLIC LICENSE')) {
    $head = (Get-Content (Join-Path $Licenses $text[0]) -TotalCount 2) -join ' '
    if ($head -notmatch "$($text[1])\s+Version 3") { throw "licenses\$($text[0]) isn't the $($text[1]), version 3" }
}
Copy-Item $Libraries (Join-Path $Licenses 'FFmpeg-LIBRARIES.txt')
$source = @(
    'FFmpeg: exact version and source',
    '================================',
    '',
    "The FFmpeg DLLs in app\ are unmodified files of this build:",
    '',
    "  Version        $($Pin['FFMPEG_VERSION'])",
    "  Build          $($Pin['FFMPEG_BUILD']), $($Pin['FFMPEG_WIN64_FILE'])",
    "  SHA-256        $($Pin['FFMPEG_WIN64_SHA256'])",
    "  Downloaded     $($Pin['FFMPEG_URL'])",
    '',
    'Source code, free to download:',
    '',
    "  FFmpeg         https://github.com/FFmpeg/FFmpeg/archive/$($Pin['FFMPEG_COMMIT']).tar.gz",
    "                 (or commit $($Pin['FFMPEG_COMMIT']) of https://git.ffmpeg.org/ffmpeg.git)",
    "  Build scripts  https://github.com/FFmpeg-Builds/FFmpeg-Builds/archive/$($Pin['FFMPEG_BUILDS_COMMIT']).tar.gz",
    "  Our copy       $($Pin['FFMPEG_MIRROR'])",
    '  Libraries      FFmpeg-LIBRARIES.txt names the libraries built into FFmpeg, their source',
    '                 and their licenses',
    '',
    "FFmpeg's build options:",
    '',
    "  $($Configuration -replace ' --', "`r`n  --")"
)
Set-Content -Path (Join-Path $Licenses 'FFmpeg-SOURCE.txt') -Value $source -Encoding UTF8
Copy-Item (Join-Path $Root 'crates\fc-titles\fonts\LICENSE.txt') (Join-Path $Licenses 'Inter-LICENSE.txt')
Copy-Item (Join-Path $Root 'crates\fc-titles\fonts\Noto*-LICENSE.txt') $Licenses
Push-Location $Root
try {
    Invoke-Pack @('notices', '--out', (Join-Path $Licenses 'RUST-CRATES.txt'), '--root', 'fc-app', '--root', 'fc-installer')
} finally {
    Pop-Location
}
# The Rust standard library is compiled in too; its notices come with the toolchain.
$sysroot = (rustc --print sysroot).Trim()
Copy-Item (Join-Path $sysroot 'share\doc\rust\COPYRIGHT-library.html') (Join-Path $Licenses 'RUST-STANDARD-LIBRARY.html')

# Build record.
$commit = (git -C $Root rev-parse HEAD).Trim()
$status = git -C $Root status --porcelain --untracked-files=no
$dirty = if ($status) { " (with uncommitted changes)" } else { "" }
$rustc = (rustc -V).Trim()
$build = @(
    "Framecut $Version build record",
    "",
    "Built      $((Get-Date).ToUniversalTime().ToString('yyyy-MM-dd HH:mm')) UTC",
    "Commit     $commit$dirty",
    "Toolchain  $rustc, static C runtime",
    "FFmpeg     $($Pin['FFMPEG_VERSION']), $($Pin['FFMPEG_BUILD']) (licenses\FFmpeg-SOURCE.txt)",
    "Signed     $(if ($Signing) { 'yes' } else { 'no' })",
    "",
    "System DLLs each module imports (all part of Windows):"
)
foreach ($k in $systemImports.Keys) { $build += "  ${k}: $($systemImports[$k])" }
Set-Content -Path (Join-Path $Dist 'build.txt') -Value $build -Encoding UTF8

# Exactly these programs and libraries, and nothing that isn't meant to ship (ffmpeg.exe, symbols).
$expected = @('Framecut.exe', 'uninstall.exe', 'app\framecut.exe') + ($FfmpegDlls | ForEach-Object { "app\$_" })
$binaries = Get-ChildItem $Dist -Recurse -File | Where-Object { $_.Extension -notin '.txt', '.html' } |
    ForEach-Object { $_.FullName.Substring($Dist.Length + 1) }
$difference = Compare-Object ($expected | Sort-Object) @($binaries | Sort-Object)
if ($difference) { throw "unexpected or missing in the package: $(($difference | ForEach-Object { $_.InputObject }) -join ', ')" }

Invoke-Signing @((Join-Path $Dist 'Framecut.exe'), (Join-Path $Dist 'uninstall.exe'), (Join-Path $AppDir 'framecut.exe'))
Invoke-Pack @('manifest', $Dist)

$Zip = Join-Path $DistRoot 'Framecut-windows-x64.zip'
if (Test-Path $Zip) { Remove-Item $Zip }
Compress-Archive -Path $Dist -DestinationPath $Zip

$Setup = Join-Path $DistRoot 'Framecut-Setup-windows-x64.exe'
Invoke-Pack @('setup', '--stub', $Stub, '--dir', $Dist, '--out', $Setup)
Invoke-Signing @($Setup)
Invoke-Pack @('verify', $Setup) | Select-Object -Last 1

# Without these a crash report's addresses can't be turned into source lines. The names are the
# build's, which the executables record.
$Symbols = Join-Path $DistRoot 'Framecut-symbols-windows-x64.zip'
if (Test-Path $Symbols) { Remove-Item $Symbols }
$pdbs = @('framecut.pdb', 'framecut_launcher.pdb', 'framecut_setup.pdb' | ForEach-Object { Join-Path $Release $_ })
foreach ($f in $pdbs) { if (-not (Test-Path $f)) { throw "missing $f" } }
Compress-Archive -Path $pdbs -DestinationPath $Symbols

# What scripts/installer-test.ps1 needs: the tools to build a newer setup for its update test, and
# a movie to open in the installed app (H.264 and AAC, 3 s, made by the pinned build's ffmpeg.exe,
# which isn't shipped).
$TestTools = Join-Path $DistRoot 'test-tools'
if (Test-Path $TestTools) { Remove-Item -Recurse -Force $TestTools }
New-Item -ItemType Directory -Force $TestTools | Out-Null
Copy-Item $Pack, $Stub $TestTools
& (Join-Path $FfmpegBin 'ffmpeg.exe') -hide_banner -loglevel error -y `
    -f lavfi -i 'testsrc2=size=640x360:rate=30:duration=3' -f lavfi -i 'sine=frequency=440:duration=3' `
    -c:v libopenh264 -b:v 1M -pix_fmt yuv420p -c:a aac -shortest (Join-Path $TestTools 'smoke.mp4')
if ($LASTEXITCODE -ne 0) { throw "couldn't make the test movie" }
Copy-Item (Join-Path $PSScriptRoot 'app-smoke-project.json') $TestTools
$TestZip = Join-Path $DistRoot 'test-tools.zip'
if (Test-Path $TestZip) { Remove-Item $TestZip }
Compress-Archive -Path (Join-Path $TestTools '*') -DestinationPath $TestZip

Write-Host "Packaged $($copied.Count) FFmpeg DLLs: $($copied.Keys -join ', ')"
Write-Host "Folder: $Dist"
Write-Host "Zip:    $Zip"
Write-Host "Setup:  $Setup$(if (-not $Signing) { ' (unsigned)' })"
Write-Host "Symbols: $Symbols"
