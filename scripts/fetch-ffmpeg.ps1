# Downloads the pinned prebuilt LGPL FFmpeg build into third_party/ffmpeg and checks its SHA-256.
# Usage: powershell -ExecutionPolicy Bypass -File scripts/fetch-ffmpeg.ps1 [-Force]
#
# The pin lives here and in third_party/README.md. To update it, change all three values,
# run this script, run `cargo test`, and record the change in third_party/README.md.
# Autobuild URLs are pruned after a while; keep third_party/ffmpeg.zip (gitignored) as the local copy.

param([switch]$Force)
$ErrorActionPreference = 'Stop'

$Url = 'https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-12-17-12-44/ffmpeg-n9.1-54-gc04ebf51dc-win64-lgpl-shared-9.1.zip'
$Sha256 = 'fa251a7ea45e3055748c08bd35d783633b1b95eaffc27956e8e59b236b3311c5'

$Root = Split-Path -Parent $PSScriptRoot
$ThirdParty = Join-Path $Root 'third_party'
$Zip = Join-Path $ThirdParty 'ffmpeg.zip'
$Dest = Join-Path $ThirdParty 'ffmpeg'

if ((Test-Path (Join-Path $Dest 'include\libavcodec\avcodec.h')) -and -not $Force) {
    Write-Host "FFmpeg already present in $Dest (use -Force to replace)."
    exit 0
}

New-Item -ItemType Directory -Force $ThirdParty | Out-Null
if (-not (Test-Path $Zip) -or ((Get-FileHash $Zip -Algorithm SHA256).Hash.ToLower() -ne $Sha256)) {
    Write-Host "Downloading $Url"
    Invoke-WebRequest -Uri $Url -OutFile $Zip -UseBasicParsing
}
$Actual = (Get-FileHash $Zip -Algorithm SHA256).Hash.ToLower()
if ($Actual -ne $Sha256) {
    Remove-Item $Zip -Force
    throw "Checksum mismatch: expected $Sha256, got $Actual"
}

$Tmp = Join-Path $ThirdParty '_extract'
if (Test-Path $Tmp) { Remove-Item -Recurse -Force $Tmp }
Expand-Archive -Path $Zip -DestinationPath $Tmp
if (Test-Path $Dest) { Remove-Item -Recurse -Force $Dest }
Move-Item (Get-ChildItem $Tmp | Select-Object -First 1).FullName $Dest
Remove-Item -Recurse -Force $Tmp
Write-Host "FFmpeg ready in $Dest"
