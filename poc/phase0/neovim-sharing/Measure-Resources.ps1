param(
    [Parameter(Mandatory)][string]$ResourceLog,
    [switch]$Full
)
$ErrorActionPreference = 'Stop'
$previous = $env:FYLER_PHASE0_SAMPLE_MS
$env:FYLER_PHASE0_SAMPLE_MS = '2000'
$script = Join-Path $PSScriptRoot 'compare.lua'
$tail = @()
if ($Full) { $tail += '--full' }

function Read-Sample($Ids) {
    $sample = Get-Process -Id $Ids -ErrorAction Stop
    [pscustomobject]@{
        Count = @($sample).Count
        Cpu = ($sample | Measure-Object CPU -Sum).Sum
        Private = ($sample | Measure-Object PrivateMemorySize64 -Sum).Sum
        Working = ($sample | Measure-Object WorkingSet64 -Sum).Sum
        Handles = ($sample | Measure-Object HandleCount -Sum).Sum
    }
}

try {
    & nvim --clean -i NONE --headless -l $script @tail | ForEach-Object {
        $record = $_ | ConvertFrom-Json
        if ($record.event -eq 'scale') {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            $ids = $record.engines.pid
            $start = Read-Sample $ids
            Start-Sleep -Milliseconds 350
            $end = Read-Sample $ids
            [pscustomobject]@{
                Candidate = $record.candidate
                Tabs = $record.tabs
                SplitTabs = $record.split_tabs
                Attempt = $record.attempt
                Processes = $end.Count
                IntervalMs = $timer.Elapsed.TotalMilliseconds
                CpuSecondsDelta = $end.Cpu - $start.Cpu
                PrivateBytes = $end.Private
                WorkingBytes = $end.Working
                Handles = $end.Handles
            } | Export-Csv -LiteralPath $ResourceLog -Append -NoTypeInformation
        }
        $_
    }
    if ($LASTEXITCODE -ne 0) { throw "Neovim compare exited with $LASTEXITCODE" }
} finally {
    $env:FYLER_PHASE0_SAMPLE_MS = $previous
}
