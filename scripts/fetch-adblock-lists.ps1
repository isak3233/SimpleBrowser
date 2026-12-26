<#
.SYNOPSIS
    Downloads EasyList, EasyPrivacy, and Frellwit's Swedish Filter into
    third_party/adblock/lists/ (gitignored) for the adblock-rust prototype.
#>
[CmdletBinding()]
param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$listsDir = Join-Path $repoRoot "third_party\adblock\lists"
New-Item -ItemType Directory -Force -Path $listsDir | Out-Null

$lists = @(
    @{ Name = "easylist.txt"; Url = "https://easylist.to/easylist/easylist.txt" },
    @{ Name = "easyprivacy.txt"; Url = "https://easylist.to/easylist/easyprivacy.txt" },
    @{ Name = "frellwit-swedish.txt"; Url = "https://raw.githubusercontent.com/lassekongo83/Frellwits-filter-lists/master/Frellwits-Swedish-Filter.txt" }
)

foreach ($item in $lists) {
    $dest = Join-Path $listsDir $item.Name
    if ((Test-Path $dest) -and -not $Force) {
        $len = (Get-Item $dest).Length
        Write-Host "$($item.Name) already exists ($len bytes, use -Force to re-download)."
        continue
    }
    Write-Host "Downloading $($item.Name) from $($item.Url)..."
    Invoke-WebRequest -Uri $item.Url -OutFile $dest -TimeoutSec 30 -UseBasicParsing -Headers @{ "User-Agent" = "SimpleBrowser-fetch-adblock-lists" }
    $len = (Get-Item $dest).Length
    $hash = (Get-FileHash -Path $dest -Algorithm SHA256).Hash
    Write-Host "Saved $($item.Name) ($len bytes, SHA256=$hash)"
}
