<#
.SYNOPSIS
    Downloads the latest libmpv-2.dll (x86_64) from shinchiro/mpv-winbuild-cmake
    and extracts it into third_party/mpv/.
#>
[CmdletBinding()]
param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$outDir = Join-Path $repoRoot "third_party\mpv"
$targetDll = Join-Path $outDir "libmpv-2.dll"

if ((Test-Path $targetDll) -and -not $Force) {
    Write-Host "libmpv-2.dll already exists at $targetDll (use -Force to re-download)."
    exit 0
}

New-Item -ItemType Directory -Force -Path $outDir | Out-Null

Write-Host "Fetching latest release info from shinchiro/mpv-winbuild-cmake..."
$release = Invoke-RestMethod `
    -Uri "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest" `
    -Headers @{ "User-Agent" = "SimpleBrowser-fetch-mpv" }

# Prefer standard x86_64 build (not -v3) for broad CPU compatibility; fall back to any mpv-dev-x86_64-*.7z
$asset = $release.assets | Where-Object { $_.name -match '^mpv-dev-x86_64-\d.*\.7z$' } | Select-Object -First 1
if (-not $asset) {
    $asset = $release.assets | Where-Object { $_.name -like 'mpv-dev-x86_64-*.7z' } | Select-Object -First 1
}
if (-not $asset) {
    throw "Could not find an mpv-dev-x86_64-*.7z asset in release $($release.tag_name)."
}

$archivePath = Join-Path $outDir $asset.name
$extractDir = Join-Path $outDir "_extract_tmp"

try {
    Write-Host "Downloading $($asset.name) ($([math]::Round($asset.size / 1MB, 1)) MB)..."
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $archivePath -Headers @{ "User-Agent" = "SimpleBrowser-fetch-mpv" }

    if (Test-Path $extractDir) {
        Remove-Item -Recurse -Force $extractDir
    }
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null

    Write-Host "Extracting archive..."
    $extracted = $false

    if (Get-Command tar -ErrorAction SilentlyContinue) {
        & tar -xf $archivePath -C $extractDir
        if ($LASTEXITCODE -eq 0) {
            $extracted = $true
        }
    }

    if (-not $extracted -and (Get-Command 7z -ErrorAction SilentlyContinue)) {
        & 7z x $archivePath "-o$extractDir" -y | Out-Null
        if ($LASTEXITCODE -eq 0) {
            $extracted = $true
        }
    }

    if (-not $extracted) {
        throw "Failed to extract $archivePath with tar or 7z."
    }

    $dll = Get-ChildItem -Path $extractDir -Filter "libmpv-2.dll" -Recurse | Select-Object -First 1
    if (-not $dll) {
        throw "libmpv-2.dll was not found inside $($asset.name)."
    }

    Copy-Item -Path $dll.FullName -Destination $targetDll -Force
    Write-Host "Installed libmpv-2.dll ($(([math]::Round((Get-Item $targetDll).Length / 1MB, 1))) MB) -> $targetDll"
}
finally {
    if (Test-Path $extractDir) {
        Remove-Item -Recurse -Force $extractDir -ErrorAction SilentlyContinue
    }
    if (Test-Path $archivePath) {
        Remove-Item -Force $archivePath -ErrorAction SilentlyContinue
    }
}
