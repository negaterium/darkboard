[CmdletBinding()]
param(
    [string]$Executable = "target\x86_64-pc-windows-msvc\release\text-input-spike.exe",
    [string]$Output = "docs\migration\unicode-input-smoke.json",
    [switch]$DashboardSurface,
    [switch]$SelectionEditing,
    [switch]$RequireInteractiveInput
)

$ErrorActionPreference = "Stop"
$executablePath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Executable))
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Executable not found: $executablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

if (-not ("DarkboardUnicodeInputNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardUnicodeInputNative
{
    [StructLayout(LayoutKind.Sequential)]
    public struct Input
    {
        public uint Type;
        public InputUnion Union;
    }

    [StructLayout(LayoutKind.Explicit, Size = 32)]
    public struct InputUnion
    {
        [FieldOffset(0)]
        public KeyboardInput Keyboard;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct KeyboardInput
    {
        public ushort VirtualKey;
        public ushort ScanCode;
        public uint Flags;
        public uint Time;
        public UIntPtr ExtraInfo;
    }

    [DllImport("user32.dll")]
    public static extern uint SendInput(uint count, Input[] inputs, int size);

    [DllImport("user32.dll")]
    private static extern void keybd_event(byte virtualKey, byte scanCode, uint flags, UIntPtr extraInfo);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr handle, int command);

    [DllImport("kernel32.dll")]
    public static extern uint GetCurrentThreadId();

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr handle, IntPtr processId);

    [DllImport("user32.dll")]
    public static extern bool AttachThreadInput(uint sourceThread, uint targetThread, bool attach);

    [DllImport("user32.dll")]
    public static extern IntPtr SetFocus(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();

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

    public static uint SendUnicode(string text)
    {
        var inputs = new Input[text.Length * 2];
        for (var index = 0; index < text.Length; index++)
        {
            inputs[index * 2] = new Input {
                Type = 1,
                Union = new InputUnion { Keyboard = new KeyboardInput { ScanCode = text[index], Flags = 4 } }
            };
            inputs[index * 2 + 1] = new Input {
                Type = 1,
                Union = new InputUnion { Keyboard = new KeyboardInput { ScanCode = text[index], Flags = 4 | 2 } }
            };
        }
        return SendInput((uint)inputs.Length, inputs, Marshal.SizeOf<Input>());
    }

    private static void Key(byte virtualKey, bool up)
    {
        keybd_event(virtualKey, 0, up ? 2u : 0u, UIntPtr.Zero);
    }

    public static uint SendCtrlABackspace()
    {
        Key(0x11, false); // Ctrl down
        Key(0x41, false); // A down
        Key(0x41, true);  // A up
        Key(0x11, true);  // Ctrl up
        Key(0x08, false); // Backspace down
        Key(0x08, true);  // Backspace up
        return 6;
    }

    public static uint SendHomeSelectFive()
    {
        Key(0x24, false); // Home down
        Key(0x24, true);  // Home up
        Key(0xA0, false); // Left Shift down
        for (var index = 0; index < 5; index++)
        {
            Key(0x27, false); // Right down
            Key(0x27, true);  // Right up
        }
        Key(0xA0, true); // Left Shift up
        return 15;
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
            throw "Text-input spike exited before exposing a window (exit code $($process.ExitCode))."
        }
    } while ($process.MainWindowHandle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "Text-input spike did not expose a native window within 15 seconds."
    }

    Start-Sleep -Seconds 2
    $process.Refresh()
    [DarkboardUnicodeInputNative]::Activate($process.MainWindowHandle)
    Start-Sleep -Milliseconds 200
    $foreground = [DarkboardUnicodeInputNative]::IsForeground($process.MainWindowHandle)
    $condition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $process.Id
    )
    $root = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst(
        [System.Windows.Automation.TreeScope]::Children,
        $condition
    )
    if ($null -eq $root) {
        throw "Windows UI Automation returned no text-input root element."
    }
    if ($DashboardSurface) {
        $all = @($root.FindAll(
            [System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.Condition]::TrueCondition
        ))
        $aiButton = $all | Where-Object {
            $_.Current.Name -eq "AI" -and
            $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
        } | Select-Object -First 1
        if ($null -eq $aiButton) {
            throw "Dashboard AI button was not exposed."
        }
        $aiToggle = $aiButton.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
        $aiToggle.Toggle()
        Start-Sleep -Milliseconds 250
    }
    $all = @($root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
    $edit = $all | Where-Object {
        $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit
    } | Select-Object -First 1
    if ($null -eq $edit) {
        throw "No editable TextInput control was exposed."
    }
    $valuePattern = $edit.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
    $initialValue = $valuePattern.Current.Value
    # Build the payload from code points so the probe is independent of the host PowerShell
    # console/code-page encoding. The emoji is represented as a UTF-16 surrogate pair.
    $unicodeText = -join @(
        'A',
        [char]0x03A9,
        [char]0x0416,
        [char]0x6F22,
        [char]0x5B57,
        [char]0xD83D,
        [char]0xDE42,
        'e',
        [char]0x0301
    )
    $keyboardText = -join @(
        'A',
        [char]0x03A9,
        [char]0x0416,
        [char]0x6F22,
        [char]0x5B57,
        'e',
        [char]0x0301
    )
    $records = [pscustomobject]@{
        Surface = if ($DashboardSurface) { "dashboard-ai" } else { "text-input-spike" }
        WindowTitle = $root.Current.Name
        ProcessResponding = $process.Responding
        ForegroundWindow = $foreground
        InputControlFocusable = $edit.Current.IsKeyboardFocusable
        InitialValue = $initialValue
        UnicodeText = $unicodeText
        KeyboardUnicodeText = $keyboardText
        UnicodeInputEventsSent = 0
        ValueAfterInput = $null
        KeyboardValueAfterInput = $null
        KeyboardUnicodeRoundTrip = $false
        ValuePatternUnicodeRoundTrip = $false
        ImeCompositionTested = $false
        SelectionEditingRequested = [bool]$SelectionEditing
        SelectionEditingTested = $false
        DeleteAllRoundTrip = $false
        SelectionReplaceRoundTrip = $false
        EditingValueAfterDelete = $null
        SelectionValueAfterReplace = $null
        InputTestSkipped = $false
        SkipReason = $null
    }

    if (-not $foreground) {
        $records.InputTestSkipped = $true
        $records.SkipReason = "The current desktop did not grant foreground ownership."
        if ($RequireInteractiveInput) {
            throw "Text-input spike could not become the foreground window; Unicode input cannot be tested from the current desktop."
        }
    }
    else {
        $edit.SetFocus()
        Start-Sleep -Milliseconds 100
        $records.UnicodeInputEventsSent = [DarkboardUnicodeInputNative]::SendUnicode($keyboardText)
        Start-Sleep -Milliseconds 500
        $records.KeyboardValueAfterInput = $valuePattern.Current.Value
        $records.KeyboardUnicodeRoundTrip = $records.KeyboardValueAfterInput -eq $keyboardText
        if (-not $records.KeyboardUnicodeRoundTrip) {
            throw "BMP/combining Unicode input round-trip failed: expected '$keyboardText', got '$($records.KeyboardValueAfterInput)'."
        }
        $valuePattern.SetValue($unicodeText)
        Start-Sleep -Milliseconds 250
        $records.ValueAfterInput = $valuePattern.Current.Value
        $records.ValuePatternUnicodeRoundTrip = $records.ValueAfterInput -eq $unicodeText
        if (-not $records.ValuePatternUnicodeRoundTrip) {
            throw "Full Unicode ValuePattern round-trip failed: expected '$unicodeText', got '$($records.ValueAfterInput)'."
        }
        if ($SelectionEditing) {
            $edit.SetFocus()
            $valuePattern.SetValue("alpha beta")
            Start-Sleep -Milliseconds 100
            [void][DarkboardUnicodeInputNative]::SendCtrlABackspace()
            Start-Sleep -Milliseconds 250
            $records.EditingValueAfterDelete = $valuePattern.Current.Value
            $records.DeleteAllRoundTrip = $records.EditingValueAfterDelete -eq ""
            if (-not $records.DeleteAllRoundTrip) {
                throw "Ctrl+A/Backspace editing failed: expected an empty value, got '$($records.EditingValueAfterDelete)'."
            }
            $valuePattern.SetValue("alpha beta")
            Start-Sleep -Milliseconds 100
            [void][DarkboardUnicodeInputNative]::SendHomeSelectFive()
            [void][DarkboardUnicodeInputNative]::SendUnicode("Z")
            Start-Sleep -Milliseconds 250
            $records.SelectionValueAfterReplace = $valuePattern.Current.Value
            $records.SelectionReplaceRoundTrip = $records.SelectionValueAfterReplace -eq "Z beta"
            if (-not $records.SelectionReplaceRoundTrip) {
                throw "Shift+Right selection replacement failed: expected 'Z beta', got '$($records.SelectionValueAfterReplace)'."
            }
            $records.SelectionEditingTested = $true
        }
    }
    $report = $records
}
finally {
    if ($process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
}

$outputPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $Output))
New-Item -ItemType Directory -Force -Path (Split-Path $outputPath) | Out-Null
$report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $outputPath -Encoding utf8
$report | ConvertTo-Json -Depth 6
