[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory)][string]$Target,
    [Parameter(Mandatory)][string]$Features
)

$ErrorActionPreference = 'Stop'
$metadataJson = & cargo metadata --locked --offline --format-version 1 --filter-platform $Target --no-default-features --features $Features
if ($LASTEXITCODE -ne 0) { throw 'Could not resolve the locked dependency inventory.' }
$metadata = ($metadataJson -join "`n") | ConvertFrom-Json
$noticesRoot = Join-Path $OutputDirectory 'third-party-licenses'
New-Item -ItemType Directory -Path $noticesRoot -Force | Out-Null
$inventory = Join-Path $noticesRoot 'DEPENDENCIES.tsv'
"Package`tVersion`tDeclared license`tUpstream" | Set-Content -LiteralPath $inventory -Encoding utf8

foreach ($package in ($metadata.packages | Where-Object { $_.source } | Sort-Object name, version)) {
    $license = if ($package.license) { $package.license } else { $package.license_file }
    if (-not $license) { throw "Missing license metadata: $($package.name) $($package.version)" }
    $upstream = if ($package.repository) { $package.repository } else { $package.homepage }
    "$($package.name)`t$($package.version)`t$license`t$upstream" | Add-Content -LiteralPath $inventory -Encoding utf8

    $crateRoot = Split-Path -Parent $package.manifest_path
    $crateNotices = Join-Path $noticesRoot "$($package.name)-$($package.version)"
    $noticeFiles = @(Get-ChildItem -LiteralPath $crateRoot -File | Where-Object {
        $_.Name -match '^(licen[cs]e|licen[cs]ing|copying|copyright|notice|authors|ofl|unlicense|patents)($|[._-])'
    })
    if ($package.license_file) {
        $noticeFiles += Get-Item -LiteralPath (Join-Path $crateRoot $package.license_file)
    }
    $noticeFolders = @(Get-ChildItem -LiteralPath $crateRoot -Directory | Where-Object {
        $_.Name -match '^(licen[cs]es?|notices?)$'
    })
    if ($noticeFiles.Count -or $noticeFolders.Count) {
        New-Item -ItemType Directory -Path $crateNotices -Force | Out-Null
        foreach ($file in ($noticeFiles | Sort-Object FullName -Unique)) {
            Copy-Item -LiteralPath $file.FullName -Destination $crateNotices
        }
        foreach ($folder in $noticeFolders) {
            Copy-Item -LiteralPath $folder.FullName -Destination $crateNotices -Recurse
        }
    }
}
