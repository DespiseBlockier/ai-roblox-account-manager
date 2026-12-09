[CmdletBinding()]
param()
# Builds the Rust port into the same portable ZIP layout as Build-Release.ps1, and signs the update
# manifest with the same publisher key, so existing installs update to it with Update & restart.
$ErrorActionPreference = 'Stop'
$taskRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$rust = Join-Path $taskRoot 'rust'
$manifest = Get-Content -LiteralPath (Join-Path $rust 'Cargo.toml') -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"(\d+\.\d+\.\d+)"') { throw 'Invalid release version.' }
$version = $Matches[1]
$cargo = (Get-Command cargo -ErrorAction Stop).Source
$releaseDir = Join-Path $taskRoot 'releases'
$localDir = Join-Path $taskRoot ('dist\v' + $version)
$zip = Join-Path $releaseDir ('RobloxAccountManager-' + $version + '-win-x64.zip')
New-Item -ItemType Directory -Force -Path $releaseDir | Out-Null
Push-Location $rust
try {
    & $cargo build --locked --release -p ram-app -p ram-release --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw 'Build failed. Install Rust (x86_64-pc-windows-msvc) and the Visual Studio C++ build tools.' }
    $targetDir = Join-Path $rust 'target\x86_64-pc-windows-msvc\release'
    $exe = Join-Path $targetDir 'RobloxAccountManager.exe'
    $tool = Join-Path $targetDir 'ram-release.exe'
    & $tool package $version $exe $taskRoot $releaseDir
    if ($LASTEXITCODE -ne 0) { throw 'Packaging failed.' }
    # Preserve any existing local portable Data folder. Copy only fresh package files.
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::OpenRead($zip)
    try {
        foreach ($entry in $archive.Entries) {
            if ($entry.FullName.EndsWith('/')) { continue }
            $destination = Join-Path $localDir ($entry.FullName.Substring('RobloxAccountManager/'.Length) -replace '/','\')
            New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination) | Out-Null
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destination, $true)
        }
    }
    finally { $archive.Dispose() }
    $signingKey = Join-Path $taskRoot '.tools\signing\publisher.dpapi'
    if (Test-Path -LiteralPath $signingKey) {
        & $tool sign $signingKey $zip (Join-Path $releaseDir 'update-manifest.json') (Join-Path $releaseDir 'update-manifest.sig') $version
        if ($LASTEXITCODE -ne 0) { throw 'Release manifest signing failed.' }
    }
    else { Write-Output 'Local build is unsigned. The official updater accepts only publisher-signed releases.' }
    Write-Output "Shareable ZIP: $zip"
    Write-Output 'Account data was excluded.'
}
finally { Pop-Location }
