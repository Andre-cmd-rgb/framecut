# Starts an installed Framecut many times in a row, to catch crashes that only happen now and
# then while it starts. Each launch opens a project, waits until its first decoded frame has been
# drawn, stays open for -StaySec more (the crash it was written for came about a second after the
# start) and closes the window. Fails when a launch ends with an exit code other than 0, by itself
# or without a clean end in its log, when it hangs, and when Windows wrote a crash dump or
# reported an error of framecut.exe meanwhile. Prints every exit code.
#
# Odd launches start with an empty data folder (probing, thumbnails and waveforms run beside the
# first frame), even ones share one (all of that is cached). The last ones (-PageHeap) run under
# full page heap, where Windows stops the program at the very instruction that writes past a heap
# block or uses one that was freed. That needs an administrator; without, they run as usual and
# the output says so.
#
# It can't hang: every wait has a limit, and after -LimitSec no launch starts any more. A computer
# too slow for all of them passes with those it made, and the output says how many.
#
# Windows' settings are put back at the end, also after an error or Ctrl+C. If the PowerShell
# window is closed in the middle or the computer goes off, they stay: every start of Framecut runs
# under page heap (slow, and it takes far more memory), its crash dumps go to -Out, and Windows
# shows no dialog when a program of this user crashes. This removes them (as an administrator):
#   $k = 'Software\Microsoft\Windows\Windows Error Reporting'
#   Remove-Item 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\framecut.exe' -Recurse
#   Remove-Item "HKLM:\$k\LocalDumps\framecut.exe" -Recurse
#   Remove-ItemProperty "HKCU:\$k" DontShowUI
# "HKLM:\$k\LocalDumps" is left too if this computer had none; remove it if it is empty.
#
# .github/workflows/package.yml runs it on a fresh machine with the smoke test's movie:
#   powershell -ExecutionPolicy Bypass -File scripts/startup-stress.ps1 -Dir <installation> `
#       -Materials <dist\test-tools> -Work <scratch folder>
# For a computer with a graphics card, and a project with real footage (it opens windows: run it
# through scripts/screen.sh, as an administrator for page heap and dumps). The timeline has to
# start with footage: a gap or a title decodes nothing, and every launch would fail.
#   ... -Dir <installation> -Project <file.framecut> -Work <scratch folder> `
#       -Launches 100 -PageHeap 40 -LimitSec 3600 -FullDumps
# The app's settings, caches and logs go to the scratch folder; nothing edits the project.
param(
    [Parameter(Mandatory = $true)] [string]$Dir,
    [string]$Project,
    # Without -Project: smoke.mp4 (made by scripts/package.ps1) and app-smoke-project.json.
    [string]$Materials,
    [Parameter(Mandatory = $true)] [string]$Work,
    # The log, crash dumps and the logs of launches that failed; default <Work>\out.
    [string]$Out,
    [int]$Launches = 30,
    # How many of them run under full page heap.
    [int]$PageHeap = 8,
    [int]$LimitSec = 420,
    # Seconds a launch stays open after its first frame, while the rest of the start goes on.
    [int]$StaySec = 3,
    # Whole memory in the dumps instead of the threads' stacks: hundreds of megabytes each.
    [switch]$FullDumps
)
$ErrorActionPreference = 'Stop'
$Dir = [System.IO.Path]::GetFullPath($Dir)
$Work = [System.IO.Path]::GetFullPath($Work)
if (-not $Out) { $Out = Join-Path $Work 'out' }
$Out = [System.IO.Path]::GetFullPath($Out)
$AppExe = Join-Path $Dir 'app\framecut.exe'
$Data = Join-Path $Work 'data'
$Dumps = Join-Path $Out 'dumps'
New-Item -ItemType Directory -Force $Work, $Out, $Data, $Dumps | Out-Null
$Log = Join-Path $Out 'startup-stress.log'

# Seconds a launch may take to show its first frame, and then to close.
$StartLimit = 45
$CloseLimit = 30
# Under page heap every allocation takes a page of its own.
$PageHeapStartLimit = 90

$DumpsKey = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps'
$WerKey = "$DumpsKey\framecut.exe"
$HeapKey = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\framecut.exe'
$UserWerKey = 'HKCU:\Software\Microsoft\Windows\Windows Error Reporting'
# Framecut's own setting for crash dumps (off in the empty data folders: a launch removes it).
$UserDumpKey = "$UserWerKey\LocalDumps\framecut.exe"
$UserDumps = Join-Path $env:LOCALAPPDATA 'CrashDumps'

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class FramecutStress {
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int t, uint flags);
}
"@

function Write-Line([string]$text) {
    Write-Host $text
    Add-Content -Path $Log -Value $text -Encoding UTF8
}
# Something that wasn't tested as asked, without being a fault of the app.
function Write-Note([string]$text) {
    Write-Line "NOTE  $text"
    if ($env:GITHUB_ACTIONS) { Write-Host "::warning::Startup stress: $text" }
}

# The newest session in the log of data folder $folder, or ''. The app keeps the file open.
function Get-Session([string]$folder) {
    $path = Join-Path $folder 'Logs\framecut.log'
    if (-not (Test-Path $path)) { return '' }
    $stream = [System.IO.File]::Open($path, 'Open', 'Read', 'ReadWrite, Delete')
    try {
        $reader = New-Object System.IO.StreamReader $stream, ([System.Text.Encoding]::UTF8)
        $text = $reader.ReadToEnd()
    } finally {
        $stream.Dispose()
    }
    $at = $text.LastIndexOf('==== Framecut ', [System.StringComparison]::Ordinal)
    if ($at -lt 0) { return '' }
    return $text.Substring($at)
}
function Get-SessionId([string]$session) {
    if ($session -match 'session (\d+-\d+(-\d+)?) ') { return $Matches[1] }
    return ''
}

# Sets up a registry key that must not exist yet, so that removing it puts everything back.
# Returns whether it did.
function Set-OwnKey([string]$key, [hashtable]$values, [string]$what) {
    if (Test-Path $key) {
        Write-Note "$what is already set up on this computer ($key), maybe by a run that was cut off (see this script's header); left as it is"
        return $false
    }
    try {
        New-Item -Path $key -Force | Out-Null
        foreach ($name in $values.Keys) {
            $kind = if ($values[$name] -is [string]) { 'String' } else { 'DWord' }
            New-ItemProperty -Path $key -Name $name -Value $values[$name] -PropertyType $kind | Out-Null
        }
        return $true
    } catch {
        Write-Note "no $what`: $($_.Exception.Message)"
        if (Test-Path $key) { Remove-Item $key -Recurse -Force -ErrorAction SilentlyContinue }
        return $false
    }
}
# Puts one setting back. A failure doesn't keep the others from being put back, and is reported.
function Restore-Setting([string]$what, [scriptblock]$undo) {
    try { & $undo } catch {
        [void]$problems.Add("$what could not be put back, see this script's header: $($_.Exception.Message)")
    }
}

# One launch. Returns @{ Code; Problem; Shown; Total; Heap }: the exit code ($null when it had to
# be ended), what went wrong ('' for nothing), the seconds until the first frame and until the
# end, and whether page heap was really on.
function Start-Once([string]$folder, [int]$limit) {
    $result = @{ Code = $null; Problem = ''; Shown = $null; Total = $null; Heap = $false }
    $before = Get-SessionId (Get-Session $folder)
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    $app = Start-Process -FilePath $AppExe -ArgumentList "`"$Project`"" -WorkingDirectory $Work -PassThru
    try {
        $null = $app.Handle  # keeps the exit code readable
        $raised = $false
        while ($true) {
            if ($app.HasExited) { $result.Problem = 'ended by itself while starting'; break }
            $app.Refresh()
            $window = $app.MainWindowHandle
            if (-not $raised -and $window -ne [IntPtr]::Zero) {
                # Framecut draws no video while another window covers it. -1 is HWND_TOPMOST;
                # 0x13 keeps size, position and focus, and 0x4000 (SWP_ASYNCWINDOWPOS) doesn't
                # wait for the app, which may hang.
                [void][FramecutStress]::SetWindowPos($window, [IntPtr](-1), 0, 0, 0, 0, 0x4013)
                $raised = $true
            }
            $session = Get-Session $folder
            $isNew = $session -and (Get-SessionId $session) -ne $before
            # Logged once the first decoded frame has been drawn.
            if ($raised -and $isNew -and $session -match 'session: video decode: ') { break }
            if ($clock.Elapsed.TotalSeconds -gt $limit) { $result.Problem = "no decoded frame after $limit s"; break }
            Start-Sleep -Milliseconds 100
        }
        if (-not $result.Problem) {
            $result.Shown = $clock.Elapsed.TotalSeconds
            if ($app.WaitForExit($StaySec * 1000)) {
                $result.Problem = "ended by itself within $StaySec s after its first frame"
            }
        }
        if (-not $result.Problem) {
            # Windows loads it for its page heap, and only then.
            $result.Heap = @($app.Modules | Where-Object { $_.ModuleName -eq 'verifier.dll' }).Count -gt 0
            $asked = $app.CloseMainWindow()
            if (-not $app.WaitForExit($CloseLimit * 1000)) {
                $result.Problem = if ($asked) { "did not close in $CloseLimit s" } else { 'took no close request' }
            }
        }
    } catch {
        # The process may end between two looks at it.
        $result.Problem = "could not be followed: $($_.Exception.Message)"
    } finally {
        if ($app.WaitForExit(2000)) {
            $result.Code = $app.ExitCode
        } else {
            try { $app.Kill(); [void]$app.WaitForExit(10000) } catch { Write-Line "      $($_.Exception.Message)" }
        }
        $result.Total = $clock.Elapsed.TotalSeconds
        $app.Dispose()
    }
    if ($null -ne $result.Code -and $result.Code -ne 0) {
        $result.Problem = "exit code $(Format-Code $result.Code) $($result.Problem)".Trim()
    } elseif (-not $result.Problem -and $null -eq $result.Code) {
        # PowerShell gives $null, not an error, for a property that can't be read.
        $result.Problem = 'its exit code could not be read'
    } elseif (-not $result.Problem -and (Get-Session $folder) -notmatch 'ended cleanly') {
        $result.Problem = 'its log does not end cleanly'
    }
    return $result
}
function Format-Code($code) {
    if ($null -eq $code) { return 'none' }
    return '0x{0:X8}' -f $code
}
function Format-Seconds($seconds) {
    if ($null -eq $seconds) { return '-' }
    return [string]::Format([System.Globalization.CultureInfo]::InvariantCulture, '{0:0.0} s', $seconds)
}

$start = Get-Date
$savedDataDir = $env:FRAMECUT_DATA_DIR
$savedNoUi = $null
$ownNoUi = $false
$ownHeap = $false
$hadHeapKey = Test-Path $HeapKey
$hadDumpsKey = Test-Path $DumpsKey
$hadWerKey = Test-Path $WerKey
$hadUserDumpKey = Test-Path $UserDumpKey
$problems = New-Object System.Collections.ArrayList
$codes = New-Object System.Collections.ArrayList
$heapRuns = 0
try {
    Write-Line "Startup stress $(Get-Date -Format s) on $([Environment]::OSVersion.VersionString): $Launches launches, the last $PageHeap under page heap, $LimitSec s at most"
    if (-not (Test-Path $AppExe)) { throw "missing $AppExe" }
    if (Get-Process -Name framecut -ErrorAction SilentlyContinue) { throw 'Framecut is already running' }
    if (-not $Project) {
        if (-not $Materials) { throw 'give a -Project, or -Materials for the test movie' }
        $movie = Join-Path $Work 'smoke.mp4'
        Copy-Item (Join-Path $Materials 'smoke.mp4') $movie -Force
        $template = [System.IO.File]::ReadAllText((Join-Path $Materials 'app-smoke-project.json'))
        $Project = Join-Path $Work 'stress.framecut'
        [System.IO.File]::WriteAllText($Project, $template.Replace('@MOVIE@', $movie.Replace('\', '\\')))
    }
    $Project = [System.IO.Path]::GetFullPath($Project)
    if (-not (Test-Path $Project)) { throw "missing $Project" }

    # A crash must end the process, not wait for an answer to a dialog.
    if (-not (Test-Path $UserWerKey)) { New-Item -Path $UserWerKey -Force | Out-Null }
    $savedNoUi = (Get-ItemProperty $UserWerKey).DontShowUI
    Set-ItemProperty $UserWerKey -Name DontShowUI -Value 1 -Type DWord
    $ownNoUi = $true
    $type = if ($FullDumps) { 2 } else { 1 }
    $null = Set-OwnKey $WerKey @{ DumpFolder = $Dumps; DumpType = $type; DumpCount = 10 } 'crash dumps by Windows Error Reporting'

    for ($n = 1; $n -le $Launches; $n++) {
        $heap = $n -gt $Launches - $PageHeap
        if (((Get-Date) - $start).TotalSeconds -gt $LimitSec) {
            $left = $Launches - $n + 1
            Write-Note "$LimitSec s are over: $left of $Launches launches not made (see -LimitSec)"
            break
        }
        if ($heap -and -not $ownHeap) {
            # What `gflags /p /enable framecut.exe /full` writes.
            $ownHeap = Set-OwnKey $HeapKey @{ GlobalFlag = '0x02000000'; PageHeapFlags = '0x3' } 'page heap'
            if (-not $ownHeap) { $PageHeap = 0; $heap = $false }
        }
        $cold = $n % 2 -eq 1
        $folder = Join-Path $Data $(if ($cold) { "cold-$n" } else { 'warm' })
        New-Item -ItemType Directory -Force $folder | Out-Null
        $env:FRAMECUT_DATA_DIR = $folder
        $r = Start-Once $folder $(if ($heap) { $PageHeapStartLimit } else { $StartLimit })
        [void]$codes.Add((Format-Code $r.Code))
        if ($r.Heap) { $heapRuns++ }
        $notes = @($(if ($cold) { 'cold' } else { 'warm' }))
        if ($r.Heap) { $notes += 'page heap' } elseif ($heap -and $null -ne $r.Shown) { $notes += 'page heap asked for, not on' }
        Write-Line ("{0}  launch {1,3}  exit {2}  first frame {3}  closed {4}  ({5})" -f $(if ($r.Problem) { 'FAIL' } else { 'ok  ' }), $n, (Format-Code $r.Code), (Format-Seconds $r.Shown), (Format-Seconds $r.Total), ($notes -join ', '))
        if ($r.Problem) {
            [void]$problems.Add("launch ${n}: $($r.Problem)")
            Write-Line "      $($r.Problem)"
            foreach ($line in ((Get-Session $folder) -split "`r?`n" | Select-Object -Last 30)) { Write-Line "      log: $line" }
            $logs = Join-Path $folder 'Logs'
            if (Test-Path $logs) { Copy-Item $logs (Join-Path $Out "logs-launch-$n") -Recurse -Force }
        }
        if ($cold) { Remove-Item $folder -Recurse -Force -ErrorAction SilentlyContinue }
    }
    if ($heapRuns -lt $PageHeap) { Write-Note "only $heapRuns of $PageHeap launches ran under page heap" }

    # Windows writes the events and dumps of a crash in its own time.
    Start-Sleep -Seconds 5
    $sources = 'Application Error', 'Windows Error Reporting', 'Application Hang'
    $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Id = 1000, 1001, 1002; StartTime = $start } -ErrorAction SilentlyContinue |
        Where-Object { $_.ProviderName -in $sources -and $_.Message -match 'framecut\.exe' })
    foreach ($e in $events) {
        [void]$problems.Add("Windows reported: $($e.ProviderName) $($e.Id) at $($e.TimeCreated.ToString('s'))")
        Write-Line "      $($e.Message -replace '\s+', ' ')"
    }
    $written = @(foreach ($d in $Dumps, $UserDumps) {
        if (Test-Path $d) { Get-ChildItem $d -File -Filter 'framecut.exe*.dmp' | Where-Object { $_.LastWriteTime -ge $start } }
    })
    foreach ($d in $written) { [void]$problems.Add("a crash dump was written: $($d.FullName)") }
} catch {
    [void]$problems.Add("the stress run stopped: $($_.Exception.Message)")
} finally {
    Restore-Setting 'page heap' {
        if (-not $hadHeapKey -and (Test-Path $HeapKey)) { Remove-Item $HeapKey -Recurse -Force }
    }
    Restore-Setting 'the crash dump settings' {
        if (-not $hadWerKey -and (Test-Path $WerKey)) { Remove-Item $WerKey -Recurse -Force }
        # It is for every program: gone again if this run made it and nobody else uses it.
        if (-not $hadDumpsKey -and (Test-Path $DumpsKey) -and -not (Test-Path "$DumpsKey\*")) { Remove-Item $DumpsKey -Force }
    }
    Restore-Setting "Framecut's own crash dump setting" {
        if ($hadUserDumpKey -and -not (Test-Path $UserDumpKey)) { New-Item -Path $UserDumpKey -Force | Out-Null }
    }
    Restore-Setting "Windows' crash dialogs" {
        if ($ownNoUi) {
            if ($null -eq $savedNoUi) { Remove-ItemProperty $UserWerKey -Name DontShowUI }
            else { Set-ItemProperty $UserWerKey -Name DontShowUI -Value $savedNoUi -Type DWord }
        }
    }
    $env:FRAMECUT_DATA_DIR = $savedDataDir
}
$tally = ($codes | Group-Object | ForEach-Object { "$($_.Name) x $($_.Count)" }) -join ', '
Write-Line "Exit codes of $($codes.Count) launches ($heapRuns under page heap): $tally"
foreach ($p in $problems) { Write-Line "FAIL  $p" }
if ($problems.Count -eq 0 -and $codes.Count -gt 0) {
    Write-Line "PASS  $($codes.Count) of $Launches launches made; each showed its first frame and closed cleanly"
    exit 0
}
exit 1
