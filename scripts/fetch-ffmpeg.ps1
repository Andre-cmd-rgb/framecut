# Downloads the pinned prebuilt LGPL FFmpeg build into third_party/ffmpeg and checks its SHA-256.
# Usage: powershell -ExecutionPolicy Bypass -File scripts/fetch-ffmpeg.ps1 [-Force]
#
# What is pinned is in third_party/ffmpeg.pin, and only there (third_party/README.md says how to
# move it). scripts/fetch-ffmpeg.sh is the Linux twin. Both try FFMPEG_URL, then FFMPEG_MIRROR
# (FFmpeg-Builds deletes daily builds after 14 days); whatever they get must match the pinned
# checksum. third_party/ffmpeg.zip (gitignored) stays as the local copy and is used instead of a
# download when it matches.

param([switch]$Force)
$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 draws a progress bar per block, which makes downloads many times slower.
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Root = Split-Path -Parent $PSScriptRoot
$ThirdParty = Join-Path $Root 'third_party'
$PinFile = Join-Path $ThirdParty 'ffmpeg.pin'
$Pin = @{}
foreach ($line in Get-Content $PinFile) {
    if ($line -match '^(FFMPEG_[A-Z0-9_]+)=(.+)$') { $Pin[$Matches[1]] = $Matches[2].Trim() }
}
foreach ($key in 'FFMPEG_VERSION', 'FFMPEG_BUILD', 'FFMPEG_URL', 'FFMPEG_MIRROR', 'FFMPEG_WIN64_FILE', 'FFMPEG_WIN64_SHA256') {
    if (-not $Pin[$key]) { throw "$PinFile has no $key" }
}
$Sha256 = $Pin['FFMPEG_WIN64_SHA256']
$Zip = Join-Path $ThirdParty 'ffmpeg.zip'
$Dest = Join-Path $ThirdParty 'ffmpeg'
# Which build is unpacked there: a moved pin replaces an older one instead of keeping it.
$Stamp = Join-Path $Dest 'framecut-pin.txt'

function Get-Sha256([string]$path) { return (Get-FileHash $path -Algorithm SHA256).Hash.ToLower() }

if (-not $Force -and (Test-Path (Join-Path $Dest 'include\libavcodec\avcodec.h')) -and
    (Test-Path $Stamp) -and (Get-Content $Stamp -Raw).Trim() -eq $Sha256) {
    Write-Host "FFmpeg $($Pin['FFMPEG_VERSION']) is already in $Dest (use -Force to replace)."
    exit 0
}

if (-not (Test-Path $Zip) -or (Get-Sha256 $Zip) -ne $Sha256) {
    $part = "$Zip.part"
    $tried = @()
    $got = $false
    foreach ($base in $Pin['FFMPEG_URL'], $Pin['FFMPEG_MIRROR']) {
        $url = "$base/$($Pin['FFMPEG_WIN64_FILE'])"
        for ($attempt = 1; $attempt -le 3 -and -not $got; $attempt++) {
            Write-Host "Downloading $url"
            if (Test-Path $part) { Remove-Item $part -Force }
            try {
                Invoke-WebRequest -Uri $url -OutFile $part -UseBasicParsing
            } catch {
                $response = $_.Exception.Response
                $status = if ($response) { [int]$response.StatusCode } else { 0 }
                # Gone or refused stays that way; anything else may be a passing network problem.
                if ($attempt -lt 3 -and ($status -eq 0 -or $status -ge 500 -or $status -eq 429)) {
                    Start-Sleep -Seconds (5 * $attempt)
                    continue
                }
                $tried += "  ${url}: $(if ($status) { "HTTP $status" } else { $_.Exception.Message })"
                break
            }
            $actual = Get-Sha256 $part
            if ($actual -eq $Sha256) { $got = $true } else { $tried += "  ${url}: not the pinned file (SHA-256 $actual)" }
            break
        }
        if ($got) { break }
    }
    if (-not $got) {
        if (Test-Path $part) { Remove-Item $part -Force }
        if ($env:GITHUB_ACTIONS) {
            Write-Host "::error file=third_party/ffmpeg.pin::The pinned FFmpeg build can't be downloaded; the log says what to do."
        }
        Write-Host "Can't get the pinned FFmpeg build ($($Pin['FFMPEG_BUILD'])):"
        $tried | ForEach-Object { Write-Host $_ }
        Write-Host ''
        Write-Host "It must be the file with SHA-256 $Sha256."
        Write-Host 'HTTP 404 means FFmpeg-Builds deleted it: daily builds go after 14 days. Then either'
        Write-Host '  - put a copy that still exists (it may be third_party\ffmpeg.zip in another checkout) there'
        Write-Host '    as third_party\ffmpeg.zip, or on the mirror: README "Keeping the pinned build available", or'
        Write-Host '  - move the pin to a build that is kept: README "Moving the pin".'
        Write-Host 'README is third_party/README.md. Anything else is the network: try again.'
        throw 'no pinned FFmpeg build'
    }
    Move-Item $part $Zip -Force
}

$Tmp = Join-Path $ThirdParty '_extract'
if (Test-Path $Tmp) { Remove-Item -Recurse -Force $Tmp }
Expand-Archive -Path $Zip -DestinationPath $Tmp
if (Test-Path $Dest) { Remove-Item -Recurse -Force $Dest }
Move-Item (Get-ChildItem $Tmp | Select-Object -First 1).FullName $Dest
Remove-Item -Recurse -Force $Tmp
Set-Content -Path $Stamp -Value $Sha256 -Encoding ASCII
Write-Host "FFmpeg $($Pin['FFMPEG_VERSION']) is ready in $Dest"
