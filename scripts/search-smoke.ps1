[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Endpoint,
    [int]$TimeoutSeconds = 30,
    [int]$MinimumResults = 1,
    [string]$Output = "docs\migration\search-smoke.json"
)

$ErrorActionPreference = "Stop"

if ($TimeoutSeconds -lt 1) {
    throw "TimeoutSeconds must be at least 1."
}
if ($MinimumResults -lt 1) {
    throw "MinimumResults must be at least 1."
}

function Get-EncodedQuery([string]$Query) {
    if ([string]::IsNullOrWhiteSpace($Query)) {
        throw "Search queries must not be empty."
    }
    if ($Query.IndexOfAny([char[]]([char]0, [char]10, [char]13)) -ge 0) {
        throw "Search queries must not contain control characters."
    }
    return [Uri]::EscapeDataString($Query)
}

function New-SearchUrl([string]$Template, [string]$Query) {
    $trimmed = $Template.Trim()
    if ([string]::IsNullOrWhiteSpace($trimmed)) {
        throw "Endpoint must not be empty."
    }

    $parsed = $null
    if (-not [Uri]::TryCreate($trimmed, [UriKind]::Absolute, [ref]$parsed) -or
        $parsed.Scheme -notin @("http", "https")) {
        throw "Endpoint must be an absolute HTTP(S) URL."
    }

    $encoded = Get-EncodedQuery $Query
    if ($trimmed.Contains("{query}")) {
        $url = $trimmed.Replace("{query}", $encoded)
    } elseif ($trimmed.EndsWith("=")) {
        $url = $trimmed + $encoded
    } elseif ($trimmed.EndsWith("?") -or $trimmed.EndsWith("&")) {
        $url = $trimmed + "q=" + $encoded
    } else {
        throw "Endpoint must end with {query}, ?, &, or =."
    }

    $formatSeparator = if ($url.Contains("?")) { "&" } else { "?" }
    return $url + $formatSeparator + "format=json"
}

function Get-EngineMessages($Value) {
    if ($null -eq $Value) {
        return @()
    }
    return @($Value | ForEach-Object {
        if ($_ -is [System.Array]) {
            ($_.ForEach({ [string]$_ })) -join ": "
        } else {
            [string]$_
        }
    })
}

$queries = @(
    "rust programming",
    "where is the mind reader",
    ("caf" + [char]0x00E9 + " & tea"),
    '"already quoted"'
)
$records = [System.Collections.Generic.List[object]]::new()

foreach ($query in $queries) {
    $url = New-SearchUrl $Endpoint $query
    $started = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $response = Invoke-RestMethod -Uri $url -Method Get -TimeoutSec $TimeoutSeconds
        $started.Stop()
        $resultCount = @($response.results).Count
        $unresponsive = @(Get-EngineMessages $response.unresponsive_engines)
        if ($resultCount -lt $MinimumResults) {
            throw "SearXNG returned $resultCount result(s); expected at least $MinimumResults."
        }
        $records.Add([pscustomobject]@{
            Query = $query
            ResultCount = $resultCount
            UnresponsiveEngines = $unresponsive
            ElapsedMilliseconds = [int]$started.Elapsed.TotalMilliseconds
            Passed = $true
        })
    } catch {
        $started.Stop()
        $records.Add([pscustomobject]@{
            Query = $query
            ResultCount = 0
            UnresponsiveEngines = @()
            ElapsedMilliseconds = [int]$started.Elapsed.TotalMilliseconds
            Passed = $false
            Error = $_.Exception.Message
        })
    }
}

$failed = @($records | Where-Object { -not $_.Passed })
$endpointUri = [Uri]$Endpoint.Trim()
$report = [pscustomobject]@{
    EndpointOrigin = "$($endpointUri.Scheme)://$($endpointUri.Authority)$($endpointUri.AbsolutePath)"
    Queries = $records
    Passed = $failed.Count -eq 0
}

$outputPath = if ([System.IO.Path]::IsPathRooted($Output)) {
    [System.IO.Path]::GetFullPath($Output)
} else {
    [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
}
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 8

if ($failed.Count -gt 0) {
    throw "Search smoke failed for $($failed.Count) query/queries."
}
