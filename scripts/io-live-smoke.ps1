param(
    [string]$Executable = "dist\darkboard-poc-io-live.exe",
    [string]$Output = "docs\migration\io-live-smoke.json"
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
            throw "I/O-live dashboard exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "I/O-live dashboard did not expose a native window within 15 seconds."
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
    $performance = $null
    $performanceDeadline = (Get-Date).AddSeconds(5)
    do {
        $performance = $root.FindFirst(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.PropertyCondition]::new(
                [System.Windows.Automation.AutomationElement]::NameProperty,
                "Performance"
            )
        )
        if ($null -eq $performance) {
            Start-Sleep -Milliseconds 100
        }
    } while ($null -eq $performance -and (Get-Date) -lt $performanceDeadline)
    if ($null -eq $performance) {
        $observed = @($root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ) | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
        throw "Performance tab was not exposed. Observed: $($observed -join ' | ')"
    }
    $performance.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Start-Sleep -Milliseconds 3500

    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $names = @($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
    $network = $names | Where-Object { $_ -like "Net *" } | Select-Object -First 1
    $rates = @($names | Where-Object { $_ -match '(Mbps|MiB/s|KiB/s)' })
    $disk = $names | Where-Object { $_ -like "Read *Write*" } | Select-Object -First 1
    $rows = @($network) + $rates + @($disk)
    $rows = @($rows | Where-Object { $_ } | Select-Object -Unique)
    if (-not $network -or -not $disk -or $rates.Count -lt 3) {
        throw "Network and disk rate rows were not observed: $($names -join ' | ')"
    }

    $report = [pscustomobject]@{
        WindowTitle = $root.Current.Name
        ProcessResponding = $process.Responding
        StatusLabel = $network
        RowCount = $rows.Count
        Rows = $rows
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
