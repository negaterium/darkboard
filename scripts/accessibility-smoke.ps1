param(
    [string]$Executable = "dist\darkboard-poc-software.exe",
    [string]$Output = "docs\migration\accessibility-smoke.json",
    [switch]$RequireAbout
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

function Wait-UiTree($ProcessCondition, [scriptblock]$FindMissing) {
    $deadline = (Get-Date).AddSeconds(8)
    do {
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $ProcessCondition
        )
        $missing = @("application window")
        $elements = @()
        if ($null -ne $root) {
            try {
                $elements = @($root.FindAll(
                    [System.Windows.Automation.TreeScope]::Descendants,
                    [System.Windows.Automation.Condition]::TrueCondition
                ))
                $missing = @(& $FindMissing $elements)
                if ($missing.Count -eq 0) {
                    return @{ Root = $root; Elements = $elements }
                }
            }
            catch [System.Windows.Automation.ElementNotAvailableException] {
                $missing = @("stable accessibility tree")
                $elements = @()
            }
        }
        Start-Sleep -Milliseconds 150
    } while ((Get-Date) -lt $deadline)
    $observed = @($elements | ForEach-Object {
        try { "$($_.Current.ControlType.ProgrammaticName) '$($_.Current.Name)'" }
        catch [System.Windows.Automation.ElementNotAvailableException] { "<element unavailable>" }
    })
    throw "Missing UI Automation controls: $($missing -join ', '). Observed: $($observed -join ' | ')"
}

function Find-Control($Elements, [string[]]$Names, $ControlType) {
    $Elements | Where-Object {
        $_.Current.Name -in $Names -and $_.Current.ControlType -eq $ControlType
    } | Select-Object -First 1
}

$process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
try {
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "POC exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "POC did not expose a native window within 15 seconds."
    }

    $launcherName = "Launcher $([char]0x00B7) Utilities"
    $expected = @(
        "DARKBOARD", "Overview", "Media", "Weather", $launcherName,
        "Hardware", "Home Lab", "Preferences", "Processor", "Graphics", "Memory", "C: storage"
    )
    $missing = $expected
    $names = @()
    $processCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $process.Id
    )
    $buttonType = [System.Windows.Automation.ControlType]::Button
    $treeDeadline = (Get-Date).AddSeconds(8)
    do {
        Start-Sleep -Milliseconds 150
        $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
            [System.Windows.Automation.TreeScope]::Children,
            $processCondition
        )
        if ($null -eq $root) {
            continue
        }
        $all = @($root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ))
        $dashboard = $all | Where-Object {
            $_.Current.Name -eq "Overview" -and $_.Current.ControlType -eq $buttonType
        } | Select-Object -First 1
        if ($null -ne $dashboard) {
            $dashboardToggle = $dashboard.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
            if ($dashboardToggle.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::On) {
                $dashboardToggle.Toggle()
                Start-Sleep -Milliseconds 150
                $all = @($root.FindAll(
                    [System.Windows.Automation.TreeScope]::Descendants,
                    [System.Windows.Automation.Condition]::TrueCondition
                ))
            }
        }
        $names = @($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
        $missing = @($expected | Where-Object { -not ($names -contains $_) })
    } while ($missing.Count -gt 0 -and (Get-Date) -lt $treeDeadline)
    if ($missing.Count -gt 0) {
        throw "Missing UI Automation names: $($missing -join ', '). Observed: $($names -join ' | ')"
    }

    $media = $all | Where-Object {
        $_.Current.Name -eq "Media" -and $_.Current.ControlType -eq $buttonType
    } | Select-Object -First 1
    if ($null -eq $media) {
        throw "Media button was not exposed."
    }
    $mediaToggle = $media.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $mediaBefore = $mediaToggle.Current.ToggleState.ToString()
    $mediaToggle.Toggle()
    $sliderType = [System.Windows.Automation.ControlType]::Slider
    $mediaTree = Wait-UiTree $processCondition {
        param($elements)
        if (-not (Find-Control $elements "Auto" $buttonType)) { "Auto button" }
        if (-not (Find-Control $elements "MusicBee" $buttonType)) { "MusicBee button" }
        if (-not ($elements | Where-Object { $_.Current.ControlType -eq $sliderType } | Select-Object -First 1)) {
            "Media seek slider"
        }
    }
    $mediaElements = $mediaTree.Elements
    $mediaSliders = @($mediaElements | Where-Object {
        $_.Current.ControlType -eq $sliderType
    })
    $mediaSlider = $mediaSliders | Select-Object -First 1
    $mediaSliderEnabled = $mediaSlider.Current.IsEnabled
    $pinCurrentPreference = Find-Control $mediaElements "Pin" $buttonType
    $media = Find-Control $mediaElements "Media" $buttonType
    $mediaAfter = $media.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Current.ToggleState.ToString()
    if ($mediaBefore -eq $mediaAfter) {
        throw "Media tab toggle state did not change."
    }
    $launcher = Find-Control $mediaElements $launcherName $buttonType
    $launcher.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    $launcherTree = Wait-UiTree $processCondition {
        param($elements)
        if (-not (Find-Control $elements "Filter utilities" ([System.Windows.Automation.ControlType]::Edit))) {
            "Filter utilities input"
        }
        if (-not (Find-Control $elements "Settings" $buttonType)) { "Settings tile" }
    }
    $tileName = (Find-Control $launcherTree.Elements "Settings" $buttonType).Current.Name

    $preferences = Find-Control $launcherTree.Elements "Preferences" $buttonType
    $preferences.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    $checkMark = [char]0x2713
    $largerNames = @("Larger", "$checkMark Larger")
    $standardNames = @("Standard", "$checkMark Standard")
    $preferencesTree = Wait-UiTree $processCondition {
        param($elements)
        if (-not (Find-Control $elements $largerNames $buttonType)) { "Larger text size button" }
        if (-not (Find-Control $elements $standardNames $buttonType)) { "Standard text size button" }
    }
    $larger = Find-Control $preferencesTree.Elements $largerNames $buttonType
    $standard = Find-Control $preferencesTree.Elements $standardNames $buttonType
    $invokePattern = [System.Windows.Automation.InvokePattern]::Pattern
    $wasLarger = $larger.Current.Name -eq "$checkMark Larger"
    if ($wasLarger) {
        $expectedSelectedSize = "$checkMark Standard"
        $standard.GetCurrentPattern($invokePattern).Invoke()
    }
    else {
        $expectedSelectedSize = "$checkMark Larger"
        $larger.GetCurrentPattern($invokePattern).Invoke()
    }
    $updatedPreferences = Wait-UiTree $processCondition {
        param($elements)
        if (-not (Find-Control $elements $expectedSelectedSize $buttonType)) {
            "selected text size '$expectedSelectedSize'"
        }
    }
    $larger = Find-Control $updatedPreferences.Elements $largerNames $buttonType
    $isLarger = $larger.Current.Name -eq "$checkMark Larger"
    if ($wasLarger) {
        $larger.GetCurrentPattern($invokePattern).Invoke()
    }
    else {
        $standard = Find-Control $updatedPreferences.Elements $standardNames $buttonType
        $standard.GetCurrentPattern($invokePattern).Invoke()
    }

    $aboutVerified = $null
    if ($RequireAbout) {
        $about = Find-Control $updatedPreferences.Elements 'About Darkboard' $buttonType
        if ($null -eq $about) { throw 'About Darkboard button is missing.' }
        $about.GetCurrentPattern($invokePattern).Invoke()
        $null = Wait-UiTree $processCondition {
            param($elements)
            $names = @($elements | ForEach-Object { $_.Current.Name })
            if (-not ($names -like 'Darkboard*GNU GPL v3')) { 'Darkboard license label' }
            if (-not ($names -contains '#MadeWithSlint')) { 'Slint attribution' }
        }
        $aboutVerified = $true
    }

    $report = [pscustomobject]@{
        AboutVerified = $aboutVerified
        WindowTitle = $preferencesTree.Root.Current.Name
        DescendantCount = $all.Count
        ExpectedNames = $expected
        MediaToggleBefore = $mediaBefore
        MediaToggleAfter = $mediaAfter
        MediaSeekSliderPresent = $true
        MediaSliderCount = $mediaSliders.Count
        AudioSliderPresent = $mediaSliders.Count -ge 2
        MediaSeekSliderEnabled = $mediaSliderEnabled
        MediaPreferenceButtonsPresent = $true
        MediaPinCurrentPresent = $null -ne $pinCurrentPreference
        LauncherFilterPresent = $true
        LauncherTileName = $tileName
        LargerTextBefore = $wasLarger
        LargerTextAfter = $isLarger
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
