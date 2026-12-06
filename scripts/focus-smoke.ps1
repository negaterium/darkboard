param(
    [string]$Executable = "dist\darkboard-poc-telemetry-live.exe",
    [string]$Output = "docs\migration\focus-smoke.json",
    [switch]$RequireForeground
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

if (-not ("DarkboardFocusNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardFocusNative
{
    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr handle, int command);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr handle);

    [DllImport("kernel32.dll")]
    public static extern uint GetCurrentThreadId();

    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr handle, IntPtr processId);

    [DllImport("user32.dll")]
    public static extern bool AttachThreadInput(uint sourceThread, uint targetThread, bool attach);

    [DllImport("user32.dll")]
    public static extern IntPtr SetFocus(IntPtr handle);

    public static bool IsForeground(IntPtr handle)
    {
        return GetForegroundWindow() == handle;
    }

    public static void Activate(IntPtr handle)
    {
        uint currentThread = GetCurrentThreadId();
        IntPtr foreground = GetForegroundWindow();
        uint foregroundThread = GetWindowThreadProcessId(foreground, IntPtr.Zero);
        bool attached = foregroundThread != 0 && foregroundThread != currentThread &&
            AttachThreadInput(currentThread, foregroundThread, true);
        ShowWindow(handle, 9);
        SetForegroundWindow(handle);
        SetFocus(handle);
        if (attached)
        {
            AttachThreadInput(currentThread, foregroundThread, false);
        }
    }
}
"@
}

$process = Start-Process -FilePath $executablePath -WorkingDirectory (Split-Path $executablePath) -PassThru
try {
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $process.Refresh()
        if ($process.HasExited) {
            throw "Dashboard exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)

    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "Dashboard did not expose a native window within 15 seconds."
    }

    Start-Sleep -Seconds 2
    $process.Refresh()
    [DarkboardFocusNative]::Activate($process.MainWindowHandle)
    Start-Sleep -Milliseconds 250
    $foreground = [DarkboardFocusNative]::IsForeground($process.MainWindowHandle)
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($process.MainWindowHandle)
    if ($null -eq $root) {
        throw "Windows UI Automation returned no root element."
    }
    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $buttonType = [System.Windows.Automation.ControlType]::Button
    $launcherName = "Launcher $([char]0x00B7) Utilities"
    $targets = @("Overview", "Media", "Weather", $launcherName, "Hardware", "Home Lab", "Preferences")
    $focusability = foreach ($target in $targets) {
        $element = $all | Where-Object {
            $_.Current.Name -eq $target -and $_.Current.ControlType -eq $buttonType
        } | Select-Object -First 1
        if ($null -eq $element) {
            throw "Focusable control not found: $target"
        }
        [pscustomobject]@{
            Name = $target
            IsKeyboardFocusable = $element.Current.IsKeyboardFocusable
            HasKeyboardFocus = $element.Current.HasKeyboardFocus
        }
    }
    $preferences = $all | Where-Object {
        $_.Current.Name -eq "Preferences" -and
        $_.Current.ControlType -eq $buttonType
    } | Select-Object -First 1
    if ($null -eq $preferences) {
        throw "Preferences button was not exposed."
    }
    $preferences.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Start-Sleep -Milliseconds 150
    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $checkMark = [char]0x2713
    $largerNames = @("Larger", "$checkMark Larger")
    $larger = $all | Where-Object {
        $_.Current.Name -in $largerNames -and
        $_.Current.ControlType -eq $buttonType
    } | Select-Object -First 1
    if ($null -eq $larger) {
        throw "Larger text size button was not exposed."
    }
    $focusability += [pscustomobject]@{
        Name = "Larger"
        IsKeyboardFocusable = $larger.Current.IsKeyboardFocusable
        HasKeyboardFocus = $larger.Current.HasKeyboardFocus
    }
    if (-not $foreground) {
        if ($RequireForeground) {
            throw "Dashboard could not become the foreground window; keyboard focus cannot be tested from the current desktop."
        }
        $report = [pscustomobject]@{
            WindowTitle = $root.Current.Name
            ProcessResponding = $process.Responding
            ForegroundWindow = $false
            FocusTestSkipped = $true
            SkipReason = "The current desktop did not grant foreground ownership."
            FocusedControlCount = 0
            FocusableControlCount = $focusability.Count
            Controls = $focusability
        }
    }
    else {
        $records = [System.Collections.Generic.List[object]]::new()
        foreach ($target in $targets) {
            $element = $all | Where-Object {
                $_.Current.Name -eq $target -and $_.Current.ControlType -eq $buttonType
            } | Select-Object -First 1
            if ($null -eq $element) {
                throw "Focusable control not found: $target"
            }
            $element.SetFocus()
            Start-Sleep -Milliseconds 75
            $records.Add([pscustomobject]@{
                Name = $target
                IsKeyboardFocusable = $element.Current.IsKeyboardFocusable
                HasKeyboardFocus = $element.Current.HasKeyboardFocus
            })
            if (-not $element.Current.HasKeyboardFocus) {
                $focused = [System.Windows.Automation.AutomationElement]::FocusedElement
                $focusedName = if ($null -eq $focused) { "<none>" } else { $focused.Current.Name }
                throw "Control did not receive keyboard focus: $target (keyboardFocusable=$($element.Current.IsKeyboardFocusable), focused=$focusedName)"
            }
        }

        $larger.SetFocus()
        Start-Sleep -Milliseconds 75
        if (-not $larger.Current.HasKeyboardFocus) {
            throw "Larger text size button did not receive keyboard focus."
        }
        $records.Add([pscustomobject]@{
            Name = "Larger"
            HasKeyboardFocus = $larger.Current.HasKeyboardFocus
        })

        $report = [pscustomobject]@{
            WindowTitle = $root.Current.Name
            ProcessResponding = $process.Responding
            ForegroundWindow = $true
            FocusTestSkipped = $false
            FocusedControlCount = $records.Count
            FocusableControlCount = $focusability.Count
            Controls = $records
        }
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
