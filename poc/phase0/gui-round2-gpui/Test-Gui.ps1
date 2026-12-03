param(
    [Parameter(Mandatory)] [string] $Egui,
    [Parameter(Mandatory)] [string] $Gpui,
    [Parameter(Mandatory)] [string] $EvidenceDirectory,
    [string] $Neovim = (Get-Command nvim).Source,
    [ValidateSet(100, 100000)] [int] $Count = 100000,
    [ValidateRange(1, 20)] [int] $Repeats = 1
)
$ErrorActionPreference = 'Stop'
$eguiPath = (Get-Item -LiteralPath $Egui).FullName
$gpuiPath = (Get-Item -LiteralPath $Gpui).FullName
$evidence = (New-Item -ItemType Directory -Path $EvidenceDirectory).FullName
$fixture = & (Join-Path $PSScriptRoot '../gui/New-Fixture.ps1') -Parent $env:TEMP -Count $Count
@{
    entries = $fixture.Entries
    generationMs = $fixture.GenerationMs
    eguiSha256 = (Get-FileHash -LiteralPath $eguiPath).Hash
    gpuiSha256 = (Get-FileHash -LiteralPath $gpuiPath).Hash
    neovimExecutableSha256 = (Get-FileHash -LiteralPath $Neovim).Hash
    neovimVersion = @((& $Neovim --version) | Select-Object -First 3)
    windows = [Environment]::OSVersion.Version.ToString()
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $evidence 'environment.json')

function Run-Candidate($Name, $Path, $Mode, $Run) {
    $info = [Diagnostics.ProcessStartInfo]::new($Path)
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.ArgumentList.Add($fixture.List)
    $info.Environment['FYLER_PHASE0_NVIM'] = (Get-Item -LiteralPath $Neovim).FullName
    $info.Environment['FYLER_PHASE0_TRANSFER_DIR'] = $fixture.Transfer
    $info.Environment['FYLER_PHASE0_GUI_SMOKE'] = $Mode
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($info)
    try {
        $output = $process.StandardOutput.ReadToEndAsync()
        $errorText = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(20000)) {
            $process.Kill()
            throw "$Name $Mode smoke did not exit"
        }
        $timer.Stop()
        $prefix = Join-Path $evidence "$Name-$Mode-$Run"
        [IO.File]::WriteAllText("$prefix.out", $output.Result)
        [IO.File]::WriteAllText("$prefix.err", $errorText.Result)
        if ($Mode -eq '1') {
            $inputs = [regex]::Matches($output.Result, '(?m)^input,[0-9]+,').Count
            $painted = $output.Result -match '(?m)^grid_painted,[0-9]+,'
            $observed = $inputs -eq 7 -and $painted
        } else {
            $ranges = [regex]::Matches($output.Result, '(?m)^list_visible,(\d+),(\d+),(\d+),')
            $observed = @($ranges | Where-Object {
                [int]$_.Groups[2].Value -gt 1 -and [int]$_.Groups[3].Value -eq $fixture.Entries
            }).Count -gt 0
        }
        if ($process.ExitCode -ne 0 -or -not $observed) {
            throw "$Name $Mode failed. See $prefix.out and $prefix.err"
        }
        [pscustomobject]@{ candidate=$Name; mode=$Mode; repetition=$Run; elapsedMs=$timer.Elapsed.TotalMilliseconds }
    } finally {
        if (-not $process.HasExited) { $process.Kill() }
        $process.Dispose()
    }
}

$results = foreach ($run in 1..$Repeats) {
    foreach ($mode in '1', 'list') {
        if ($run % 2 -eq 1) {
            Run-Candidate 'egui' $eguiPath $mode $run
            Run-Candidate 'gpui' $gpuiPath $mode $run
        } else {
            Run-Candidate 'gpui' $gpuiPath $mode $run
            Run-Candidate 'egui' $eguiPath $mode $run
        }
    }
}
$results | Export-Csv -NoTypeInformation -Path (Join-Path $evidence 'runs.csv')
$results
