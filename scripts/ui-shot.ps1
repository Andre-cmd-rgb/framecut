# Launches the app maximized, optionally sends keys, saves a screenshot of its window, then
# closes it (unless -KeepOpen). Run it only through scripts/screen.sh:
#   scripts/screen.sh powershell -NoProfile -ExecutionPolicy Bypass -File scripts/ui-shot.ps1 `
#       -Exe target/release/framecut.exe -AppArgs project.framecut -Keys " |sleep:2000" -Out shot.png
param(
    [string]$Exe,
    [string]$Out,
    [string[]]$AppArgs = @('--demo'),
    [int]$WaitMs = 5000,
    # Keys to send after WaitMs, separated by "|": SendKeys syntax (" " is Space, "{LEFT}",
    # "^z" is Ctrl+Z), or "sleep:<ms>". One string, so -File argument passing can't mangle it.
    [string]$Keys = '',
    [switch]$KeepOpen
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W {
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
}
"@
[W]::SetProcessDPIAware() | Out-Null
$root = Split-Path -Parent $PSScriptRoot
$env:PATH = "$root\third_party\ffmpeg\bin;$env:PATH"
$p = Start-Process -FilePath $Exe -ArgumentList $AppArgs -PassThru
$deadline = (Get-Date).AddSeconds(30)
while ($p.MainWindowHandle -eq 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200; $p.Refresh() }
$h = $p.MainWindowHandle
[W]::ShowWindow($h, 3) | Out-Null   # maximize
[W]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds $WaitMs
foreach ($k in ($Keys -split '\|' | Where-Object { $_ -ne '' })) {
    if ($k -like 'sleep:*') { Start-Sleep -Milliseconds ([int]$k.Substring(6)); continue }
    [System.Windows.Forms.SendKeys]::SendWait($k)
    Start-Sleep -Milliseconds 400
}
$r = New-Object W+RECT
[W]::GetWindowRect($h, [ref]$r) | Out-Null
$w = $r.R - $r.L; $hgt = $r.B - $r.T
$bmp = New-Object System.Drawing.Bitmap $w, $hgt
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.L, $r.T, 0, 0, $bmp.Size)
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
"window $w x $hgt saved to $Out"
if (-not $KeepOpen) { Stop-Process -Id $p.Id -Force }
