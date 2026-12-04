#Requires -Version 5.1
<#
.SYNOPSIS
  Optional external FFmpeg setup for explicit reference benchmarks.
  Production FVid media/player/CUDA builds do not require this script.
#>
param(
    [string]$Prefix = "C:\ffmpeg-shared",
    [string]$Url = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-n9.0-latest-win64-gpl-shared-9.0.zip",
    [string]$ExpectedSha256 = ""
)

$ErrorActionPreference = "Stop"

$resolvedPrefix = [System.IO.Path]::GetFullPath($Prefix)
$rootDrive = [System.IO.Path]::GetPathRoot($resolvedPrefix)
if ([string]::IsNullOrWhiteSpace($resolvedPrefix) -or $resolvedPrefix -eq $rootDrive -or $resolvedPrefix -ieq $env:SystemRoot -or $resolvedPrefix -ieq $env:ProgramFiles) {
    throw "Refusing unsafe Prefix '$Prefix' ($resolvedPrefix)"
}

Write-Host "Downloading $Url ..."
$zip = Join-Path $env:TEMP ("ffmpeg-win64-gpl-shared-" + [System.Diagnostics.Process]::GetCurrentProcess().Id + ".zip")
Invoke-WebRequest -Uri $Url -OutFile $zip -UseBasicParsing
if ($ExpectedSha256 -ne "") {
    $actualSha = (Get-FileHash -Path $zip -Algorithm SHA256).Hash
    if ($actualSha -ine $ExpectedSha256) {
        Remove-Item -Force $zip -ErrorAction SilentlyContinue
        throw "SHA-256 mismatch for ${Url}: expected $ExpectedSha256, got $actualSha"
    }
}

$extract = Join-Path $env:TEMP ("ffmpeg-win64-extract-" + [System.Diagnostics.Process]::GetCurrentProcess().Id)
if (Test-Path $extract) { Remove-Item -Recurse -Force $extract }
Expand-Archive -Path $zip -DestinationPath $extract -Force

$root = Get-ChildItem $extract -Directory | Select-Object -First 1
if (-not $root) { throw "Unexpected archive layout" }
if (Test-Path $resolvedPrefix) { Remove-Item -Recurse -Force $resolvedPrefix }
New-Item -ItemType Directory -Path $resolvedPrefix | Out-Null
Copy-Item -Recurse -Force (Join-Path $root.FullName "*") $resolvedPrefix

foreach ($need in @("lib\avutil.lib", "bin\ffmpeg.exe", "bin\ffprobe.exe")) {
    $path = Join-Path $Prefix $need
    if (-not (Test-Path $path)) { throw "Missing expected path after extract: $path" }
}

$env:FVID_FFMPEG_PREFIX = $Prefix
$env:PATH = "$(Join-Path $Prefix 'bin');$env:PATH"

Write-Host "FVID_FFMPEG_PREFIX=$Prefix"
Write-Host "Reference benchmark PATH includes FFmpeg bin. Production FVid does not need these settings."
Write-Host "Optional benchmark settings:"
Write-Host "  [Environment]::SetEnvironmentVariable('FVID_FFMPEG_PREFIX','$Prefix','User')"
Write-Host "  # and append $Prefix\bin to User PATH"
