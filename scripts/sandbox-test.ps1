# Runs scripts/installer-test.ps1 on a clean, offline Windows in Windows Sandbox: installs to the
# default per-user folder, starts the app, checks the DLL diagnosis, repairs, updates and
# uninstalls, then copies the log back and closes the sandbox.
#
#   scripts/screen.sh powershell -ExecutionPolicy Bypass -File scripts/sandbox-test.ps1
#
# The sandbox opens a window, so run it through scripts/screen.sh. It needs the Windows Sandbox
# feature (Windows 10/11 Pro or Enterprise), which an administrator enables once, followed by a
# reboot:
#   Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM -All
# -Dist is package.ps1's dist folder (the default) or a downloaded package
# (scripts/remote.sh --artifact package). Output: target\sandbox\out\installer-test.log, and
# screenshots and the app's logs in target\sandbox\out\shots.
param(
    [string]$Dist = (Join-Path (Split-Path -Parent $PSScriptRoot) 'dist'),
    [int]$TimeoutMinutes = 20
)
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$Sandbox = Join-Path $env:SystemRoot 'System32\WindowsSandbox.exe'
if (-not (Test-Path $Sandbox)) {
    Write-Host 'Windows Sandbox is not enabled. An administrator enables it once (then reboot):'
    Write-Host '  Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM -All'
    exit 3
}

$Base = Join-Path $Root 'target\sandbox'
$In = Join-Path $Base 'in'
$Out = Join-Path $Base 'out'
foreach ($d in $In, $Out) {
    if (Test-Path $d) { Remove-Item -Recurse -Force $d }
    New-Item -ItemType Directory -Force $d | Out-Null
}
# The setup and the zips are enough: installer-test.ps1 unpacks the package and its tools.
New-Item -ItemType Directory -Force (Join-Path $In 'dist') | Out-Null
foreach ($name in 'Framecut-Setup-windows-x64.exe', 'Framecut-windows-x64.zip', 'test-tools.zip') {
    Copy-Item (Join-Path $Dist $name) (Join-Path $In 'dist')
}
Copy-Item (Join-Path $PSScriptRoot 'installer-test.ps1'), (Join-Path $PSScriptRoot 'app-smoke.ps1') $In

# Runs at logon inside the sandbox: the test, a marker, then shutdown (closes the window).
Set-Content -Path (Join-Path $In 'run.ps1') -Encoding UTF8 -Value @'
$log = 'C:\Test\out\installer-test.log'
try {
    & powershell -NoProfile -ExecutionPolicy Bypass -File C:\Test\in\installer-test.ps1 `
        -Dist C:\Test\in\dist -Work C:\Test\work -Log $log -Shots C:\Test\out\shots -LaunchApp -DefaultDir
    $code = $LASTEXITCODE
} catch {
    Add-Content $log "FAIL  the test script didn't run: $($_.Exception.Message)"
    $code = 1
}
Set-Content C:\Test\out\done.txt "$code"
shutdown.exe /s /t 5
'@

$wsb = Join-Path $Base 'framecut-test.wsb'
Set-Content -Path $wsb -Encoding UTF8 -Value @"
<Configuration>
  <Networking>Disable</Networking>
  <MappedFolders>
    <MappedFolder>
      <HostFolder>$In</HostFolder>
      <SandboxFolder>C:\Test\in</SandboxFolder>
      <ReadOnly>true</ReadOnly>
    </MappedFolder>
    <MappedFolder>
      <HostFolder>$Out</HostFolder>
      <SandboxFolder>C:\Test\out</SandboxFolder>
      <ReadOnly>false</ReadOnly>
    </MappedFolder>
  </MappedFolders>
  <LogonCommand>
    <Command>powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\Test\in\run.ps1</Command>
  </LogonCommand>
</Configuration>
"@

# Wait for the marker file (an event, not polling), then make sure the sandbox is closed.
$watcher = New-Object System.IO.FileSystemWatcher $Out, 'done.txt'
Start-Process -FilePath $Sandbox -ArgumentList "`"$wsb`""
$result = $watcher.WaitForChanged([System.IO.WatcherChangeTypes]::Created -bor [System.IO.WatcherChangeTypes]::Changed, $TimeoutMinutes * 60000)
$watcher.Dispose()
Start-Sleep -Seconds 15
Get-Process -Name 'WindowsSandbox*' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

$log = Join-Path $Out 'installer-test.log'
if (Test-Path $log) { Get-Content $log -Encoding UTF8 }
if ($result.TimedOut) { Write-Host "the sandbox didn't finish in $TimeoutMinutes minutes"; exit 1 }
$code = (Get-Content (Join-Path $Out 'done.txt') -Raw).Trim()
if ($code -eq '0') { exit 0 } else { exit 1 }
