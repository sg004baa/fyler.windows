param(
    [Parameter(Mandatory)] [string] $Executable,
    [Parameter(Mandatory)] [string] $EvidenceDirectory,
    [ValidateRange(5, 300)] [int] $Seconds = 60
)
$ErrorActionPreference = 'Stop'
$exe = (Get-Item -LiteralPath $Executable).FullName
$evidence = (New-Item -ItemType Directory -Path $EvidenceDirectory).FullName
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Phase0IdleWindow {
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr window, int state);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr window);
}
'@
$env:FYLER_PHASE0_GUI_SMOKE = ''
$stdout = Join-Path $evidence 'gui.out'
$stderr = Join-Path $evidence 'gui.err'
$p = Start-Process -FilePath $exe -WindowStyle Normal -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
try {
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        Start-Sleep -Milliseconds 100
        $p.Refresh()
        $window = $p.MainWindowHandle
    } until ($window -ne 0 -or $p.HasExited -or [DateTime]::UtcNow -ge $deadline)
    if ($window -eq 0 -or $p.HasExited) { throw "No window from $exe" }
    $results = foreach ($case in @(
        @{Name='visible';Show=4;Visible=$true;Iconic=$false},
        @{Name='hidden';Show=0;Visible=$false;Iconic=$false},
        @{Name='minimized';Show=7;Visible=$true;Iconic=$true}
    )) {
        $null = [Phase0IdleWindow]::ShowWindowAsync($window, $case.Show)
        Start-Sleep -Seconds 2
        if ([Phase0IdleWindow]::IsWindowVisible($window) -ne $case.Visible -or
            [Phase0IdleWindow]::IsIconic($window) -ne $case.Iconic) {
            throw "Window did not enter $($case.Name)"
        }
        $p.Refresh()
        $cpu = $p.TotalProcessorTime.TotalMilliseconds
        $clock = [Diagnostics.Stopwatch]::StartNew()
        Start-Sleep -Seconds $Seconds
        $clock.Stop()
        $p.Refresh()
        if ($p.HasExited) { throw 'GUI exited during measurement' }
        [pscustomobject]@{
            exe = [IO.Path]::GetFileName($exe)
            state = $case.Name
            elapsedMs = $clock.Elapsed.TotalMilliseconds
            cpuDeltaMs = $p.TotalProcessorTime.TotalMilliseconds - $cpu
            privateBytes = $p.PrivateMemorySize64
            workingSet = $p.WorkingSet64
            handles = $p.HandleCount
        }
    }
    $results | Export-Csv -NoTypeInformation -Path (Join-Path $evidence 'idle.csv')
    $results
} finally {
    if (-not $p.HasExited) {
        $null = [Phase0IdleWindow]::ShowWindowAsync($window, 4)
        $null = $p.CloseMainWindow()
        if (-not $p.WaitForExit(5000)) { $p.Kill() }
    }
    $p.Dispose()
}
