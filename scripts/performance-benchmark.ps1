[CmdletBinding()]
param(
    [string]$BaselineExecutable = "",
    [string]$CandidateExecutable = "",
    [string]$Executable = "",
    [string]$OutputDirectory = "dist\perf",
    [int]$WarmupSeconds = 120,
    [int]$PhaseSeconds = 45,
    [int]$Repeats = 3,
    [int]$IntervalMilliseconds = 1000
)

$ErrorActionPreference = "Stop"
if ($WarmupSeconds -lt 0 -or $PhaseSeconds -lt 5 -or $Repeats -lt 1 -or $IntervalMilliseconds -lt 250) {
    throw "WarmupSeconds must be non-negative; PhaseSeconds must be at least 5; Repeats must be at least 1; IntervalMilliseconds must be at least 250."
}

$artifacts = [System.Collections.Generic.List[object]]::new()
if (-not [string]::IsNullOrWhiteSpace($Executable)) {
    $artifacts.Add([pscustomobject]@{ Name = "single"; Path = $Executable })
}
if (-not [string]::IsNullOrWhiteSpace($BaselineExecutable)) {
    $artifacts.Add([pscustomobject]@{ Name = "baseline"; Path = $BaselineExecutable })
}
if (-not [string]::IsNullOrWhiteSpace($CandidateExecutable)) {
    $artifacts.Add([pscustomobject]@{ Name = "candidate"; Path = $CandidateExecutable })
}
if ($artifacts.Count -eq 0) {
    throw "Provide -Executable, -BaselineExecutable, or -CandidateExecutable."
}

$projectRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$outputRoot = [System.IO.Path]::GetFullPath((Join-Path $projectRoot $OutputDirectory))
New-Item -ItemType Directory -Force -Path $outputRoot | Out-Null

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if (-not ("DarkboardPerformanceNative" -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class DarkboardPerformanceNative
{
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr handle, uint message, IntPtr wparam, IntPtr lparam);

    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr handle, int command);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr handle);

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr handle, out Rect rect);

    [DllImport("user32.dll")]
    public static extern bool GetClientRect(IntPtr handle, out Rect rect);

    [DllImport("user32.dll")]
    public static extern uint GetDpiForWindow(IntPtr handle);

    [DllImport("kernel32.dll")]
    private static extern IntPtr OpenThread(uint access, bool inherit, uint threadId);

    [DllImport("kernel32.dll")]
    private static extern int GetThreadDescription(IntPtr thread, out IntPtr description);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr pointer);

    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);

    [StructLayout(LayoutKind.Sequential)]
    public struct Rect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    public static string ThreadName(int threadId)
    {
        IntPtr handle = OpenThread(0x800, false, (uint)threadId);
        if (handle == IntPtr.Zero) return "";
        try
        {
            IntPtr text;
            if (GetThreadDescription(handle, out text) != 0 || text == IntPtr.Zero) return "";
            try { return Marshal.PtrToStringUni(text) ?? ""; }
            finally { LocalFree(text); }
        }
        finally { CloseHandle(handle); }
    }
}
"@
}

function Get-Tree {
    param([System.Windows.Automation.AutomationElement]$Root)
    @($Root.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ))
}

function Select-Tab {
    param(
        [System.Windows.Automation.AutomationElement]$Root,
        [string]$Name
    )
    $button = Get-Tree $Root |
        Where-Object {
            $_.Current.Name -eq $Name -and
            $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
        } |
        Select-Object -First 1
    if ($null -eq $button) {
        throw "Could not find tab button '$Name'."
    }
    $toggle = $button.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    if ($toggle.Current.ToggleState.ToString() -ne "On") {
        $toggle.Toggle()
    }
    Start-Sleep -Milliseconds 750
    $button = Get-Tree $Root |
        Where-Object {
            $_.Current.Name -eq $Name -and
            $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button
        } |
        Select-Object -First 1
    if ($null -eq $button) {
        throw "Tab button '$Name' disappeared after selection."
    }
    $toggle = $button.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    if ($toggle.Current.ToggleState.ToString() -ne "On") {
        throw "Tab '$Name' was not selected."
    }
}

function Wait-DashboardProcess {
    param([string]$Path)
    $workingDirectory = Split-Path -Parent $Path
    $isolatedRoot = Join-Path $env:TEMP ("darkboard-perf-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $isolatedRoot | Out-Null
    $envBlock = @{
        LOCALAPPDATA = $isolatedRoot
        USERNAME = "Darkboard-Perf-" + [guid]::NewGuid().ToString("N")
        DARKBOARD_CODEX_EXECUTABLE = Join-Path $isolatedRoot "disabled-codex.exe"
        DARKBOARD_COPILOT_EXECUTABLE = Join-Path $isolatedRoot "disabled-copilot.exe"
    }
    $oldEnvironment = @{}
    foreach ($name in $envBlock.Keys) {
        $oldEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
        [Environment]::SetEnvironmentVariable($name, $envBlock[$name], "Process")
    }
    try {
        $process = Start-Process -FilePath $Path -WorkingDirectory $workingDirectory -PassThru
        $deadline = (Get-Date).AddSeconds(20)
        $handle = [IntPtr]::Zero
        do {
            Start-Sleep -Milliseconds 100
            $process.Refresh()
            if ($process.HasExited) {
                throw "Test process exited before exposing a window (exit code $($process.ExitCode))."
            }
            $candidate = $process.MainWindowHandle
            if ($candidate -ne [IntPtr]::Zero) {
                $rect = [DarkboardPerformanceNative+Rect]::new()
                if ([DarkboardPerformanceNative]::GetWindowRect($candidate, [ref]$rect) -and
                    ($rect.Right - $rect.Left) -gt 200 -and ($rect.Bottom - $rect.Top) -gt 200) {
                    $handle = $candidate
                }
            }
        } while ($handle -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
        if ($handle -eq [IntPtr]::Zero) {
            throw "Test process did not expose a dashboard-sized window within 20 seconds."
        }
        return [pscustomobject]@{
            Process = $process
            Handle = $handle
            IsolatedRoot = $isolatedRoot
            OldEnvironment = $oldEnvironment
            FixtureProfile = [pscustomobject]@{
                LocalAppData = $isolatedRoot
                Username = $envBlock.USERNAME
                CodexExecutable = $envBlock.DARKBOARD_CODEX_EXECUTABLE
                CopilotExecutable = $envBlock.DARKBOARD_COPILOT_EXECUTABLE
                ProviderProcessesIncluded = $false
            }
        }
    } catch {
        foreach ($name in $envBlock.Keys) {
            [Environment]::SetEnvironmentVariable($name, $oldEnvironment[$name], "Process")
        }
        Remove-Item -LiteralPath $isolatedRoot -Recurse -Force -ErrorAction SilentlyContinue
        throw
    }
}

function Stop-DashboardProcess {
    param($Session)
    try {
        if ($Session.Process -and -not $Session.Process.HasExited) {
            Stop-Process -Id $Session.Process.Id -Force
            $Session.Process.WaitForExit()
        }
    } finally {
        foreach ($name in $Session.OldEnvironment.Keys) {
            [Environment]::SetEnvironmentVariable($name, $Session.OldEnvironment[$name], "Process")
        }
        Remove-Item -LiteralPath $Session.IsolatedRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Get-DashboardMetadata {
    param(
        [System.Windows.Automation.AutomationElement]$Root,
        [IntPtr]$Handle
    )
    $windowRect = [DarkboardPerformanceNative+Rect]::new()
    $clientRect = [DarkboardPerformanceNative+Rect]::new()
    [void][DarkboardPerformanceNative]::GetWindowRect($Handle, [ref]$windowRect)
    [void][DarkboardPerformanceNative]::GetClientRect($Handle, [ref]$clientRect)
    $larger = Get-Tree $Root |
        Where-Object {
            $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button -and
            $_.Current.Name -in @("Larger", "$([char]0x2713) Larger")
        } |
        Select-Object -First 1
    [pscustomobject]@{
        Dpi = [DarkboardPerformanceNative]::GetDpiForWindow($Handle)
        WindowWidth = $windowRect.Right - $windowRect.Left
        WindowHeight = $windowRect.Bottom - $windowRect.Top
        ClientWidth = $clientRect.Right - $clientRect.Left
        ClientHeight = $clientRect.Bottom - $clientRect.Top
        TextPreset = if ($null -ne $larger -and $larger.Current.Name.StartsWith("$([char]0x2713)")) { "larger" } else { "default" }
    }
}

function Get-ResourceSnapshot {
    param(
        [System.Diagnostics.Process]$Process,
        [System.Diagnostics.Stopwatch]$Clock
    )
    $Process.Refresh()
    $threads = @{}
    foreach ($thread in $Process.Threads) {
        try { $threads[[int]$thread.Id] = $thread.TotalProcessorTime.TotalSeconds } catch {}
    }
    [pscustomobject]@{
        AtSeconds = $Clock.Elapsed.TotalSeconds
        CpuSeconds = $Process.TotalProcessorTime.TotalSeconds
        Threads = $threads
        WorkingSetMiB = [math]::Round($Process.WorkingSet64 / 1MB, 2)
        PrivateMiB = [math]::Round($Process.PrivateMemorySize64 / 1MB, 2)
        ThreadCount = $threads.Count
        Handles = $Process.HandleCount
    }
}

function Measure-Phase {
    param(
        [string]$Name,
        [int]$Seconds,
        [int]$IntervalMs,
        $Session,
        [int]$Repeat,
        [System.Diagnostics.Stopwatch]$Clock
    )
    $samples = [System.Collections.Generic.List[object]]::new()
    $start = Get-ResourceSnapshot $Session.Process $Clock
    $samples.Add($start)
    $deadline = $Clock.Elapsed.TotalSeconds + $Seconds
    while ($Clock.Elapsed.TotalSeconds -lt $deadline) {
        $remaining = $deadline - $Clock.Elapsed.TotalSeconds
        Start-Sleep -Milliseconds ([math]::Max(1, [int]([math]::Min($IntervalMs, $remaining * 1000))))
        $samples.Add((Get-ResourceSnapshot $Session.Process $Clock))
    }
    $finish = $samples[$samples.Count - 1]
    $wall = [math]::Max(0.001, $finish.AtSeconds - $start.AtSeconds)
    $cpuPercent = 100.0 * ($finish.CpuSeconds - $start.CpuSeconds) / $wall
    $hotThreads = [System.Collections.Generic.List[object]]::new()
    foreach ($id in $finish.Threads.Keys) {
        if ($start.Threads.ContainsKey($id)) {
            $cpuMs = 1000.0 * ($finish.Threads[$id] - $start.Threads[$id])
            if ($cpuMs -ge 1.0) {
                $hotThreads.Add([pscustomobject]@{
                    Id = $id
                    Name = [DarkboardPerformanceNative]::ThreadName($id)
                    CpuMs = [math]::Round($cpuMs, 1)
                })
            }
        }
    }
    $row = [pscustomobject]@{
        Phase = $Name
        Repeat = $Repeat
        Seconds = [math]::Round($wall, 2)
        CpuPercentOfOneCore = [math]::Round($cpuPercent, 3)
        WorkingSetMiB = [math]::Round($finish.WorkingSetMiB, 2)
        PrivateMiB = [math]::Round($finish.PrivateMiB, 2)
        PrivateMiBMin = [math]::Round((($samples | Measure-Object -Property PrivateMiB -Minimum).Minimum), 2)
        PrivateMiBMax = [math]::Round((($samples | Measure-Object -Property PrivateMiB -Maximum).Maximum), 2)
        ThreadCount = $finish.ThreadCount
        Handles = $finish.Handles
        SampleCount = $samples.Count
        HotThreads = @($hotThreads | Sort-Object CpuMs -Descending | Select-Object -First 12)
        Samples = @($samples | Select-Object AtSeconds, WorkingSetMiB, PrivateMiB, ThreadCount, Handles)
    }
    Write-Host ($row | Select-Object Phase, Repeat, Seconds, CpuPercentOfOneCore, WorkingSetMiB, PrivateMiB, ThreadCount, Handles | ConvertTo-Json -Compress)
    return $row
}

function Invoke-Artifact {
    param($Artifact)
    $path = [System.IO.Path]::GetFullPath((Join-Path $projectRoot $Artifact.Path))
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Executable not found: $path"
    }
    $session = Wait-DashboardProcess $path
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    $phaseRows = [System.Collections.Generic.List[object]]::new()
    try {
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($session.Handle)
        $metadata = Get-DashboardMetadata $root $session.Handle
        Select-Tab $root "Overview"
        if ($WarmupSeconds -gt 0) {
            Write-Host "$($Artifact.Name): warming up for $WarmupSeconds seconds..."
            Start-Sleep -Seconds $WarmupSeconds
        }
        $phases = @("Overview", "Hardware", "AI", "Overview")
        for ($repeat = 1; $repeat -le $Repeats; $repeat++) {
            foreach ($tab in $phases) {
                Select-Tab $root $tab
                $phaseRows.Add((Measure-Phase $tab $PhaseSeconds $IntervalMilliseconds $session $repeat $clock))
            }
        }
        if (-not [DarkboardPerformanceNative]::PostMessage($session.Handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) {
            throw "WM_CLOSE could not be posted to the test dashboard."
        }
        $hiddenDeadline = (Get-Date).AddSeconds(8)
        do {
            Start-Sleep -Milliseconds 100
        } while ([DarkboardPerformanceNative]::IsWindowVisible($session.Handle) -and (Get-Date) -lt $hiddenDeadline)
        if ([DarkboardPerformanceNative]::IsWindowVisible($session.Handle)) {
            throw "The dashboard did not enter the hidden tray state."
        }
        for ($repeat = 1; $repeat -le $Repeats; $repeat++) {
            $phaseRows.Add((Measure-Phase "TrayHidden" $PhaseSeconds $IntervalMilliseconds $session $repeat $clock))
        }
        [void][DarkboardPerformanceNative]::ShowWindow($session.Handle, 9)
        [void][DarkboardPerformanceNative]::SetForegroundWindow($session.Handle)
        $visibleDeadline = (Get-Date).AddSeconds(8)
        do {
            Start-Sleep -Milliseconds 100
        } while (-not [DarkboardPerformanceNative]::IsWindowVisible($session.Handle) -and (Get-Date) -lt $visibleDeadline)
        if (-not [DarkboardPerformanceNative]::IsWindowVisible($session.Handle)) {
            throw "The dashboard did not reopen from the tray state."
        }
        [pscustomobject]@{
            Name = $Artifact.Name
            Executable = $Artifact.Path
            ExecutablePath = $path
            ExecutableSha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
            Metadata = $metadata
            FixtureProfile = $session.FixtureProfile
            Phases = @($phaseRows)
        }
    } finally {
        Stop-DashboardProcess $session
    }
}

$revision = (& git -C $projectRoot rev-parse --verify HEAD 2>$null | Out-String).Trim()
if ([string]::IsNullOrWhiteSpace($revision)) { $revision = "unavailable" }
$diffPath = Join-Path $env:TEMP ("darkboard-performance-diff-" + [guid]::NewGuid().ToString("N") + ".patch")
try {
    $gitErrorAction = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & git -C $projectRoot diff --binary HEAD --output=$diffPath 2>$null
    } finally {
        $ErrorActionPreference = $gitErrorAction
    }
    $diffSha256 = if (Test-Path -LiteralPath $diffPath) { (Get-FileHash -LiteralPath $diffPath -Algorithm SHA256).Hash } else { "unavailable" }
} finally {
    Remove-Item -LiteralPath $diffPath -Force -ErrorAction SilentlyContinue
}
$workingTreeStatus = (& git -C $projectRoot status --short 2>$null | Out-String).Trim()
$osCaption = try { (Get-CimInstance Win32_OperatingSystem -ErrorAction Stop).Caption } catch { [Environment]::OSVersion.VersionString }
$features = "renderer-software,home-platform,ai-local,telemetry-live,gpu-adapters-live,process-live,io-live,drive-live,weather-live,media-live,lab-live,shell-live,hook-live,codex-live,copilot-live"
$runId = Get-Date -Format "yyyyMMdd-HHmmss"
$results = [System.Collections.Generic.List[object]]::new()
try {
    foreach ($artifact in $artifacts) {
        $results.Add((Invoke-Artifact $artifact))
    }
    $report = [pscustomobject]@{
        GeneratedAtUtc = [DateTime]::UtcNow.ToString("o")
        SourceRevision = $revision
        WorkingTreeDiffSha256 = $diffSha256
        WorkingTreeStatus = $workingTreeStatus
        Renderer = "software"
        Features = $features
        OperatingSystem = $osCaption
        LogicalCpus = [Environment]::ProcessorCount
        FixturePolicy = "isolated LOCALAPPDATA/USERNAME; Codex and Copilot executables point to disabled paths; child provider processes excluded"
        WarmupSeconds = $WarmupSeconds
        PhaseSeconds = $PhaseSeconds
        Repeats = $Repeats
        IntervalMilliseconds = $IntervalMilliseconds
        Artifacts = @($results)
    }
    $outputPath = Join-Path $outputRoot "performance-$runId.json"
    $report | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $outputPath -Encoding utf8
    Write-Output "Performance report: $outputPath"
    $report | ConvertTo-Json -Depth 4
} finally {
    # Any process owned by this script is stopped by Invoke-Artifact's finally block.
}
