param(
    [string]$Executable = "target\x86_64-pc-windows-msvc\debug\darkboard-poc.exe",
    [string]$Output = "docs\migration\drive-live-smoke.json"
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
            throw "Drive-live dashboard exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "Drive-live dashboard did not expose a native window within 15 seconds."
    }

    $processCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $process.Id
    )
    $root = $null
    $rootDeadline = (Get-Date).AddSeconds(10)
    do {
        Start-Sleep -Milliseconds 100
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $processCondition
        )
    } while ($null -eq $root -and (Get-Date) -lt $rootDeadline)
    if ($null -eq $root) {
        throw "Windows UI Automation returned no root element."
    }
    $buttonType = [System.Windows.Automation.ControlType]::Button
    $performance = $null
    $buttonDeadline = (Get-Date).AddSeconds(10)
    do {
        Start-Sleep -Milliseconds 100
        $all = @($root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ))
        $performance = $all | Where-Object {
            $_.Current.Name -eq "Performance" -and $_.Current.ControlType -eq $buttonType
        } | Select-Object -First 1
    } while ($null -eq $performance -and (Get-Date) -lt $buttonDeadline)
    if ($null -eq $performance) {
        throw "Performance tab was not exposed."
    }
    $performance.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Start-Sleep -Milliseconds 2500

    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $names = @($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
    $status = $names | Where-Object { $_ -like "Drive telemetry *" } | Select-Object -First 1
    $bullet = [char]0x00B7
    $rows = @($names | Where-Object { $_ -match ('^[A-Z]:\\ ' + [regex]::Escape($bullet) + ' ') })
    if (-not $status -or $rows.Count -eq 0) {
        throw "Drive rows were not observed: $($names -join ' | ')"
    }

    $report = [pscustomobject]@{
        WindowTitle = $root.Current.Name
        ProcessResponding = $process.Responding
        StatusLabel = $status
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
