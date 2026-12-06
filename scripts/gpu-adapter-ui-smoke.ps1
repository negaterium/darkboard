param(
    [string]$Executable = "dist\darkboard-poc-telemetry-gpu.exe",
    [string]$Output = "docs\migration\gpu-adapter-ui-smoke.json"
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
            throw "GPU adapter dashboard exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "GPU adapter dashboard did not expose a native window within 15 seconds."
    }

    $processCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $process.Id
    )
    $root = $null
    $treeDeadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $processCondition
        )
    } while ($null -eq $root -and (Get-Date) -lt $treeDeadline)

    if ($null -eq $root) {
        throw "Windows UI Automation did not expose the dashboard root."
    }

    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $performance = $all | Where-Object {
        $_.Current.Name -eq "Performance" -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | Select-Object -First 1
    if ($null -eq $performance) {
        throw "Performance tab was not exposed."
    }

    $toggle = $performance.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    if ($toggle.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::On) {
        $toggle.Toggle()
    }

    $labelsDeadline = (Get-Date).AddSeconds(12)
    $storage = $null
    $driveRows = @()
    $adapterNames = @()
    $bullet = [char]0x00B7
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
        $storage = $names | Where-Object { $_ -like "STORAGE*" } | Select-Object -First 1
        $driveRows = @($names | Where-Object {
            $_ -match ('^[A-Z]:\\ ' + [regex]::Escape($bullet) + ' ')
        })
        $adapterNames = @($names | Where-Object {
            $_ -match '(?i)GPU adapters|adapter sampling|DXGI|Microsoft Basic Render|shared (n/a|[0-9]|-)'
        })
    } while ((-not $storage -or $driveRows.Count -eq 0) -and (Get-Date) -lt $labelsDeadline)

    if (-not $storage -or $driveRows.Count -eq 0) {
        throw "STORAGE drive rows were not observed: $($names -join ' | ')"
    }
    if ($adapterNames.Count -gt 0) {
        throw "GPU adapter details are still exposed in the UI: $($adapterNames -join ' | ')"
    }

    $report = [pscustomobject]@{
        WindowTitle = $root.Current.Name
        ProcessResponding = $process.Responding
        AdapterUiRemoved = $true
        StorageHeader = $storage
        DriveRowCount = $driveRows.Count
        DriveRows = $driveRows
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
