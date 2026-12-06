param(
    [string]$Executable = "dist\darkboard-poc-process-live.exe",
    [string]$Output = "docs\migration\process-live-smoke.json"
)

$ErrorActionPreference = "Stop"
$executablePath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Executable)
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if (-not ("DarkboardProcessSmokeWindow" -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class DarkboardProcessSmokeWindow {
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr window, int command);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
}
'@
}

function Wait-Ui($TargetProcess, [string]$Expected, [scriptblock]$Read) {
    $elapsed = [System.Diagnostics.Stopwatch]::StartNew()
    $names = @()
    do {
        $TargetProcess.Refresh()
        if ($TargetProcess.HasExited) {
            throw "Process-live dashboard exited with code $($TargetProcess.ExitCode) while waiting for $Expected."
        }
        if ($TargetProcess.MainWindowHandle -ne [IntPtr]::Zero) {
            try {
                $root = [System.Windows.Automation.AutomationElement]::FromHandle($TargetProcess.MainWindowHandle)
                if ($null -ne $root) {
                    $elements = @($root.FindAll(
                        [System.Windows.Automation.TreeScope]::Descendants,
                        [System.Windows.Automation.Condition]::TrueCondition
                    ))
                    $names = @($elements | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
                    $result = & $Read $root $elements $names
                    if ($null -ne $result) {
                        return $result
                    }
                }
            }
            catch [System.Windows.Automation.ElementNotAvailableException] {
                $names = @()
            }
        }
        Start-Sleep -Milliseconds 100
    } while ($elapsed.Elapsed.TotalSeconds -lt 15)
    throw "Timed out waiting for $Expected. Observed: $($names -join ' | ')"
}

function Select-DashboardTab($TargetProcess, [string]$Name) {
    Wait-Ui $TargetProcess "the $Name tab to be selected" {
        param($root, $elements, $names)
        $button = $elements | Where-Object {
            $_.Current.Name -eq $Name -and $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
        } | Select-Object -First 1
        if ($null -ne $button) {
            $toggle = $button.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
            if ($toggle.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On) {
                return $true
            }
            $toggle.Toggle()
        }
    } | Out-Null
}

function Wait-ProcessRankings($TargetProcess, [string]$Condition, [string]$StatusPattern) {
    Wait-Ui $TargetProcess "$Condition Hardware process rankings" {
        param($root, $elements, $names)
        $status = $names | Where-Object { $_ -match $StatusPattern } | Select-Object -First 1
        $cpuHeading = [Array]::IndexOf($names, "CPU consumers")
        $memoryHeading = [Array]::IndexOf($names, "Memory consumers")
        if (-not $status -or $names -notcontains "TOP PROCESSES" -or
            $cpuHeading -lt 0 -or $memoryHeading -le $cpuHeading) {
            return
        }

        $pidPattern = '\s\u00B7 PID \d+$'
        $cpuRows = @($names | Select-Object -Skip ($cpuHeading + 1) -First ($memoryHeading - $cpuHeading - 1) |
            Where-Object { $_ -match $pidPattern })
        $memoryRows = @($names | Select-Object -Skip ($memoryHeading + 1) | Where-Object { $_ -match $pidPattern })
        if ($cpuRows.Count -gt 0 -and $memoryRows.Count -gt 0) {
            return [pscustomobject]@{
                WindowTitle = $root.Current.Name
                StatusLabel = $status
                CpuRows = $cpuRows
                MemoryRows = $memoryRows
            }
        }
    }
}

function Get-ProcessPollRequests([string]$LogDirectory) {
    if (Test-Path -LiteralPath $LogDirectory -PathType Container) {
        Get-ChildItem -LiteralPath $LogDirectory -Filter 'darkboard-*.log' -File | Sort-Object Name | ForEach-Object {
            Get-Content -LiteralPath $_.FullName -Encoding UTF8 | ForEach-Object {
                if ($_ -match 'process sample requested\s+\u00B7\s+fresh_baseline=(true|false)$') {
                    [bool]::Parse($Matches[1])
                }
            }
        }
    }
}

$profileName = "darkboard-process-smoke-$([Guid]::NewGuid().ToString('N'))"
$profilePath = [System.IO.Path]::GetFullPath((Join-Path ([System.IO.Path]::GetTempPath()) $profileName))
$logDirectory = Join-Path $profilePath "Darkboard\logs"
$idleMilliseconds = 4200
$freshPattern = '^\d+ processes \u00B7 fresh(?: \u00B7 |$)'
$cachedPattern = '^\d+ processes \u00B7 cached \u00B7 (\d+)s old(?: \u00B7 |$)'
$process = $null

try {
    [void][System.IO.Directory]::CreateDirectory($profilePath)
    $launch = [System.Diagnostics.ProcessStartInfo]::new($executablePath)
    $launch.WorkingDirectory = Split-Path $executablePath
    $launch.UseShellExecute = $false
    $launch.EnvironmentVariables["LOCALAPPDATA"] = $profilePath
    $launch.EnvironmentVariables["DARKBOARD_LOG_LEVEL"] = "debug"
    # The shell's named mutex is scoped by USERNAME. Give the smoke its own instance.
    $launch.EnvironmentVariables["USERNAME"] = $profileName
    $process = [System.Diagnostics.Process]::Start($launch)

    Select-DashboardTab $process "Overview"
    Start-Sleep -Milliseconds $idleMilliseconds
    $initialOverviewRequests = @(Get-ProcessPollRequests $logDirectory)
    if ($initialOverviewRequests.Count -ne 0) {
        throw "The process collector requested $($initialOverviewRequests.Count) samples while Overview was selected at startup."
    }

    Select-DashboardTab $process "Hardware"
    $first = Wait-ProcessRankings $process "fresh" $freshPattern
    $firstRequests = @(Get-ProcessPollRequests $logDirectory)
    if ($firstRequests.Count -lt 2 -or $firstRequests[0] -ne $true -or $firstRequests -notcontains $false) {
        throw "Hardware did not request a new baseline and a follow-up sample: $($firstRequests -join ', ')."
    }

    Select-DashboardTab $process "Overview"
    $beforeIdleRequests = @(Get-ProcessPollRequests $logDirectory)
    Start-Sleep -Milliseconds $idleMilliseconds
    $afterIdleRequests = @(Get-ProcessPollRequests $logDirectory)
    $awayRequests = $afterIdleRequests.Count - $beforeIdleRequests.Count
    if ($awayRequests -ne 0) {
        throw "The process collector requested $awayRequests samples after leaving Hardware."
    }

    Select-DashboardTab $process "Hardware"
    $cached = Wait-ProcessRankings $process "cached" $cachedPattern
    $cachedAgeSeconds = [int][Regex]::Match($cached.StatusLabel, $cachedPattern).Groups[1].Value
    if ($cachedAgeSeconds -lt 3) {
        throw "Hardware showed a cached age of $cachedAgeSeconds seconds after $idleMilliseconds ms away."
    }
    $reopened = Wait-ProcessRankings $process "refreshed" $freshPattern
    $allRequests = @(Get-ProcessPollRequests $logDirectory)
    $reopenedRequests = @($allRequests | Select-Object -Skip $afterIdleRequests.Count)
    if ($reopenedRequests.Count -lt 2 -or $reopenedRequests[0] -ne $true -or $reopenedRequests -notcontains $false) {
        throw "Reopened Hardware did not request a new baseline and a follow-up sample: $($reopenedRequests -join ', ')."
    }

    $window = $process.MainWindowHandle
    [void][DarkboardProcessSmokeWindow]::ShowWindow($window, 0)
    if ([DarkboardProcessSmokeWindow]::IsWindowVisible($window)) {
        throw "Hardware did not hide."
    }
    Start-Sleep -Milliseconds 650
    $beforeHidden = @(Get-ProcessPollRequests $logDirectory).Count
    Start-Sleep -Milliseconds $idleMilliseconds
    $hiddenRequests = @(Get-ProcessPollRequests $logDirectory).Count - $beforeHidden
    if ($hiddenRequests -ne 0) {
        throw "The process collector requested $hiddenRequests samples while Hardware was hidden."
    }
    [void][DarkboardProcessSmokeWindow]::ShowWindow($window, 9)
    $null = Wait-ProcessRankings $process "cached after native re-show" $cachedPattern
    $restored = Wait-ProcessRankings $process "fresh after native re-show" $freshPattern

    $report = [pscustomobject]@{
        WindowTitle = $reopened.WindowTitle
        ProcessResponding = $process.Responding
        OverviewIntervalMilliseconds = $idleMilliseconds
        InitialOverviewPollCount = $initialOverviewRequests.Count
        AwayOverviewPollCount = $awayRequests
        HiddenHardwarePollCount = $hiddenRequests
        InitialHardware = $first
        CachedHardware = $cached
        CachedAgeSeconds = $cachedAgeSeconds
        ReopenedHardware = $reopened
        RestoredHardware = $restored
        InitialHardwareFreshBaselineRequests = @($firstRequests | Where-Object { $_ }).Count
        ReopenedHardwareFreshBaselineRequests = @($reopenedRequests | Where-Object { $_ }).Count
    }
}
finally {
    if ($process -and -not $process.HasExited) {
        $process.Kill()
        [void]$process.WaitForExit(5000)
    }
    $resolvedProfile = Resolve-Path -LiteralPath $profilePath -ErrorAction SilentlyContinue
    if ($null -ne $resolvedProfile -and $resolvedProfile.ProviderPath -eq $profilePath) {
        Remove-Item -LiteralPath $profilePath -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
