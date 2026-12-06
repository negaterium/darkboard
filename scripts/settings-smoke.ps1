[CmdletBinding()]
param(
    [string]$Executable = "dist\darkboard-poc-telemetry-live.exe",
    [string]$Output = "docs\migration\settings-smoke.json"
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

$settingsRoot = Join-Path ([System.IO.Path]::GetTempPath()) "darkboard-settings-smoke-$([Guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Force -Path $settingsRoot | Out-Null
$previousLocalAppData = $env:LOCALAPPDATA
$previousUsername = $env:USERNAME
$env:LOCALAPPDATA = $settingsRoot
$env:USERNAME = "DarkboardSettingsSmoke-$([Guid]::NewGuid().ToString('N'))"
$process = $null
$secondProcess = $null

function Wait-Root([System.Diagnostics.Process]$TargetProcess) {
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $TargetProcess.Refresh()
        if ($TargetProcess.HasExited) {
            throw "Dashboard exited before UI Automation startup (exit code $($TargetProcess.ExitCode))."
        }
        $condition = [System.Windows.Automation.PropertyCondition]::new(
            [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
            $TargetProcess.Id
        )
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $condition
        )
    } while ($null -eq $root -and (Get-Date) -lt $deadline)
    if ($null -eq $root) {
        throw "UI Automation root did not appear within 15 seconds."
    }
    return $root
}

function Find-ByName([System.Windows.Automation.AutomationElement]$Root, [string]$Name) {
    $condition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::NameProperty,
        $Name
    )
    return $Root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $condition)
}

function Current-Root([System.Diagnostics.Process]$TargetProcess) {
    $TargetProcess.Refresh()
    $condition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $TargetProcess.Id
    )
    return [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
        [System.Windows.Automation.TreeScope]::Children,
        $condition
    )
}

function Wait-ByName([System.Diagnostics.Process]$TargetProcess, [string]$Name) {
    $deadline = (Get-Date).AddSeconds(8)
    do {
        $TargetProcess.Refresh()
        $condition = [System.Windows.Automation.PropertyCondition]::new(
            [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
            $TargetProcess.Id
        )
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $condition
        )
        if ($null -ne $root) {
            $element = Find-ByName $root $Name
            if ($null -ne $element) {
                return $element
            }
        }
        Start-Sleep -Milliseconds 150
    } while ((Get-Date) -lt $deadline)
    return $null
}

try {
    $process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
    $root = Wait-Root $process
    $weather = Wait-ByName $process "Weather"
    $media = Wait-ByName $process "Media"
    $preferences = Wait-ByName $process "Preferences"
    if ($null -eq $weather -or $null -eq $media -or $null -eq $preferences) {
        $observed = @($root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ) | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Sort-Object -Unique)
        throw "Expected Weather, Media, and Preferences controls were not exposed. Observed: $($observed -join ', ')"
    }
    $weatherToggle = $weather.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $mediaToggle = $media.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    if ($weatherToggle.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::On) {
        $weatherToggle.Toggle()
    }
    if ($mediaToggle.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::On) {
        $mediaToggle.Toggle()
        Start-Sleep -Milliseconds 150
    }
    $musicBee = Wait-ByName $process "MusicBee"
    if ($null -eq $musicBee) {
        throw "Media session preference control was not exposed."
    }
    $musicBee.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    $weatherAfterMedia = Wait-ByName $process "Weather"
    if ($null -eq $weatherAfterMedia) {
        throw "Weather tab was not exposed after selecting the media preference."
    }
    $weatherAfterMedia.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    $preferences.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Start-Sleep -Milliseconds 150
    $root = Current-Root $process
    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $checkMark = [char]0x2713
    $larger = $all | Where-Object {
        $_.Current.Name -in @("Larger", "$checkMark Larger") -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | Select-Object -First 1
    if ($null -eq $larger) {
        throw "Larger text size button was not exposed in Preferences."
    }
    $rog = $all | Where-Object {
        $_.Current.Name -in @("ROG", "$checkMark ROG") -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | Select-Object -First 1
    if ($null -eq $rog) {
        throw "ROG accent button was not exposed in Preferences."
    }
    if ($rog.Current.Name -ne "$checkMark ROG") {
        $rog.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    }
    if ($larger.Current.Name -ne "$checkMark Larger") {
        $larger.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    }
    $preferences.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Start-Sleep -Milliseconds 150
    Start-Sleep -Milliseconds 500
    if ($process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
    $settingsPath = Join-Path $settingsRoot "Darkboard\settings.json"
    if (-not (Test-Path -LiteralPath $settingsPath -PathType Leaf)) {
        throw "The settings writer did not create $settingsPath."
    }
    $saved = Get-Content -Raw -LiteralPath $settingsPath | ConvertFrom-Json

    $secondProcess = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
    $secondRoot = Wait-Root $secondProcess
    $weatherSecond = Wait-ByName $secondProcess "Weather"
    $preferencesSecond = Wait-ByName $secondProcess "Preferences"
    if ($null -eq $weatherSecond -or $null -eq $preferencesSecond) {
        $observedSecond = @($secondRoot.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ) | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Sort-Object -Unique)
        throw "Expected Weather and Preferences controls after reload. Observed: $($observedSecond -join ', ')"
    }
    $weatherSecondToggle = $weatherSecond.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $preferencesSecond.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Start-Sleep -Milliseconds 150
    $secondRoot = Current-Root $secondProcess
    $allSecond = @($secondRoot.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $largerSecond = $allSecond | Where-Object {
        $_.Current.Name -eq "$checkMark Larger" -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | Select-Object -First 1
    $rogSecond = $allSecond | Where-Object {
        $_.Current.Name -eq "$checkMark ROG" -and
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
    } | Select-Object -First 1
    $report = [pscustomobject]@{
        Executable = $Executable
        SchemaVersion = $saved.schema_version
        SavedSelectedTab = $saved.selected_tab
        SavedLargerText = [bool]$saved.larger_text
        SavedAccentTheme = $saved.accent_theme
        SavedMediaSelection = $saved.media_selection
        ReloadedWeatherChecked = $weatherSecondToggle.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On
        ReloadedLargerTextChecked = $null -ne $largerSecond
        ReloadedRogChecked = $null -ne $rogSecond
        SettingsPath = $settingsPath
        ProcessResponding = $secondProcess.Responding
    }
    if ($report.SchemaVersion -ne 3 -or
        $report.SavedSelectedTab -ne "Weather" -or
        -not $report.SavedLargerText -or
        $report.SavedAccentTheme -ne "rog" -or
        $report.SavedMediaSelection -ne "prefer-musicbee" -or
        -not $report.ReloadedWeatherChecked -or
        -not $report.ReloadedLargerTextChecked -or
        -not $report.ReloadedRogChecked -or
        -not $report.ProcessResponding) {
        throw "Settings persistence smoke failed: $($report | ConvertTo-Json -Compress)"
    }
}
finally {
    foreach ($target in @($process, $secondProcess)) {
        if ($target -and -not $target.HasExited) {
            Stop-Process -Id $target.Id -Force
            $target.WaitForExit()
        }
    }
    if (Test-Path -LiteralPath $settingsRoot) {
        Remove-Item -LiteralPath $settingsRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($null -eq $previousLocalAppData) {
        Remove-Item Env:LOCALAPPDATA -ErrorAction SilentlyContinue
    } else {
        $env:LOCALAPPDATA = $previousLocalAppData
    }
    if ($null -eq $previousUsername) {
        Remove-Item Env:USERNAME -ErrorAction SilentlyContinue
    } else {
        $env:USERNAME = $previousUsername
    }
}

$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 5
