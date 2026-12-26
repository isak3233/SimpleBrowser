# Builds SimpleBrowser-Setup.exe for the version in Cargo.toml. Only -Publish creates a release
# on GitHub, which installed browsers then update to.
#
#   scripts\release.ps1                                     build and show what would be done
#   scripts\release.ps1 -Publish -NotesFile notes.md        also publish
param(
    [switch]$Publish,
    [string]$NotesFile
)

$ErrorActionPreference = 'Stop'
$repo = 'isak3233/SimpleBrowser'
if ($NotesFile) {
    $NotesFile = (Resolve-Path -LiteralPath $NotesFile).Path
}

function Invoke-Git {
    $out = & git @args
    if ($LASTEXITCODE -ne 0) { throw "git $args misslyckades." }
    $out
}

function Assert-CleanTree {
    if (Invoke-Git status --porcelain) {
        throw 'Arbetsträdet är inte rent. Checka in eller ta bort ändringarna först.'
    }
}

Push-Location (Split-Path $PSScriptRoot -Parent)
try {
    Assert-CleanTree

    $toml = Get-Content -Raw -Encoding UTF8 Cargo.toml
    if ($toml -notmatch '(?m)^\[workspace\.package\]\s*^version\s*=\s*"(\d+\.\d+\.\d+)"') {
        throw 'Hittar ingen version på formen X.Y.Z under [workspace.package] i Cargo.toml.'
    }
    $version = $Matches[1]
    $tag = "v$version"

    if (Invoke-Git tag --list $tag) { throw "Taggen $tag finns redan." }
    # Asked for by address: the release goes there whatever the remotes are called.
    $remote = & git ls-remote --tags "https://github.com/$repo.git" "refs/tags/$tag"
    if ($LASTEXITCODE -ne 0) {
        if ($Publish) { throw 'Kunde inte kontrollera taggarna på GitHub.' }
        Write-Warning 'Kunde inte kontrollera taggarna på GitHub.'
    }
    if ($remote) { throw "Taggen $tag finns redan på GitHub." }
    $head = Invoke-Git rev-parse HEAD

    if ($Publish) {
        # Checked before the build, which takes a while.
        if (-not $NotesFile) { throw '-Publish kräver -NotesFile <fil>.' }
        if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw 'GitHub CLI (gh) saknas.' }
        & gh api "repos/$repo/commits/$head" --silent
        if ($LASTEXITCODE -ne 0) {
            throw 'Den incheckade versionen finns inte på GitHub ännu. Pusha först.'
        }
    }

    & cmd /c scripts\build-setup.cmd
    if ($LASTEXITCODE -ne 0) { throw 'Bygget misslyckades.' }

    $setup = 'target\release\SimpleBrowser-Setup.exe'
    $built = (Get-Item $setup).VersionInfo.ProductVersion
    if ($built -ne $version) { throw "$setup har version $built, inte $version." }
    # A build that rewrites Cargo.lock would mean the release does not match the commit.
    Assert-CleanTree

    $notes = if ($NotesFile) { $NotesFile } else { '<anteckningar.md>' }
    $release = @(
        'release', 'create', $tag, $setup,
        '--repo', $repo,
        '--target', $head,
        '--title', "SimpleBrowser $version",
        '--notes-file', $notes
    )
    if ($Publish) {
        & gh @release
        if ($LASTEXITCODE -ne 0) { throw 'gh release create misslyckades.' }
    } else {
        Write-Host ''
        Write-Host "Byggt $setup ($version). Inget publicerades. Med -Publish körs:"
        $shown = $release | ForEach-Object { if ($_ -match ' ') { '"' + $_ + '"' } else { $_ } }
        Write-Host "  gh $($shown -join ' ')"
    }
} finally {
    Pop-Location
}
