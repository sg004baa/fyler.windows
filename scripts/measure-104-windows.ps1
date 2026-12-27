#Requires -Version 7.4
[CmdletBinding(DefaultParameterSetName='Capture')]
param(
    [Parameter(ParameterSetName='Capture')][switch] $DisposableVm,
    [Parameter(ParameterSetName='Capture')][ValidateSet(100,100000)][int] $Count = 100,
    [Parameter(ParameterSetName='Capture')][ValidateRange(1,31)][int] $Runs = 1,
    [Parameter(ParameterSetName='Capture')][ValidateSet(1,2)][int] $WindowCount = 1,
    [Parameter(ParameterSetName='Capture')][ValidateSet('Shown','Minimized')][string] $WindowState = 'Shown',
    [Parameter(ParameterSetName='Capture')][ValidateRange(5,600)][int] $Seconds = 60,
    [Parameter(ParameterSetName='Analyze',Mandatory)][string] $Analyze,
    [Parameter(ParameterSetName='SelfTest',Mandatory)][switch] $SelfTest
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# No missing observation is zero. Show the denominator and leave a metric
# blank when the measurement does not exist. p95 uses nearest rank, not interpolation.
function Measure-Trials([object[]] $Rows, [string] $Key) {
    $values = @(
        foreach ($row in $Rows) {
            $text = [string]$row.$Key
            if ($row.Status -ne 'complete' -or [string]::IsNullOrWhiteSpace($text)) { continue }
            $n = [double]::Parse($text,[Globalization.NumberStyles]::Float,[Globalization.CultureInfo]::InvariantCulture)
            if (-not [double]::IsFinite($n) -or $n -lt 0) { throw "Invalid $Key" }
            $n
        }
    )
    [Array]::Sort($values)
    $n = $values.Count
    [pscustomobject]@{
        metric = $Key; trials = $Rows.Count; observed = $n; missing = $Rows.Count - $n
        median = if ($n) { ($values[[int][math]::Floor(($n-1)/2)] + $values[[int][math]::Floor($n/2)])/2 }
        p95 = if ($n) { $values[[int][math]::Ceiling(.95 * $n)-1] }
        maximum = if ($n) { $values[$n-1] }
    }
}
function Test-WindowCondition([object] $Sample, [int] $Count, [string] $State) {
    if ($Sample.Total -ne $Count) { return $false }
    if ($State -eq 'Minimized') { return $Sample.Minimized -eq $Count }
    return $Sample.Shown -eq $Count
}
if ($SelfTest) {
    $samples = @(20..1 | ForEach-Object { [pscustomobject]@{Status='complete';value=$_} })
    $samples += [pscustomobject]@{Status='incomplete';value='1234'}
    $samples += [pscustomobject]@{Status='complete';value=$null}
    $r = Measure-Trials $samples value
    if ($r.observed -ne 20 -or $r.missing -ne 2 -or $r.median -ne 10.5 -or $r.p95 -ne 19 -or $r.maximum -ne 20) { throw 'Distribution error' }
    if ($null -ne (Measure-Trials @($samples[-1]) value).p95) { throw 'Missing observation was counted' }
    if ((Measure-Trials @($samples[0]) value).median -ne 20) { throw 'Single observation error' }
    $two = [pscustomobject]@{Total=2;Shown=2;Minimized=0}
    $mixed = [pscustomobject]@{Total=2;Shown=1;Minimized=1}
    if (-not (Test-WindowCondition $two 2 Shown) -or (Test-WindowCondition $two 1 Shown) -or
        (Test-WindowCondition $mixed 2 Shown) -or (Test-WindowCondition $mixed 2 Minimized)) {
        throw 'Invalid window condition accepted'
    }
    $min = [pscustomobject]@{Total=2;Shown=0;Minimized=2}
    if (-not (Test-WindowCondition $min 2 Minimized)) { throw 'Minimized pair was not accepted' }
    'Summary checks passed; no Windows performance measurement.'
    return
}
if ($Analyze) {
    $rows = @(Import-Csv -LiteralPath $Analyze)
    if (-not $rows.Count) { throw 'Missing trial records' }
    $fields = @('Condition','BuildSha256','Count')
    if ($rows[0].PSObject.Properties['ExpectedWindowCount']) { $fields += @('ExpectedWindowCount','WindowState') }
    foreach ($group in ($rows | Group-Object -Property $fields)) {
        foreach ($metric in 'ObservedHwndMs','InputPresentMs','FirstInteractiveMs','SampledPeakPrivateBytes','SampledPeakHandles') {
            $value = Measure-Trials $group.Group $metric
            $value | Select-Object @{n='group';e={$group.Name}},*
        }
    }
    return
}

if (-not $IsWindows -or -not $DisposableVm) {
    throw 'Use a clean, disposable Windows VM and specify -DisposableVm.'
}
$who = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($who.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Use a standard user.' }
if (Get-Process -Name fyler -ErrorAction SilentlyContinue) { throw 'An instance is already running.' }
foreach ($root in $env:APPDATA,$env:LOCALAPPDATA) {
    if (Test-Path -LiteralPath (Join-Path $root fyler)) { throw 'Not a clean account' }
}
# Query-only; do not create, focus, minimize, close or message any HWND.
# Match this PID's unowned product windows, not IME/other owned popups.
if (-not ('FylerTrialWindows' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class FylerTrialWindows {
    public struct Snapshot {
        public int Total, Shown, Minimized;
    }
    private delegate bool Visit(IntPtr hwnd, IntPtr arg);
    [DllImport("user32.dll", ExactSpelling = true, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool EnumWindows(Visit callback, IntPtr arg);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", ExactSpelling = true)]
    private static extern IntPtr GetWindow(IntPtr hwnd, uint command);
    [DllImport("user32.dll", ExactSpelling = true, CharSet = CharSet.Unicode)]
    private static extern int GetWindowTextW(IntPtr hwnd, StringBuilder buffer, int count);
    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool IsIconic(IntPtr hwnd);
    public static Snapshot Read(uint pid) {
        Snapshot result = new Snapshot();
        if (!EnumWindows((hwnd, arg) => {
            uint ownerPid;
            GetWindowThreadProcessId(hwnd, out ownerPid);
            // GW_OWNER=4. The scanning process must not inspect other PIDs' titles.
            if (ownerPid != pid || GetWindow(hwnd, 4) != IntPtr.Zero) return true;
            var title = new StringBuilder(128);
            if (GetWindowTextW(hwnd, title, title.Capacity) <= 0) return true;
            string label = title.ToString();
            if (label != "fyler" && label != "fyler · Workspace 2") return true;
            result.Total++;
            if (IsIconic(hwnd)) result.Minimized++;
            else if (IsWindowVisible(hwnd)) result.Shown++;
            return true;
        }, IntPtr.Zero)) throw new Win32Exception(Marshal.GetLastWin32Error());
        return result;
    }
}
'@
}
$repo = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $repo 'target\x86_64-pc-windows-msvc\release\fyler.exe'
$binary = (Get-FileHash -LiteralPath $exe).Hash
$nvim = if ($env:FYLER_NVIM_EXE) { (Resolve-Path -LiteralPath $env:FYLER_NVIM_EXE).Path } else { (Get-Command nvim.exe -CommandType Application).Source }
$commit = & git -C $repo rev-parse HEAD
if ($LASTEXITCODE) { throw 'No Git revision' }
$diff = & git -C $repo status --porcelain
if ($LASTEXITCODE -or $diff) { throw 'Use a clean checkout and match the executable hash to verification.txt.' }
$dir = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP "fyler-104-perf-$([guid]::NewGuid())")).FullName
$tree = (New-Item -ItemType Directory -Path (Join-Path $dir '日本語 folder')).FullName
$raw = Join-Path $dir 'resources.csv'
$windowLog = Join-Path $dir 'windows.csv'
$trials = Join-Path $dir 'trials.csv'
Write-Host "Evidence directory: $dir"
@{
    GitHead=$commit; Lock=(Get-FileHash -LiteralPath (Join-Path $repo 'Cargo.lock')).Hash
    BuildSha256=$binary; NvimSha256=(Get-FileHash -LiteralPath $nvim).Hash
    Windows=[Environment]::OSVersion.Version.ToString(); CPU=$env:PROCESSOR_IDENTIFIER
    Count=$Count; Runs=$Runs; Seconds=$Seconds; ExpectedWindowCount=$WindowCount; WindowState=$WindowState; Pattern='資料-{0:D6}.txt'; FileBytes=0
    Limits='ObservedHwndMs is polling time only. First run has unknown OS cache. No frame, input or GPU timing inferred.'
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dir manifest.json)
for ($i=0; $i -lt $Count; $i++) {
    [IO.File]::Open((Join-Path $tree ('資料-{0:D6}.txt' -f $i)),[IO.FileMode]::CreateNew).Dispose()
}

# Only descend from this trial's PID. A process can exit between queries; keep
# the raw observations and never terminate a process to finish a trial.
function Get-Sample([Diagnostics.Process] $Root,[int] $Trial,[long] $Elapsed) {
    $queue = [Collections.Generic.Queue[Diagnostics.Process]]::new()
    $queue.Enqueue($Root)
    $seen = @{}
    while ($queue.Count) {
        $item = $queue.Dequeue()
        if ($seen.ContainsKey($item.Id)) { continue }
        $seen[$item.Id] = $true
        try {
            $item.Refresh()
            if ($item.HasExited) { continue }
            $born = $item.StartTime
            [pscustomobject]@{
                trial=$Trial; elapsedMs=$Elapsed; utc=[DateTime]::UtcNow.ToString('o')
                pid=$item.Id; process=$item.ProcessName; cpuMs=[long]$item.TotalProcessorTime.TotalMilliseconds
                privateBytes=$item.PrivateMemorySize64; workingBytes=$item.WorkingSet64; handles=$item.HandleCount
            }
            foreach ($child in (Get-CimInstance Win32_Process -Property ProcessId,CreationDate -Filter "ParentProcessId=$($item.Id)")) {
                if ($child.CreationDate -lt $born) { continue }
                $p = Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue
                if ($p -and [math]::Abs(($p.StartTime - $child.CreationDate).TotalMilliseconds) -lt 10) { $queue.Enqueue($p) }
            }
        } catch [InvalidOperationException] { if (-not $item.HasExited) { throw } }
    }
}
$previous = @{}
foreach ($key in 'FYLER_CONFIG_DIR','FYLER_NVIM_EXE','FYLER_UNDO_DIR','XDG_CONFIG_HOME','XDG_STATE_HOME') {
    $previous[$key] = [Environment]::GetEnvironmentVariable($key,'Process')
}
try {
    $env:FYLER_CONFIG_DIR = Join-Path $dir settings
    $env:FYLER_UNDO_DIR = Join-Path $dir undo
    $env:XDG_CONFIG_HOME = Join-Path $dir config
    $env:XDG_STATE_HOME = Join-Path $dir state
    $env:FYLER_NVIM_EXE = $nvim
    for ($run=1; $run -le $Runs; $run++) {
        if (Get-Process -Name fyler -ErrorAction SilentlyContinue) { throw 'Existing process; not a fresh launch.' }
        Write-Host "Trial $run of $Runs. Leave the desktop open until prompted."
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $app = Start-Process -FilePath $exe -WorkingDirectory $tree -ArgumentList ('"{0}"' -f $tree) -PassThru
        $hwnd = $null
        while (-not $app.HasExited -and $clock.Elapsed.TotalSeconds -lt 60) {
            $app.Refresh()
            if ($app.MainWindowHandle -ne [IntPtr]::Zero) { $hwnd = $clock.ElapsedMilliseconds; break }
            Start-Sleep -Milliseconds 15
        }
        $peak = $null
        $handles = $null
        $status = 'incomplete'
        $windowReady = $null
        $observed = $null
        if ($null -ne $hwnd) {
            if ($WindowCount -eq 2) { Write-Host 'In fyler: Ctrl+T, then :FylerMoveWindow. Keep both windows open.' }
            if ($WindowState -eq 'Minimized') { Write-Host 'Minimize each fyler window normally and wait for the sampler.' }
            $setupUntil = $clock.Elapsed.TotalSeconds + 90
            while (-not $app.HasExited -and $clock.Elapsed.TotalSeconds -lt $setupUntil) {
                $observed = [FylerTrialWindows]::Read([uint32]$app.Id)
                if (Test-WindowCondition $observed $WindowCount $WindowState) {
                    $windowReady = $clock.ElapsedMilliseconds
                    break
                }
                Start-Sleep -Milliseconds 200
            }
        }
        if ($null -ne $windowReady) {
            Write-Host "Sampling $WindowCount $WindowState window(s). Keep the window state unchanged for $Seconds seconds."
            $blocked = $false
            $until = $clock.Elapsed.TotalSeconds + $Seconds
            while (-not $app.HasExited -and $clock.Elapsed.TotalSeconds -lt $until) {
                $observed = [FylerTrialWindows]::Read([uint32]$app.Id)
                [pscustomobject]@{
                    trial=$run;elapsedMs=$clock.ElapsedMilliseconds;pid=$app.Id
                    total=$observed.Total;shown=$observed.Shown;minimized=$observed.Minimized
                } | Export-Csv -LiteralPath $windowLog -Append -NoTypeInformation
                if (-not (Test-WindowCondition $observed $WindowCount $WindowState)) { $blocked = $true; break }
                $sample = @(Get-Sample $app $run $clock.ElapsedMilliseconds)
                if (-not $sample.Count) { $blocked = $true; break }
                $sample | Export-Csv -LiteralPath $raw -Append -NoTypeInformation
                $peak = [math]::Max([long]$peak,[long]($sample | Measure-Object privateBytes -Sum).Sum)
                $handles = [math]::Max([long]$handles,[long]($sample | Measure-Object handles -Sum).Sum)
                Start-Sleep -Seconds 1
            }
            if (-not $blocked -and -not $app.HasExited -and $null -ne $peak -and $clock.Elapsed.TotalSeconds -ge $until) {
                Write-Host "Restore minimized windows if needed and close trial $run normally within 90 seconds. Closing one window may rejoin its tabs; close the remaining window after that. Do not force quit."
                if ($app.WaitForExit(90000) -and $app.ExitCode -eq 0) { $status='complete' }
            }
        }
        [pscustomobject]@{
            Trial=$run; Condition=if ($run -eq 1) {'first-unknown-cache'} else {'warm'}
            BuildSha256=$binary; Count=$Count; ExpectedWindowCount=$WindowCount; WindowState=$WindowState
            ObservedWindowCount=if ($null -ne $observed) { $observed.Total }
            WindowReadyMs=$windowReady; Status=$status; ObservedHwndMs=$hwnd
            InputPresentMs=$null; FirstInteractiveMs=$null; SampledPeakPrivateBytes=$peak; SampledPeakHandles=$handles
        } | Export-Csv -LiteralPath $trials -Append -NoTypeInformation
        if ($status -ne 'complete') { throw 'Incomplete trial. Leave the evidence intact; close any remaining test windows normally.' }
    }
} finally {
    foreach ($key in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($key,$previous[$key],'Process')
    }
}
Write-Host "Raw samples: $raw; window samples: $windowLog; trials: $trials. Use -Analyze with trials.csv."
