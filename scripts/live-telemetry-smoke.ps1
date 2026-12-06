param(
    [string]$Executable = "dist\darkboard-poc-telemetry-live.exe",
    [string]$Output = "docs\migration\live-telemetry-smoke.json"
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

$process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
try {
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "Live telemetry dashboard exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "Live telemetry dashboard did not expose a native window within 15 seconds."
    }

    $root = $null
    $descendants = @()
    $treeDeadline = (Get-Date).AddSeconds(15)
    $processCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $process.Id
    )
    do {
        Start-Sleep -Milliseconds 100
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $processCondition
        )
        if ($null -ne $root) {
            $descendants = @($root.FindAll(
                [System.Windows.Automation.TreeScope]::Descendants,
                [System.Windows.Automation.Condition]::TrueCondition
            ))
        }
    } while (($null -eq $root -or $descendants.Count -lt 6) -and (Get-Date) -lt $treeDeadline)

    if ($null -eq $root -or $descendants.Count -lt 6) {
        throw "Windows UI Automation did not expose a populated root element."
    }

    $cpu = $null
    $memory = $null
    $disk = $null
    $gpu = $null
    $status = $null
    $statusPattern = '\bLive telemetry \u00B7 (?:(?:fresh|stale|unavailable|malformed) \u00B7 generation [0-9]+ \u00B7 sample [0-9]+ \u00B7 CPU fresh|(?:fresh|unavailable|malformed) \u00B7 generation [0-9]+)$'
    $labelsDeadline = (Get-Date).AddSeconds(8)
    do {
        Start-Sleep -Milliseconds 250
        $freshRoot = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $processCondition
        )
        if ($null -ne $freshRoot) {
            $root = $freshRoot
        }
        $all = @($root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ))
        $names = @($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
        $cpu = $names | Where-Object { $_ -match '^CPU\s+\d+%$' } | Select-Object -First 1
        $memory = $names | Where-Object { $_ -match '^Memory\s+\d+%$' } | Select-Object -First 1
        $disk = $names | Where-Object { $_ -match '^(Disk C:\s+\d+%|C: storage)$' } | Select-Object -First 1
        $gpu = $names | Where-Object { $_ -match '^GPU\s+(\d+%|n/a|\.\.\.|--|err)$' } | Select-Object -First 1
        $status = $names | Where-Object { $_ -match $statusPattern } | Select-Object -First 1
        $liveStatus = [bool]$status
    } while ((-not $cpu -or -not $memory -or -not $disk -or -not $gpu -or -not $liveStatus) -and (Get-Date) -lt $labelsDeadline)

    if (-not $cpu -or -not $memory -or -not $disk -or -not $gpu -or -not $liveStatus) {
        $predicateState = [pscustomobject]@{
            Cpu = [bool]$cpu
            Memory = [bool]$memory
            Disk = [bool]$disk
            Gpu = [bool]$gpu
            Status = $status
            LiveStatus = [bool]$liveStatus
        } | ConvertTo-Json -Compress
        throw "Live telemetry labels were not observed ($predicateState): $($names -join ' | ')"
    }

    $report = [pscustomobject]@{
        WindowTitle = $root.Current.Name
        ProcessResponding = $process.Responding
        CpuLabel = $cpu
        MemoryLabel = $memory
        DiskLabel = $disk
        GpuLabel = $gpu
        StatusLabel = $status
    }
}
finally {
    if ($process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
}

$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
