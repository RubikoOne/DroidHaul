# Builds DroidCopy and packages it with Velopack into dist\releases:
#   DroidCopy-win-Setup.exe     installer (per user, no admin rights; Start menu + desktop shortcuts)
#   DroidCopy-win-Portable.zip  runs from any folder, no install
#   *.nupkg, releases.*.json    update packages and feed, uploaded to GitHub Releases
#
# Usage: pwsh scripts/package.ps1 [-Version 1.2.3]   (default: the version in Cargo.toml)
param([string]$Version)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)

if (-not $Version) {
    $Version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
}

cargo build --release --locked
if ($LASTEXITCODE) { throw "cargo build failed" }

$app = 'dist/app'
Remove-Item -Recurse -Force $app, 'dist/releases' -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $app | Out-Null
Copy-Item target/release/DroidCopy.exe, target/release/droidcopy-cli.exe, LICENSE, README.md $app

dotnet tool restore
if ($LASTEXITCODE) { throw "dotnet tool restore failed" }

# Earlier releases let vpk build small delta updates. Only in CI, where a token is set.
# Its exit code is ignored on purpose: the very first release has nothing to download.
if ($env:GITHUB_TOKEN) {
    dotnet vpk download github --repoUrl $env:REPO_URL --token $env:GITHUB_TOKEN -o dist/releases
}

dotnet vpk pack `
    --packId DroidCopy `
    --packVersion $Version `
    --packDir $app `
    --mainExe DroidCopy.exe `
    --runtime win-x64 `
    --packTitle DroidCopy `
    --packAuthors RubikoOne `
    --icon assets/icon.ico `
    --outputDir dist/releases
if ($LASTEXITCODE) { throw "vpk pack failed" }
Write-Host "Packaged DroidCopy $Version into dist/releases"
