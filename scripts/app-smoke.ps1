# Smoke test of an installed Framecut: starts it like a user does, and checks from outside that
# it really runs. Each run must
#   - start through the launcher, which reports "started",
#   - say in its log which graphics adapter its viewer uses, and open a window that shows
#     something, with a project the picture of its movie (a screenshot is saved),
#   - load its FFmpeg DLLs from the installation's app\ folder and nowhere else,
#   - start no ffmpeg.exe, ffprobe.exe or ffplay.exe,
#   - close when its window is closed, with exit code 0, a log that ends "ended cleanly", no
#     errors from Framecut in it and no crash marker left.
# The runs: a plain start; with -Association a double click on a project (a movie and the project
# in a folder with accented and Chinese names, then a path just short of Windows' 260
# characters); and a project with a path beyond 260 characters given to Framecut.exe.
#
# scripts/installer-test.ps1 -LaunchApp calls this. On its own, for an installed or unzipped
# Framecut (it opens windows: run it through scripts/screen.sh):
#   powershell -ExecutionPolicy Bypass -File scripts/app-smoke.ps1 -Dir <installation> `
#       -Materials <dist\test-tools> -Work <scratch folder>
#
# The app keeps its settings and logs in <Work>\smoke-data (FRAMECUT_DATA_DIR), so the user's own
# are left alone. -RealData uses the real folders: only on a machine that is thrown away.
# Exits 0 when every check passed.
param(
    [Parameter(Mandatory = $true)] [string]$Dir,
    # smoke.mp4 (made by scripts/package.ps1) and app-smoke-project.json.
    [Parameter(Mandatory = $true)] [string]$Materials,
    [Parameter(Mandatory = $true)] [string]$Work,
    # Screenshots and a copy of the app's logs; default <Work>\smoke-shots.
    [string]$Shots,
    [string]$Log,
    [switch]$RealData,
    [switch]$Association
)
$ErrorActionPreference = 'Stop'
$Dir = [System.IO.Path]::GetFullPath($Dir)
$Work = [System.IO.Path]::GetFullPath($Work)
if (-not $Shots) { $Shots = Join-Path $Work 'smoke-shots' }
if (-not $Log) { $Log = Join-Path $Work 'app-smoke.log' }
New-Item -ItemType Directory -Force $Work, $Shots | Out-Null
$Launcher = Join-Path $Dir 'Framecut.exe'
$AppExe = Join-Path $Dir 'app\framecut.exe'
$Report = Join-Path $Work 'smoke-launcher.txt'

$savedDataDir = $env:FRAMECUT_DATA_DIR
if ($RealData) {
    $env:FRAMECUT_DATA_DIR = $null
    $Logs = Join-Path $env:LOCALAPPDATA 'Framecut\Logs'
} else {
    $env:FRAMECUT_DATA_DIR = Join-Path $Work 'smoke-data'
    $Logs = Join-Path $env:FRAMECUT_DATA_DIR 'Logs'
}

Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class FramecutSmoke {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int t, uint flags);
}
"@
[void][FramecutSmoke]::SetProcessDPIAware()

$script:failed = 0
$script:passed = 0
function Write-Line([string]$text) {
    Write-Host $text
    Add-Content -Path $Log -Value $text -Encoding UTF8
}
function Assert([bool]$condition, [string]$message) { if (-not $condition) { throw $message } }

function Get-App { return Get-Process -Name framecut -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $AppExe } | Select-Object -First 1 }

# The newest session in the app's log: @{ Id; Text }, or $null. The app keeps the file open.
function Get-Session {
    $path = Join-Path $Logs 'framecut.log'
    if (-not (Test-Path $path)) { return $null }
    $stream = [System.IO.File]::Open($path, 'Open', 'Read', 'ReadWrite, Delete')
    try {
        $reader = New-Object System.IO.StreamReader $stream, ([System.Text.Encoding]::UTF8)
        $text = $reader.ReadToEnd()
    } finally {
        $stream.Dispose()
    }
    $at = $text.LastIndexOf('==== Framecut ', [System.StringComparison]::Ordinal)
    if ($at -lt 0) { return $null }
    $text = $text.Substring($at)
    if ($text -match 'session (\d+-\d+(-\d+)?) ') { return @{ Id = $Matches[1]; Text = $text } }
    return $null
}

# Programs named like FFmpeg's, started by Framecut. Windows reports every process start to
# administrators; without that, look at the running processes every quarter second, which may
# miss a very short one.
$Forbidden = 'ffmpeg.exe', 'ffprobe.exe', 'ffplay.exe'
$TraceId = 'FramecutSmokeProcesses'
$script:children = @()
$script:traced = $false
function Watch-Processes {
    try {
        $where = ($Forbidden | ForEach-Object { "ProcessName = '$_'" }) -join ' OR '
        Register-CimIndicationEvent -Query "SELECT * FROM Win32_ProcessStartTrace WHERE $where" -SourceIdentifier $TraceId | Out-Null
        # Prove that it works: a harmless program under one of the names must be reported.
        $probe = Join-Path $Work 'ffprobe.exe'
        Copy-Item (Join-Path $env:SystemRoot 'System32\whoami.exe') $probe -Force
        $null = Start-Process -FilePath $probe -WindowStyle Hidden -Wait -PassThru
        $deadline = (Get-Date).AddSeconds(15)
        while (-not $script:traced -and (Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 250
            $script:traced = @(Get-Event -SourceIdentifier $TraceId -ErrorAction SilentlyContinue).Count -gt 0
        }
        Remove-Item $probe -Force -ErrorAction SilentlyContinue
    } catch {
        Write-Line "NOTE  no process start events: $($_.Exception.Message)"
    }
    Get-Event -SourceIdentifier $TraceId -ErrorAction SilentlyContinue | Remove-Event
    Write-Line "      watching for ffmpeg.exe, ffprobe.exe and ffplay.exe by $(if ($script:traced) { 'process start events' } else { 'polling' })"
}
function Update-Children([int[]]$parents) {
    if ($script:traced) {
        foreach ($e in @(Get-Event -SourceIdentifier $TraceId -ErrorAction SilentlyContinue)) {
            $started = $e.SourceEventArgs.NewEvent
            if ($started.ParentProcessID -in $parents) { $script:children += $started.ProcessName }
            Remove-Event -EventIdentifier $e.EventIdentifier
        }
    } else {
        $running = Get-CimInstance Win32_Process -Filter (($Forbidden | ForEach-Object { "Name = '$_'" }) -join ' OR ')
        $script:children += @($running | Where-Object { $_.ParentProcessId -in $parents } | ForEach-Object { $_.Name })
    }
}

# Saves a picture of the screen. With a window, returns how many different colors a grid of
# points in it shows, and the share of strongly colored points.
function Save-Shot([string]$name, [IntPtr]$window = [IntPtr]::Zero) {
    $screen = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bitmap = New-Object System.Drawing.Bitmap $screen.Width, $screen.Height
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    try {
        $graphics.CopyFromScreen($screen.Left, $screen.Top, 0, 0, $bitmap.Size)
        $bitmap.Save((Join-Path $Shots "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
        if ($window -eq [IntPtr]::Zero) { return }
        $r = New-Object FramecutSmoke+RECT
        if (-not [FramecutSmoke]::GetWindowRect($window, [ref]$r)) { throw 'the window is gone' }
        $left = [Math]::Max($r.L - $screen.Left, 0)
        $top = [Math]::Max($r.T - $screen.Top, 0)
        $width = [Math]::Min($r.R - $screen.Left, $screen.Width) - $left
        $height = [Math]::Min($r.B - $screen.Top, $screen.Height) - $top
        Assert ($width -gt 100 -and $height -gt 100) "only $width x $height pixels of the window are on the screen"
        $colors = @{}
        $vivid = 0
        for ($y = 0; $y -lt 48; $y++) {
            for ($x = 0; $x -lt 48; $x++) {
                $c = $bitmap.GetPixel($left + [int](($x + 0.5) * $width / 48), $top + [int](($y + 0.5) * $height / 48))
                $colors[$c.ToArgb()] = $true
                $range = [Math]::Max($c.R, [Math]::Max($c.G, $c.B)) - [Math]::Min($c.R, [Math]::Min($c.G, $c.B))
                if ($range -gt 150) { $vivid++ }
            }
        }
        return @{ Colors = $colors.Count; Vivid = [Math]::Round(100 * $vivid / (48 * 48), 1); Size = "$width x $height" }
    } finally {
        $graphics.Dispose()
        $bitmap.Dispose()
    }
}

# One run, from start to a clean exit. $document is the project to open ('' for none), given to
# the launcher or, with -ByAssociation, opened the way Explorer opens it.
function Test-Run([string]$name, [string]$shot, [string]$document = '', [switch]$ByAssociation) {
    $app = $null
    $launched = $null
    try {
        Assert ($null -eq (Get-App)) 'Framecut is already running'
        $before = Get-Session
        $script:children = @()
        Remove-Item $Report -ErrorAction SilentlyContinue
        # Problems go into the report file instead of a dialog nobody answers.
        $env:FRAMECUT_LAUNCHER_REPORT = $Report
        try {
            $launched = if ($ByAssociation) {
                Start-Process -FilePath $document -WorkingDirectory $Work -PassThru
            } elseif ($document) {
                Start-Process -FilePath $Launcher -ArgumentList "`"$document`"" -WorkingDirectory $Work -PassThru
            } else {
                Start-Process -FilePath $Launcher -WorkingDirectory $Work -PassThru
            }
        } finally {
            $env:FRAMECUT_LAUNCHER_REPORT = $null
        }
        if ($launched) { $null = $launched.Handle }  # keeps the exit code readable

        $deadline = (Get-Date).AddSeconds(30)
        while (-not $app) {
            $app = Get-App
            if (-not $app) {
                Assert ((Get-Date) -lt $deadline) "the app did not start in 30 s; the launcher reported: $(Get-Content $Report -Raw -ErrorAction SilentlyContinue)"
                Start-Sleep -Milliseconds 100
            }
        }
        $null = $app.Handle
        $parents = @($app.Id)
        if ($launched) { $parents += $launched.Id }

        # Up: a new session in the log that names the graphics adapter, a window, the project.
        $opened = "opened $document ("
        $session = $null
        $missing = 'anything in its log'
        $deadline = (Get-Date).AddSeconds(60)
        while ($missing) {
            $session = Get-Session
            $app.Refresh()
            $missing = if (-not $session -or ($before -and $session.Id -eq $before.Id)) { 'a new session in its log' }
            elseif ($session.Text -notmatch 'session: gpu: (.+)') { 'its graphics adapter in the log' }
            elseif ($app.MainWindowHandle -eq [IntPtr]::Zero) { 'a window' }
            elseif ($document -and -not $session.Text.Contains($opened)) { "'$opened' in the log" }
            if ($missing) {
                if ($app.HasExited) { throw "the app ended (exit code $($app.ExitCode)) while waiting for $missing" }
                Assert ((Get-Date) -lt $deadline) "no $missing after 60 s"
                Update-Children $parents
                Start-Sleep -Milliseconds 250
            }
        }
        $null = $session.Text -match 'session: gpu: (.+)'
        $adapter = $Matches[1].Trim()
        Write-Line "      graphics adapter: $adapter"
        Assert ($adapter -notmatch '^none') 'the viewer has no graphics adapter (the log says why)'

        # Above everything else: Windows may refuse the foreground to a window nobody clicked, and
        # another one (a runner's console) would be in the picture. -1 is HWND_TOPMOST, 0x4003 keeps
        # position and size and does not wait for the app, which may hang.
        [void][FramecutSmoke]::SetWindowPos($app.MainWindowHandle, [IntPtr](-1), 0, 0, 0, 0, 0x4003)
        [void][FramecutSmoke]::SetForegroundWindow($app.MainWindowHandle)
        # Let it probe, decode and draw, and the launcher finish watching the start.
        $deadline = (Get-Date).AddSeconds(8)
        while ((Get-Date) -lt $deadline) { Update-Children $parents; Start-Sleep -Milliseconds 250 }
        if ($launched) {
            Assert ($launched.WaitForExit(20000)) 'the launcher kept running'
            Assert ($launched.ExitCode -eq 0) "the launcher's exit code is $($launched.ExitCode)"
        }
        $said = "$(Get-Content $Report -Raw -Encoding UTF8 -ErrorAction SilentlyContinue)".Trim()
        Assert ($said -match '^started') "the launcher reported: $said"
        $app.Refresh()
        Assert (-not $app.HasExited) 'the app ended by itself'
        Assert $app.Responding 'the window does not respond'

        $ffmpeg = @($app.Modules | Where-Object { $_.ModuleName -match '^(av|sw|postproc)[a-z]*-\d+\.dll$' })
        $outside = @($ffmpeg | Where-Object { (Split-Path -Parent $_.FileName) -ne (Join-Path $Dir 'app') } | ForEach-Object { $_.FileName })
        Assert ($outside.Count -eq 0) "FFmpeg loaded from elsewhere: $($outside -join ', ')"
        $shipped = @(Get-ChildItem (Join-Path $Dir 'app') -Filter '*.dll' | ForEach-Object { $_.Name })
        $absent = @($shipped | Where-Object { $_ -notin $ffmpeg.ModuleName })
        Assert ($shipped.Count -gt 0 -and $absent.Count -eq 0) "shipped but not loaded: $($absent -join ', ')"

        # An empty window shows its background, a border and a title; Framecut's shows over 60
        # colors. The movie is a test pattern of strong colors that fills the viewer (about 30 %);
        # without its picture only thumbnails and a button have some (about 1 %). Without a
        # graphics card the first picture may take a while.
        $deadline = (Get-Date).AddSeconds(30)
        while ($true) {
            $seen = Save-Shot $shot $app.MainWindowHandle
            if ($seen.Colors -ge 12 -and (-not $document -or $seen.Vivid -ge 4)) { break }
            if ((Get-Date) -ge $deadline) { break }
            Update-Children $parents
            Start-Sleep -Seconds 1
        }
        Write-Line "      window $($seen.Size): $($seen.Colors) colors in the sample, $($seen.Vivid)% vivid ($shot.png)"
        Assert ($seen.Colors -ge 12) 'the window looks empty'
        if ($document) { Assert ($seen.Vivid -ge 4) "the viewer doesn't show the movie's picture" }

        Assert ($app.CloseMainWindow()) 'the window took no close request'
        Assert ($app.WaitForExit(30000)) 'the app did not close in 30 s (a question on the screen?)'
        Assert ($app.ExitCode -eq 0) "the app's exit code is $($app.ExitCode)"
        if ($script:traced) { Start-Sleep -Seconds 2 }  # the last events may still be on their way
        Update-Children $parents
        Assert ($script:children.Count -eq 0) "Framecut started $(($script:children | Select-Object -Unique) -join ', ')"

        $session = Get-Session
        Assert ($session.Text -match 'ended cleanly') 'the log does not end cleanly'
        Assert ($session.Text -notmatch 'session: gpu: none') 'the viewer lost its graphics adapter (the log says why)'
        Assert ($session.Text -notmatch 'without a clean exit|panicked') 'the log reports a crashed session'
        $markers = @(Get-ChildItem (Join-Path $Logs 'sessions') -File -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in '.running', '.crashed', '.panic' } | ForEach-Object { $_.Name })
        Assert ($markers.Count -eq 0) "crash markers left: $($markers -join ', ')"
        $lines = $session.Text -split "`r?`n"
        foreach ($line in $lines) { if ($line -cmatch '^\S+ (WARN|ERROR) ') { Write-Line "      log: $line" } }
        $errors = @($lines | Where-Object { $_ -cmatch '^\S+ ERROR +\[[^\]]*\] (framecut|fc_)' })
        Assert ($errors.Count -eq 0) "$($errors.Count) error(s) from Framecut in the log"
        $script:passed++
        Write-Line "PASS  $name"
    } catch {
        $script:failed++
        Write-Line "FAIL  $name -- $($_.Exception.Message)"
        try { $null = Save-Shot "$shot-failed" } catch { Write-Line "      no screenshot: $($_.Exception.Message)" }
        $session = Get-Session
        if ($session) { ($session.Text -split "`r?`n" | Select-Object -Last 40) | ForEach-Object { Write-Line "      log: $_" } }
    } finally {
        # Only what this run started.
        foreach ($p in $app, $launched) {
            if ($p -and -not $p.HasExited) { try { $p.Kill(); [void]$p.WaitForExit(10000) } catch { Write-Line "      $($_.Exception.Message)" } }
        }
    }
}

$Unicode = Join-Path $Work "T$([char]0xEB)st $([char]0x6D4B)$([char]0x8BD5)"
$Near = Join-Path $Work 'near'
$Long = Join-Path $Work 'beyond'
$Empty = Join-Path $Work 'empty'
try {
    foreach ($f in $Launcher, $AppExe, (Join-Path $Materials 'smoke.mp4'), (Join-Path $Materials 'app-smoke-project.json')) {
        if (-not (Test-Path $f)) { Write-Line "FAIL  missing $f"; exit 1 }
    }
    Watch-Processes

    # The movie and a project that uses it.
    New-Item -ItemType Directory -Force $Unicode, $Empty | Out-Null
    $movie = Join-Path $Unicode "f$([char]0xEF)lm.mp4"
    Copy-Item (Join-Path $Materials 'smoke.mp4') $movie -Force
    $template = [System.IO.File]::ReadAllText((Join-Path $Materials 'app-smoke-project.json'))
    $json = $template.Replace('@MOVIE@', $movie.Replace('\', '\\'))
    $project = Join-Path $Unicode "pr$([char]0xF6)jekt $([char]0x6D4B).framecut"
    [System.IO.File]::WriteAllText($project, $json)

    Test-Run 'a plain start' 'start'
    if ($Association) {
        Test-Run 'a double-clicked project with accented and Chinese names' 'association' $project -ByAssociation
        # 250 characters: Explorer can't open longer ones.
        $folder = Join-Path $Near ('n' * (250 - $Near.Length - '\\smoke.framecut'.Length))
        New-Item -ItemType Directory -Force $folder | Out-Null
        [System.IO.File]::WriteAllText((Join-Path $folder 'smoke.framecut'), $json)
        Test-Run 'a double-clicked project with a path of 250 characters' 'association-long' (Join-Path $folder 'smoke.framecut') -ByAssociation
    } else {
        Test-Run 'a project with accented and Chinese names, given to Framecut.exe' 'argument' $project
    }

    # Windows PowerShell 5.1 can't make paths beyond 260 characters; robocopy can (exit codes
    # below 8 are successes).
    $folder = $Long
    while ($folder.Length -lt 300) { $folder = Join-Path $folder ('b' * 60) }
    $name = Split-Path -Leaf $project
    robocopy $Unicode $folder $name /R:1 /W:1 /NJH /NJS /NDL /NFL /NP | Out-Null
    Assert ($LASTEXITCODE -lt 8) "robocopy: $LASTEXITCODE"
    Test-Run "a project with a path of $((Join-Path $folder $name).Length) characters" 'beyond-260' (Join-Path $folder $name)
} catch {
    $script:failed++
    Write-Line "FAIL  the smoke test stopped -- $($_.Exception.Message)"
} finally {
    Unregister-Event -SourceIdentifier $TraceId -ErrorAction SilentlyContinue
    if (Test-Path $Logs) { Copy-Item $Logs (Join-Path $Shots 'app-logs') -Recurse -Force -ErrorAction SilentlyContinue }
    if (Test-Path $Long) { robocopy $Empty $Long /MIR /R:1 /W:1 /NJH /NJS /NDL /NFL /NP | Out-Null }
    foreach ($d in $Unicode, $Near, $Long, $Empty) {
        if (Test-Path $d) { Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue }
    }
    $env:FRAMECUT_DATA_DIR = $savedDataDir
}
Write-Line "Smoke test: $($script:passed) passed, $($script:failed) failed; screenshots and logs in $Shots"
if ($script:failed -eq 0 -and $script:passed -gt 0) { exit 0 } else { exit 1 }
