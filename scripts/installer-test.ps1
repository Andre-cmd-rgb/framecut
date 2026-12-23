# End-to-end test of the Windows installer (scripts/package.ps1 output): install to a Unicode
# folder, launcher checks, the DLL diagnosis (missing, wrong and unloadable DLLs, and a missing
# DLL never taken from PATH or the current folder), the files, versions and licenses it installs,
# repair, a running app blocking setup, update, downgrade, uninstall, and the long-path limits;
# and what setup must never touch: a
# folder holding other files, a folder that isn't an installation (--dir), someone's file where
# an update puts a new one, files behind a junction inside the installation, and another
# program's .framecut file type. Writes PASS/FAIL lines to -Log and exits 0 when every check
# passed.
#
# Headless on this machine (no window opens; the app is started only where Windows refuses to
# load it):
#   powershell -ExecutionPolicy Bypass -File scripts/installer-test.ps1 -Work <scratch folder> -Log <file>
# -LaunchApp also runs scripts/app-smoke.ps1 on the installation: starts the app, opens projects
# by double click, takes screenshots (into -Shots) and closes it again. That opens windows: run
# it through scripts/screen.sh.
# -DefaultDir installs to the default folder and lets the app use the user's real settings and
# data folders: for machines that are thrown away. scripts/sandbox-test.ps1 (Windows Sandbox) and
# .github/workflows/package.yml (a fresh GitHub runner) run it with -LaunchApp -DefaultDir.
#
# Like a real installation it writes to HKCU (Add/Remove Programs entry, .framecut file type)
# and the user's Start menu, and removes all of it again, also when a check fails. It refuses
# to run when Framecut is already installed for this user.
param(
    [string]$Dist = (Join-Path (Split-Path -Parent $PSScriptRoot) 'dist'),
    # framecut-pack.exe and the bare framecut-setup.exe, to build a newer setup for the update
    # (package.ps1 copies them to dist\test-tools; that is the default).
    [string]$Tools,
    [Parameter(Mandatory = $true)] [string]$Work,
    [string]$Log,
    [string]$Shots,
    [switch]$LaunchApp,
    [switch]$DefaultDir
)
$ErrorActionPreference = 'Stop'
# Setup stores full Windows paths (backslashes); compare like with like.
$Work = [System.IO.Path]::GetFullPath($Work)
$Dist = [System.IO.Path]::GetFullPath($Dist)

New-Item -ItemType Directory -Force $Work | Out-Null
# `-Dist` is package.ps1's dist folder or a downloaded package (scripts/remote.sh --artifact
# package), which has only the zips and the setup: unpack those.
$Setup = Join-Path $Dist 'Framecut-Setup-windows-x64.exe'
$Folder = Join-Path $Dist 'Framecut'
if (-not (Test-Path $Folder) -and (Test-Path (Join-Path $Dist 'Framecut-windows-x64.zip'))) {
    $unpacked = Join-Path $Work 'package'
    if (Test-Path $unpacked) { Remove-Item -Recurse -Force $unpacked }
    Expand-Archive (Join-Path $Dist 'Framecut-windows-x64.zip') $unpacked
    $Folder = Join-Path $unpacked 'Framecut'
}
if (-not $Tools) { $Tools = Join-Path $Dist 'test-tools' }
if (-not (Test-Path $Tools) -and (Test-Path (Join-Path $Dist 'test-tools.zip'))) {
    $Tools = Join-Path $Work 'test-tools'
    if (Test-Path $Tools) { Remove-Item -Recurse -Force $Tools }
    Expand-Archive (Join-Path $Dist 'test-tools.zip') $Tools
}
$Pack = Join-Path $Tools 'framecut-pack.exe'
# The bare setup; the installed layout's uninstall.exe is the same program.
$Stub = Join-Path $Tools 'framecut-setup.exe'
if (-not (Test-Path $Stub)) { $Stub = Join-Path $Folder 'uninstall.exe' }
$ArpKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Framecut'
$ExtKey = 'HKCU:\Software\Classes\.framecut'
$ProgKey = 'HKCU:\Software\Classes\Framecut.Project'
$Shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Framecut.lnk'
if (-not $Log) { $Log = Join-Path $Work 'installer-test.log' }

$script:results = New-Object System.Collections.ArrayList
function Write-Line([string]$text) {
    Write-Host $text
    Add-Content -Path $Log -Value $text -Encoding UTF8
}
function Test-Step([string]$name, [scriptblock]$body) {
    try {
        & $body
        [void]$script:results.Add($true)
        Write-Line "PASS  $name"
    } catch {
        [void]$script:results.Add($false)
        Write-Line "FAIL  $name -- $($_.Exception.Message)"
    }
}
function Assert([bool]$condition, [string]$message) { if (-not $condition) { throw $message } }

# Runs a program and returns its exit code. Arguments are quoted here: Start-Process joins them
# unquoted in Windows PowerShell 5.1.
function Invoke-Exe([string]$exe, [string[]]$arguments = @(), [int]$timeoutSec = 300) {
    $quoted = ($arguments | ForEach-Object { if ($_ -match '[\s"]') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ } }) -join ' '
    $p = if ($quoted) {
        Start-Process -FilePath $exe -ArgumentList $quoted -PassThru -WorkingDirectory $Work
    } else {
        Start-Process -FilePath $exe -PassThru -WorkingDirectory $Work
    }
    $null = $p.Handle  # keeps the exit code readable after exit
    if (-not $p.WaitForExit($timeoutSec * 1000)) { $p.Kill(); throw "$exe didn't finish in ${timeoutSec}s" }
    return $p.ExitCode
}
function Invoke-Setup([string]$exe, [string[]]$more) {
    return Invoke-Exe $exe (@('--quiet', '--log', (Join-Path $Work 'setup.log')) + $more)
}
# The launcher with a report file instead of dialogs. Returns @(exit code, report text).
function Invoke-Launcher([string]$dir, [switch]$CheckOnly, [string[]]$appArgs = @(), [switch]$CleanPath, [string]$PrependPath) {
    $report = Join-Path $Work 'launcher-report.txt'
    Remove-Item $report -ErrorAction SilentlyContinue
    $env:FRAMECUT_LAUNCHER_REPORT = $report
    if ($CheckOnly) { $env:FRAMECUT_LAUNCHER_CHECK_ONLY = '1' }
    $savedPath = $env:PATH
    # Only Windows' folders: a DLL missing from the installation must not be found elsewhere.
    if ($CleanPath) { $env:PATH = "$env:SystemRoot\System32;$env:SystemRoot" }
    if ($PrependPath) { $env:PATH = "$PrependPath;$env:PATH" }
    try {
        $code = Invoke-Exe (Join-Path $dir 'Framecut.exe') $appArgs 60
    } finally {
        $env:PATH = $savedPath
        Remove-Item Env:FRAMECUT_LAUNCHER_REPORT, Env:FRAMECUT_LAUNCHER_CHECK_ONLY -ErrorAction SilentlyContinue
    }
    $text = if (Test-Path $report) { Get-Content $report -Raw -Encoding UTF8 } else { '' }
    return @($code, $text)
}
function Get-Manifest([string]$dir) {
    $lines = Get-Content (Join-Path $dir 'manifest.txt') -Encoding UTF8
    $version = ($lines | Where-Object { $_ -like 'version *' } | Select-Object -First 1).Substring(8).Trim()
    $files = $lines | Where-Object { $_ -match '^[0-9a-f]{64} ' } | ForEach-Object { ($_ -split '\s+', 3)[2] }
    return @{ Version = $version; Files = @($files) }
}
function Get-AppProcesses([string]$dir) {
    $exe = (Join-Path $dir 'app\framecut.exe')
    return @(Get-Process -Name framecut -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe })
}
function Stop-App([string]$dir) {
    foreach ($p in Get-AppProcesses $dir) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
}
# Names, sizes and times of the files under a folder: proves a step left it alone.
function Get-Snapshot([string]$dir) {
    if (-not (Test-Path $dir)) { return '' }
    return (Get-ChildItem $dir -Recurse -File -Force | Sort-Object FullName |
        ForEach-Object { "$($_.FullName)|$($_.Length)|$($_.LastWriteTimeUtc.Ticks)" }) -join "`n"
}
# Shell.Application reads links through IShellLinkW; WScript.Shell turns CJK names into "??".
function Get-ShortcutTarget([string]$lnk) {
    $shell = New-Object -ComObject Shell.Application
    $item = $shell.Namespace((Split-Path -Parent $lnk)).ParseName((Split-Path -Leaf $lnk))
    return $item.GetLink.Path
}
# Removes whatever an installation under $Work (or the default folder) left registered.
# Removes a junction itself, never what it points to (Remove-Item -Recurse in Windows
# PowerShell 5.1 may delete the target's contents).
function Remove-Junction([string]$path) {
    if ((Test-Path $path) -and ((Get-Item $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        cmd /c rmdir "$path" | Out-Null
    }
}
function Clear-Registration([string[]]$dirs) {
    $mine = { param($text) $text -and ($dirs | Where-Object { $text -like "*$_*" }) }
    if (Test-Path $ArpKey) {
        $loc = (Get-ItemProperty $ArpKey).InstallLocation
        if (& $mine $loc) {
            $u = Join-Path $loc 'uninstall.exe'
            if (Test-Path $u) { $null = Invoke-Exe $u @('--uninstall', '--quiet') }
            if (Test-Path $ArpKey) { Remove-Item $ArpKey -Recurse -Force }
        }
    }
    $cmdKey = "$ProgKey\shell\open\command"
    if ((Test-Path $cmdKey) -and (& $mine (Get-ItemProperty $cmdKey).'(default)')) {
        Remove-Item $ProgKey -Recurse -Force
        if ((Test-Path $ExtKey) -and (Get-ItemProperty $ExtKey).'(default)' -eq 'Framecut.Project') {
            Remove-Item $ExtKey -Recurse -Force
        }
    }
    if ((Test-Path $Shortcut) -and (& $mine (Get-ShortcutTarget $Shortcut))) { Remove-Item $Shortcut -Force }
}

New-Item -ItemType Directory -Force $Work | Out-Null
Set-Content -Path $Log -Value "Framecut installer test $(Get-Date -Format s) on $([Environment]::OSVersion.VersionString), user $env:USERNAME" -Encoding UTF8
foreach ($f in $Setup, $Folder, $Pack, $Stub) { if (-not (Test-Path $f)) { Write-Line "FAIL  missing $f (run scripts/package.ps1)"; exit 1 } }
if (Test-Path $ArpKey) {
    Write-Line "FAIL  Framecut is already installed for this user ($((Get-ItemProperty $ArpKey).InstallLocation)); not touching it"
    exit 1
}
if ((Test-Path $ExtKey) -or (Test-Path $ProgKey)) {
    Write-Line "FAIL  a .framecut file type is already registered for this user; not touching it"
    exit 1
}

$Base = Get-Manifest $Folder
$Version = $Base.Version
$Dir = if ($DefaultDir) {
    Join-Path $env:LOCALAPPDATA 'Programs\Framecut'
} else {
    # A name with accented Latin and two CJK characters, spelled with character codes: Windows
    # PowerShell 5.1 reads this file as ANSI.
    $unicode = "Pr$([char]0xF8)grams $([char]0xFC)n$([char]0xEF)c$([char]0xF8)d$([char]0xE9) $([char]0x6D4B)$([char]0x8BD5)"
    Join-Path (Join-Path $Work $unicode) 'Framecut'
}
$DataDirs = @((Join-Path $env:APPDATA 'Framecut'), (Join-Path $env:LOCALAPPDATA 'Framecut'))
Write-Line "Version $Version, installing to $Dir"
$Aside = Join-Path $Work 'aside'
New-Item -ItemType Directory -Force $Aside | Out-Null

$Occupied = Join-Path $Work 'occupied'
$NotInstalled = Join-Path $Work 'not-installed'
$Linked = Join-Path $Work 'linked\Framecut'
$Victim = Join-Path $Work 'victim'
$OtherProgId = 'Framecut.InstallerTest.OtherEditor'
$OtherProgKey = "HKCU:\Software\Classes\$OtherProgId"

try {
    $dataBefore = ($DataDirs | ForEach-Object { Get-Snapshot $_ }) -join "`n"

    Test-Step 'setup refuses a folder holding files that are not Framecut''s, and changes nothing there' {
        New-Item -ItemType Directory -Force (Join-Path $Occupied '.setup-mine') | Out-Null
        # Named like files setup installs and like its work folders.
        Set-Content (Join-Path $Occupied 'build.txt') 'my notes' -Encoding UTF8
        Set-Content (Join-Path $Occupied '.setup-mine\keep.txt') 'keep' -Encoding UTF8
        $before = Get-Snapshot $Occupied
        $code = Invoke-Setup $Setup @('--dir', $Occupied)
        Assert ($code -eq 8) "exit code $code"
        Assert ((Get-Snapshot $Occupied) -eq $before) 'the folder changed'
        Assert (@(Get-ChildItem $Occupied -Force).Count -eq 2) 'setup wrote into the folder'
        Assert (-not (Test-Path $ArpKey)) 'registered anyway'
    }

    Test-Step 'install to a Unicode folder' {
        $more = if ($DefaultDir) { @() } else { @('--dir', $Dir) }
        $code = Invoke-Setup $Setup $more
        Assert ($code -eq 0) "setup exit code $code"
        Assert (Test-Path (Join-Path $Dir 'Framecut.exe')) 'Framecut.exe missing'
        Assert (Test-Path (Join-Path $Dir 'setup\Framecut-Setup.exe')) 'cached setup missing'
        Assert (-not (Get-ChildItem $Dir -Force -Filter '.setup-*')) 'work folders left behind'
        $code = Invoke-Exe (Join-Path $Dir 'uninstall.exe') @('--verify', '--quiet')
        Assert ($code -eq 0) "verify exit code $code"
    }

    Test-Step 'Add/Remove Programs entry, file type and Start menu shortcut' {
        $arp = Get-ItemProperty $ArpKey
        Assert ($arp.DisplayVersion -eq $Version) "DisplayVersion $($arp.DisplayVersion)"
        Assert ($arp.InstallLocation -eq $Dir) "InstallLocation $($arp.InstallLocation)"
        Assert ($arp.UninstallString -eq "`"$Dir\uninstall.exe`" --uninstall") "UninstallString $($arp.UninstallString)"
        Assert ($arp.EstimatedSize -gt 0) 'EstimatedSize'
        Assert ((Get-ItemProperty $ExtKey).'(default)' -eq 'Framecut.Project') '.framecut default'
        $open = (Get-ItemProperty "$ProgKey\shell\open\command").'(default)'
        Assert ($open -eq "`"$Dir\Framecut.exe`" `"%1`"") "open command $open"
        Assert (Test-Path $Shortcut) 'no Start menu shortcut'
        $target = Get-ShortcutTarget $Shortcut
        Assert ($target -eq "$Dir\Framecut.exe") "shortcut target $target"
    }

    Test-Step 'launcher finds every file' {
        $r = Invoke-Launcher $Dir -CheckOnly
        Assert ($r[0] -eq 0 -and $r[1] -match '^ok') "exit $($r[0]): $($r[1])"
    }

    Test-Step 'uninstall and repair act only on installations' {
        New-Item -ItemType Directory -Force (Join-Path $NotInstalled '.setup-old') | Out-Null
        Set-Content (Join-Path $NotInstalled 'Framecut.exe') 'not a program' -Encoding UTF8
        Set-Content (Join-Path $NotInstalled 'uninstall.exe') 'not a program' -Encoding UTF8
        Set-Content (Join-Path $NotInstalled '.setup-old\keep.txt') 'keep' -Encoding UTF8
        $before = Get-Snapshot $NotInstalled
        foreach ($mode in '--uninstall', '--repair') {
            $code = Invoke-Setup (Join-Path $Dir 'uninstall.exe') @($mode, '--dir', $NotInstalled)
            Assert ($code -eq 1) "$mode exit code $code"
        }
        Assert ((Get-Snapshot $NotInstalled) -eq $before) 'the folder changed'
        Assert (Test-Path $ArpKey) 'the real installation was unregistered'
        $r = Invoke-Launcher $Dir -CheckOnly
        Assert ($r[0] -eq 0) "launcher: $($r[1])"
    }

    Test-Step 'the installation holds the programs, libraries and licenses it should' {
        $app = @(Get-ChildItem (Join-Path $Dir 'app') -Recurse -File | ForEach-Object { $_.Name } | Sort-Object)
        $expected = 'avcodec-63.dll', 'avformat-63.dll', 'avutil-61.dll', 'framecut.exe', 'swresample-7.dll', 'swscale-10.dll'
        Assert (($app -join ' ') -eq ($expected -join ' ')) "app\ holds $($app -join ', ')"
        foreach ($exe in 'Framecut.exe', 'uninstall.exe', 'app\framecut.exe') {
            $info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo((Join-Path $Dir $exe))
            Assert ($info.ProductName -eq 'Framecut' -and $info.ProductVersion -eq $Version) "$exe says it is '$($info.ProductName)' $($info.ProductVersion)"
        }
        # Every file the notice points to is there and has content.
        $notice = Get-Content (Join-Path $Dir 'licenses\NOTICE.txt') -Raw -Encoding UTF8
        $named = @([regex]::Matches($notice, 'licenses\\([A-Za-z0-9*.-]+\.(txt|html))') | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique)
        foreach ($name in $named) {
            $files = @(Get-ChildItem (Join-Path $Dir 'licenses') -Filter $name)
            Assert ($files.Count -gt 0 -and @($files | Where-Object { $_.Length -lt 1000 }).Count -eq 0) "licenses\$name is missing or empty"
        }
        foreach ($name in 'FFmpeg-LICENSE.txt', 'GPL-3.0.txt', 'FFmpeg-SOURCE.txt', 'FFmpeg-LIBRARIES.txt', 'RUST-CRATES.txt', 'RUST-STANDARD-LIBRARY.html', 'Inter-LICENSE.txt') {
            Assert ($name -in $named) "the notice doesn't name $name"
        }
    }

    if ($LaunchApp) {
        # Start, screenshot, close, crash markers, .framecut files by double click: app-smoke.ps1.
        Test-Step 'the installed app runs (the smoke test above)' {
            $options = @{ Dir = $Dir; Materials = $Tools; Work = $Work; Log = $Log; Association = $true; RealData = [bool]$DefaultDir }
            if ($Shots) { $options.Shots = $Shots }
            & (Join-Path $PSScriptRoot 'app-smoke.ps1') @options
            Assert ($LASTEXITCODE -eq 0) 'see the FAIL lines above'
        }
    }

    $avutil = Join-Path $Dir 'app\avutil-61.dll'
    Test-Step 'missing DLL: launcher names it and starts nothing' {
        Move-Item $avutil $Aside
        try {
            $r = Invoke-Launcher $Dir
            Assert ($r[0] -eq 10) "exit $($r[0])"
            Assert ($r[1] -match '^damaged' -and $r[1] -match 'avutil-61\.dll is missing') $r[1]
            Assert ((Get-AppProcesses $Dir).Count -eq 0) 'the app started'
        } finally {
            Move-Item (Join-Path $Aside 'avutil-61.dll') $avutil -Force
        }
    }

    Test-Step 'wrong DLL: launcher reports it differs' {
        Copy-Item $avutil $Aside -Force
        Copy-Item (Join-Path $Dir 'app\swscale-10.dll') $avutil -Force
        try {
            $r = Invoke-Launcher $Dir
            Assert ($r[0] -eq 10) "exit $($r[0])"
            Assert ($r[1] -match 'avutil-61\.dll differs') $r[1]
        } finally {
            Copy-Item (Join-Path $Aside 'avutil-61.dll') $avutil -Force
        }
    }

    Test-Step 'unloadable app: launcher explains the loader failure' {
        # The manifest no longer lists the DLL, so the launcher's check passes and Windows'
        # loader is what fails.
        $manifest = Join-Path $Dir 'manifest.txt'
        Copy-Item $manifest $Aside -Force
        Move-Item $avutil $Aside -Force
        try {
            $text = Get-Content $manifest -Encoding UTF8 | Where-Object { $_ -notmatch 'avutil-61\.dll' }
            [System.IO.File]::WriteAllLines($manifest, [string[]]$text)
            $r = Invoke-Launcher $Dir -CleanPath
            Stop-App $Dir
            Assert ($r[0] -eq 11) "exit $($r[0]): $($r[1])"
            Assert ($r[1] -match 'loader-failed 0xC0000135') $r[1]
            Assert ($r[1] -match 'missing avutil-61\.dll \(needed by') $r[1]
        } finally {
            Stop-App $Dir
            Move-Item (Join-Path $Aside 'avutil-61.dll') $avutil -Force
            Copy-Item (Join-Path $Aside 'manifest.txt') $manifest -Force
        }
    }

    Test-Step 'a DLL missing from app\ is never taken from PATH or the current folder' {
        # As above, but the DLL is on PATH and in the folder it is started from: the app is
        # linked to look only in app\ and System32, so Windows still refuses to load it.
        $manifest = Join-Path $Dir 'manifest.txt'
        Copy-Item $manifest $Aside -Force
        Move-Item $avutil $Aside -Force
        $planted = Join-Path $Work 'avutil-61.dll'
        Copy-Item (Join-Path $Aside 'avutil-61.dll') $planted -Force
        try {
            $text = Get-Content $manifest -Encoding UTF8 | Where-Object { $_ -notmatch 'avutil-61\.dll' }
            [System.IO.File]::WriteAllLines($manifest, [string[]]$text)
            $r = Invoke-Launcher $Dir -PrependPath $Aside
            Stop-App $Dir
            Assert ($r[0] -eq 11) "exit $($r[0]): $($r[1])"
            Assert ($r[1] -match 'loader-failed 0xC0000135') $r[1]
        } finally {
            Stop-App $Dir
            Remove-Item $planted -Force -ErrorAction SilentlyContinue
            Move-Item (Join-Path $Aside 'avutil-61.dll') $avutil -Force
            Copy-Item (Join-Path $Aside 'manifest.txt') $manifest -Force
        }
    }

    Test-Step 'repair refuses to follow a junction inside the installation' {
        # Someone's folder, holding files named like ours, linked in place of licenses\.
        $licenses = Join-Path $Dir 'licenses'
        New-Item -ItemType Directory -Force $Victim | Out-Null
        foreach ($f in Get-ChildItem $licenses -File) {
            Set-Content (Join-Path $Victim $f.Name) "someone else's $($f.Name)" -Encoding UTF8
        }
        $before = Get-Snapshot $Victim
        Move-Item $licenses (Join-Path $Aside 'licenses')
        try {
            cmd /c mklink /J "$licenses" "$Victim" | Out-Null
            Assert ($LASTEXITCODE -eq 0) 'mklink /J failed'
            $code = Invoke-Setup (Join-Path $Dir 'uninstall.exe') @('--repair')
            Assert ($code -eq 1) "repair exit code $code"
            Assert ((Get-Snapshot $Victim) -eq $before) 'files behind the junction changed'
        } finally {
            Remove-Junction $licenses
            Move-Item (Join-Path $Aside 'licenses') $licenses
        }
        $code = Invoke-Exe (Join-Path $Dir 'uninstall.exe') @('--verify', '--quiet')
        Assert ($code -eq 0) "verify after restoring licenses\: $code"
    }

    Test-Step 'repair restores deleted and damaged files' {
        Remove-Item (Join-Path $Dir 'app\swscale-10.dll')
        Add-Content (Join-Path $Dir 'licenses\NOTICE.txt') 'damage'
        $code = Invoke-Setup (Join-Path $Dir 'uninstall.exe') @('--repair')
        Assert ($code -eq 0) "repair exit code $code"
        $code = Invoke-Exe (Join-Path $Dir 'uninstall.exe') @('--verify', '--quiet')
        Assert ($code -eq 0) "verify after repair: $code"
        # The downloaded setup repairs too (same version).
        Remove-Item $avutil
        $code = Invoke-Setup $Setup @()
        Assert ($code -eq 0) "setup repair exit code $code"
        Assert (Test-Path $avutil) 'avutil not restored'
    }

    Test-Step 'a running Framecut blocks setup until closed' {
        $lock = [System.IO.File]::Open((Join-Path $Dir 'app\framecut.exe'), 'Open', 'Read', 'None')
        try {
            $code = Invoke-Setup $Setup @()
            Assert ($code -eq 4) "exit code $code"
        } finally {
            $lock.Close()
        }
    }

    # A newer version: one file changed, one removed, one added.
    $nextVersion = ($Version -replace '-.*$', '') -split '\.'
    $nextVersion[-1] = [string]([int]$nextVersion[-1] + 1)
    $nextVersion = ($nextVersion -join '.') + '-test'
    $NextFolder = Join-Path $Work 'next\Framecut'
    $NextSetup = Join-Path $Work 'next\Framecut-Setup-next.exe'
    $sentinel = Join-Path $Dir 'my notes.txt'
    Test-Step "update to $nextVersion keeps the user's files" {
        if (Test-Path $NextFolder) { Remove-Item -Recurse -Force $NextFolder }
        New-Item -ItemType Directory -Force (Split-Path $NextFolder) | Out-Null
        Copy-Item -Recurse $Folder $NextFolder
        Add-Content (Join-Path $NextFolder 'licenses\NOTICE.txt') 'next version'
        Remove-Item (Join-Path $NextFolder 'licenses\Inter-LICENSE.txt')
        Set-Content (Join-Path $NextFolder 'licenses\NEW.txt') 'new file' -Encoding UTF8
        & $Pack manifest $NextFolder --version $nextVersion | Out-Null
        Assert ($LASTEXITCODE -eq 0) 'pack manifest failed'
        & $Pack setup --stub $Stub --dir $NextFolder --out $NextSetup --level 1 | Out-Null
        Assert ($LASTEXITCODE -eq 0) 'pack setup failed'
        Set-Content $sentinel 'mine' -Encoding UTF8
        # Someone's file where the new version puts one of its own: the update stops before
        # changing anything.
        $inTheWay = Join-Path $Dir 'licenses\NEW.txt'
        Set-Content $inTheWay 'mine too' -Encoding UTF8
        $code = Invoke-Setup $NextSetup @()
        Assert ($code -eq 1) "update over someone's file: exit code $code"
        Assert ((Get-Content $inTheWay -Raw) -match 'mine too') "someone's file was replaced"
        Assert ((Get-Manifest $Dir).Version -eq $Version) 'updated anyway'
        Assert (-not (Get-ChildItem $Dir -Force -Filter '.setup-*')) 'work folders left behind'
        Remove-Item $inTheWay
        $code = Invoke-Setup $NextSetup @()
        Assert ($code -eq 0) "update exit code $code"
        Assert ((Get-ItemProperty $ArpKey).DisplayVersion -eq $nextVersion) 'DisplayVersion not updated'
        Assert ((Get-Manifest $Dir).Version -eq $nextVersion) 'manifest not updated'
        Assert ((Get-Content (Join-Path $Dir 'licenses\NOTICE.txt') -Raw) -match 'next version') 'changed file not replaced'
        Assert (-not (Test-Path (Join-Path $Dir 'licenses\Inter-LICENSE.txt'))) 'removed file still there'
        Assert (Test-Path (Join-Path $Dir 'licenses\NEW.txt')) 'new file missing'
        Assert ((Get-Content $sentinel -Raw) -match 'mine') "the user's file changed"
        Assert ((Get-Item (Join-Path $Dir 'setup\Framecut-Setup.exe')).Length -eq (Get-Item $NextSetup).Length) 'cached setup not updated'
        Assert (-not (Get-ChildItem $Dir -Force -Filter '.setup-*')) 'work folders left behind'
        $r = Invoke-Launcher $Dir -CheckOnly
        Assert ($r[0] -eq 0) "launcher after update: $($r[1])"
    }

    Test-Step 'an older setup refuses to downgrade quietly, then does when allowed' {
        $code = Invoke-Setup $Setup @()
        Assert ($code -eq 5) "exit code $code"
        Assert ((Get-ItemProperty $ArpKey).DisplayVersion -eq $nextVersion) 'version changed'
        $code = Invoke-Setup $Setup @('--allow-downgrade')
        Assert ($code -eq 0) "downgrade exit code $code"
        Assert ((Get-Manifest $Dir).Version -eq $Version) 'not downgraded'
        Assert (Test-Path (Join-Path $Dir 'licenses\Inter-LICENSE.txt')) 'file not restored'
        Assert (-not (Test-Path (Join-Path $Dir 'licenses\NEW.txt'))) 'newer file left'
    }

    Test-Step 'uninstall removes only what setup installed' {
        $dataBeforeUninstall = ($DataDirs | ForEach-Object { Get-Snapshot $_ }) -join "`n"
        $code = Invoke-Setup (Join-Path $Dir 'uninstall.exe') @('--uninstall')
        Assert ($code -eq 0) "uninstall exit code $code"
        Assert (-not (Test-Path $ArpKey)) 'Add/Remove Programs entry left'
        Assert (-not (Test-Path $ProgKey)) 'Framecut.Project left'
        Assert (-not (Test-Path $ExtKey)) '.framecut left'
        Assert (-not (Test-Path $Shortcut)) 'shortcut left'
        $left = @(Get-ChildItem $Dir -Recurse -Force | ForEach-Object { $_.Name })
        Assert ($left.Count -eq 1 -and $left[0] -eq 'my notes.txt') "left: $($left -join ', ')"
        $dataAfter = ($DataDirs | ForEach-Object { Get-Snapshot $_ }) -join "`n"
        Assert ($dataAfter -eq $dataBeforeUninstall) 'projects, settings or caches changed'
        Remove-Item $sentinel
        $moved = @(Get-ChildItem $env:TEMP -Filter 'Framecut-uninstall-*.tmp' -ErrorAction SilentlyContinue)
        Write-Line "      uninstaller moved to the temporary folder: $($moved.Count) file(s)"
    }

    Test-Step "another program's .framecut file type is kept; uninstall never follows a junction" {
        # A file type someone else registered (its ProgID exists): setup only joins Open with.
        New-Item -Path $OtherProgKey -Force | Out-Null
        New-Item -Path $ExtKey -Force | Out-Null
        Set-Item -Path $ExtKey -Value $OtherProgId
        $code = Invoke-Setup $Setup @('--dir', $Linked)
        Assert ($code -eq 0) "install exit code $code"
        Assert ((Get-ItemProperty $ExtKey).'(default)' -eq $OtherProgId) '.framecut taken over'
        Assert ($null -ne (Get-ItemProperty "$ExtKey\OpenWithProgids").'Framecut.Project') 'not in Open with'
        # Someone's folder, holding files named like ours, linked in place of licenses\.
        $licenses = Join-Path $Linked 'licenses'
        New-Item -ItemType Directory -Force $Victim | Out-Null
        foreach ($f in Get-ChildItem $licenses -File) {
            Set-Content (Join-Path $Victim $f.Name) "someone else's $($f.Name)" -Encoding UTF8
        }
        $before = Get-Snapshot $Victim
        Remove-Item -Recurse -Force $licenses
        cmd /c mklink /J "$licenses" "$Victim" | Out-Null
        Assert ($LASTEXITCODE -eq 0) 'mklink /J failed'
        try {
            $code = Invoke-Setup (Join-Path $Linked 'uninstall.exe') @('--uninstall')
            Assert ($code -eq 7) "uninstall exit code $code (expected 7: files behind the junction left)"
            Assert ((Get-Snapshot $Victim) -eq $before) 'files behind the junction changed'
            Assert (-not (Test-Path (Join-Path $Linked 'Framecut.exe'))) 'Framecut.exe left'
            Assert (-not (Test-Path $ArpKey)) 'Add/Remove Programs entry left'
            Assert ((Get-ItemProperty $ExtKey).'(default)' -eq $OtherProgId) ".framecut's owner changed"
            Assert (-not (Test-Path $ProgKey)) 'Framecut.Project left'
        } finally {
            Remove-Junction $licenses
        }
    }

    if (-not ($LaunchApp -and $DefaultDir)) {  # there the app itself wrote its settings and logs
        Test-Step 'setup never touched projects, settings or caches' {
            $dataAfter = ($DataDirs | ForEach-Object { Get-Snapshot $_ }) -join "`n"
            Assert ($dataAfter -eq $dataBefore) 'the data folders changed'
        }
    }

    # Long paths: the longest installed path may have 259 characters (Windows can't start
    # programs from longer ones); one more and setup refuses before writing anything.
    $longest = (@($Base.Files) + @('setup\Framecut-Setup.exe') | Measure-Object -Property Length -Maximum).Maximum
    $longBase = Join-Path $Work 'long'
    $fill = 259 - $longest - 1 - $longBase.Length - 1
    if ($fill -lt 1) {
        Write-Line "SKIP  long paths: the work folder's path is already too long"
    } else {
        $okDir = Join-Path $longBase ('L' * $fill)
        $badDir = Join-Path $longBase ('L' * ($fill + 1))
        Test-Step "a folder whose longest file path is 260 characters is refused" {
            $code = Invoke-Setup $Setup @('--dir', $badDir)
            Assert ($code -eq 8) "exit code $code"
            Assert (-not (Test-Path $badDir)) 'the folder was created'
            Assert (-not (Test-Path $ArpKey)) 'registered anyway'
        }
        Test-Step "a folder whose longest file path is 259 characters works" {
            $code = Invoke-Setup $Setup @('--dir', $okDir)
            Assert ($code -eq 0) "exit code $code"
            $r = Invoke-Launcher $okDir -CheckOnly
            Assert ($r[0] -eq 0) "launcher: $($r[1])"
            $code = Invoke-Exe (Join-Path $okDir 'uninstall.exe') @('--verify', '--quiet')
            Assert ($code -eq 0) "verify exit code $code"
            $code = Invoke-Setup (Join-Path $okDir 'uninstall.exe') @('--uninstall')
            Assert ($code -eq 0) "uninstall exit code $code"
            Assert (-not (Test-Path $okDir)) 'folder left'
        }
    }

    Test-Step 'nothing of Framecut is left on the machine' {
        foreach ($key in $ArpKey, $ProgKey) { Assert (-not (Test-Path $key)) "$key left" }
        Assert (-not (Test-Path $Shortcut)) 'Start menu shortcut left'
        if (Test-Path "$ExtKey\OpenWithProgids") {
            Assert ($null -eq (Get-ItemProperty "$ExtKey\OpenWithProgids").'Framecut.Project') 'still in Open with'
        }
        # The folder itself stays while it holds a user's file, which the test took out since.
        $left = @(foreach ($d in $Dir, $Linked, $longBase) { if (Test-Path $d) { Get-ChildItem $d -Recurse -Force -File | ForEach-Object { $_.FullName } } })
        Assert ($left.Count -eq 0) "files left: $($left -join ', ')"
        Assert ($null -eq (Get-Process -Name framecut -ErrorAction SilentlyContinue)) 'Framecut still runs'
    }
} finally {
    Stop-App $Dir
    Remove-Junction (Join-Path $Dir 'licenses')
    Remove-Junction (Join-Path $Linked 'licenses')
    Clear-Registration @($Work, $Dir)
    # The other program's file type the junction test made up.
    if ((Test-Path $ExtKey) -and (Get-ItemProperty $ExtKey).'(default)' -eq $OtherProgId) {
        Remove-Item $ExtKey -Recurse -Force
    }
    if (Test-Path $OtherProgKey) { Remove-Item $OtherProgKey -Recurse -Force }
    $leftovers = @($Dir, $Aside, $Occupied, $NotInstalled, $Victim) +
        @('linked', 'long', 'next', 'package', 'test-tools', 'smoke-data' | ForEach-Object { Join-Path $Work $_ })
    if (-not $DefaultDir) { $leftovers += Split-Path -Parent $Dir }
    foreach ($d in $leftovers) {
        if (Test-Path $d) { Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue }
    }
    # The uninstallers that moved themselves out of their folders (the next setup run would
    # delete them; no setup runs after the test).
    Get-ChildItem $env:TEMP -Filter 'Framecut-uninstall-*.tmp' -File -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
}

$failed = @($script:results | Where-Object { -not $_ }).Count
$total = $script:results.Count
if ($failed -eq 0) { Write-Line "RESULT: PASS ($total checks)"; exit 0 }
Write-Line "RESULT: FAIL ($failed of $total checks failed)"
exit 1
