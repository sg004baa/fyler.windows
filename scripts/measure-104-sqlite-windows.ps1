#Requires -Version 7.4
[CmdletBinding()]
param(
    [switch] $DisposableVm,
    [ValidateRange(1,20)] [int] $Iterations = 3,
    [switch] $SelfTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$metrics = @('db_bytes','build_ms','local_walk_ms','local_search_ms',
    'hydrate_and_search_ms','scoped_pair_ms','local_replay_ms','replay_hydrate_ms',
    'ready_replay_ms','ready_reuse_count','delta_commit_ms','local_verified_rows',
    'scoped_pair_verified_rows')
$prefix = 'FYLER_SQLITE_TRIAL_V1 '

function Read-Record([string] $Text, [int] $Files) {
    $lines = @($Text -split '\r?\n' | Where-Object { $_.Contains($prefix) })
    if ($lines.Count -ne 1) { throw 'Expected exactly one generated trial record.' }
    $line = $lines[0]
    $record = $line.Substring($line.IndexOf($prefix) + $prefix.Length) | ConvertFrom-Json
    foreach ($name in (@('schema','root_count','files_per_root') + $metrics)) {
        $property = $record.PSObject.Properties[$name]
        if ($null -eq $property -or
            ($property.Value -isnot [int] -and $property.Value -isnot [long] -and $property.Value -isnot [double]) -or
            -not [double]::IsFinite($property.Value) -or $property.Value -lt 0) {
            throw "Invalid or missing trial field $name."
        }
    }
    if ($record.schema -ne 1 -or $record.root_count -ne 2 -or $record.files_per_root -ne $Files -or
        $record.db_bytes -le 0 -or $record.ready_reuse_count -notin 0..3 -or
        $record.local_verified_rows -notin 0..100 -or $record.scoped_pair_verified_rows -notin 0..100) {
        throw 'Generated trial record did not match the requested fixture.'
    }
    return $record
}

# Failed/unavailable trials never count as 0 ms. Avoid calling a maximum
# "p95" for a handful of samples; only publish nearest-rank p95 with n >= 20.
function Summarize([object[]] $Rows, [string] $Metric) {
    $values = @($Rows | Where-Object Status -eq 'complete' |
        ForEach-Object { [double]$_.PSObject.Properties[$Metric].Value } | Sort-Object)
    $n = $values.Count
    [pscustomobject]@{
        metric = $Metric; attempts = $Rows.Count; observed = $n; unavailable = $Rows.Count - $n
        median = if ($n) { ($values[[int][math]::Floor(($n-1)/2)] + $values[[int][math]::Floor($n/2)])/2 }
        p95 = if ($n -ge 20) { $values[[int][math]::Ceiling(.95*$n)-1] }
        maximum = if ($n) { $values[-1] }
    }
}

if ($SelfTest) {
    $sample = @{schema=1;root_count=2;files_per_root=1000}
    foreach ($m in $metrics) { $sample[$m] = 1 }
    $record = "test ... $prefix$($sample | ConvertTo-Json -Compress)"
    if ((Read-Record $record 1000).files_per_root -ne 1000) { throw 'Valid measurement rejected.' }
    $rejected = 0
    foreach ($invalid in @('', "$record<more>", "$record$([Environment]::NewLine)$record")) {
        try { Read-Record $invalid 1000 | Out-Null } catch { $rejected++ }
    }
    if ($rejected -ne 3) { throw 'Invalid measurement was accepted.' }
    try { Read-Record $record 10000 | Out-Null } catch { $rejected++ }
    if ($rejected -ne 4) { throw 'Wrong workload was accepted.' }
    $rows = @(20..1 | ForEach-Object { [pscustomobject]@{Status='complete';build_ms=$_} })
    $rows += [pscustomobject]@{Status='unavailable';build_ms=0}
    $stats = Summarize $rows build_ms
    if ($stats.observed -ne 20 -or $stats.unavailable -ne 1 -or $stats.median -ne 10.5 -or
        $stats.p95 -ne 19 -or $null -ne (Summarize @($rows[0]) build_ms).p95) {
        throw 'Invalid sample statistics.'
    }
    'Record and statistics checks passed; no Windows or NTFS execution.'
    return
}

if (-not $IsWindows -or -not $DisposableVm) {
    throw 'Use a clean disposable Windows VM with local NTFS storage and -DisposableVm.'
}
$who = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($who.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run as a standard, non-elevated test account.'
}
if (Get-Process -Name fyler -ErrorAction SilentlyContinue) { throw 'Close any unrelated fyler instance first.' }
foreach ($base in @($env:LOCALAPPDATA,$env:APPDATA)) {
    if (Test-Path -LiteralPath (Join-Path $base 'fyler')) { throw 'Use a fresh test account, not an existing fyler profile.' }
}

function Assert-LocalNtfs([string] $Path) {
    $absolute = [IO.Path]::GetFullPath($Path)
    $driveRoot = [IO.Path]::GetPathRoot($absolute)
    if ($driveRoot -notmatch '^[A-Za-z]:\\$') { throw 'Need an ordinary local test path, not a network or device path.' }
    $drive = [IO.DriveInfo]::new($driveRoot)
    if ($drive.DriveType -ne [IO.DriveType]::Fixed -or $drive.DriveFormat -ne 'NTFS') {
        throw 'The generated fixtures require a fixed local NTFS drive.'
    }
    for ($dir = [IO.DirectoryInfo]::new($absolute); $null -ne $dir; $dir = $dir.Parent) {
        if (-not $dir.Exists -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'The test path must already exist and cannot follow reparse points.'
        }
    }
}

function Run-Bounded([string] $Exe, [string[]] $Arguments, [int] $Seconds, [string] $Log) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $Exe
    $info.WorkingDirectory = $repo
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [Text.Encoding]::UTF8
    $info.StandardErrorEncoding = [Text.Encoding]::UTF8
    foreach ($arg in $Arguments) { $info.ArgumentList.Add($arg) }
    $process = [Diagnostics.Process]::Start($info)
    try {
        $output = $process.StandardOutput.ReadToEndAsync()
        $errors = $process.StandardError.ReadToEndAsync()
        $timedOut = -not $process.WaitForExit(1000*$Seconds)
        if ($timedOut) {
            try { $process.Kill($true) } catch [InvalidOperationException] {
                if (-not $process.HasExited) { throw }
            }
            if (-not $process.WaitForExit(15000)) { throw 'Could not stop the owned test process.' }
        }
        if (-not [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]]@($output,$errors),15000)) {
            throw 'The owned test process did not finish closing its output.'
        }
        $out = $output.GetAwaiter().GetResult()
        $err = $errors.GetAwaiter().GetResult()
        "timeout=$timedOut exit=$($process.ExitCode)$([Environment]::NewLine)$out$([Environment]::NewLine)$err" |
            Set-Content -LiteralPath $Log -Encoding utf8
        [pscustomobject]@{Out=$out; ExitCode=$process.ExitCode; TimedOut=$timedOut}
    } finally { $process.Dispose() }
}

function Assert-TestPassed([object] $Run, [string] $Name) {
    if ($Run.TimedOut -or $Run.ExitCode -ne 0 -or
        $Run.Out -notmatch 'test result: ok\. [1-9]\d* passed; 0 failed;') {
        throw "Failed or empty test: $Name."
    }
}

$repo = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
$cargo = (Get-Command cargo.exe -CommandType Application).Source
$dirty = & git -C $repo status --porcelain
if ($LASTEXITCODE -ne 0 -or $dirty) { throw 'Start from a clean checkout of the revision to measure.' }
$commit = & git -C $repo rev-parse HEAD
if ($LASTEXITCODE -ne 0 -or $commit -notmatch '^[a-f0-9]{40}$') { throw 'Missing source revision.' }
$rust = & rustc -V
if ($LASTEXITCODE -ne 0) { throw 'Rust is unavailable.' }
Assert-LocalNtfs $env:TEMP
$report = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP "fyler-104-sqlite-$([guid]::NewGuid())")).FullName
$fixtures = (New-Item -ItemType Directory -Path (Join-Path $report 'fixtures')).FullName
Assert-LocalNtfs $fixtures
Write-Host "Measurements and logs: $report"
$keys = @('TEMP','TMP','TMPDIR','CARGO_TARGET_DIR','FYLER_GENERATED_SQLITE_TRIAL_COUNT')
$saved = @{}
foreach ($key in $keys) { $saved[$key] = [Environment]::GetEnvironmentVariable($key,'Process') }

try {
    $env:TEMP = $fixtures
    $env:TMP = $fixtures
    $env:TMPDIR = $fixtures
    $env:CARGO_TARGET_DIR = Join-Path $repo 'target'
    $options = @('test','--locked','--release','--target',$target)
    $build = Run-Bounded $cargo ($options + @('-p','fyler-app','--bin','fyler',
        '--features','sqlite-index-prototype','--no-run','--message-format=json')) 2700 (Join-Path $report 'build.log')
    if ($build.TimedOut -or $build.ExitCode -ne 0) { throw 'Feature release test binary did not build.' }

    $exe = @(
        foreach ($line in ($build.Out -split '\r?\n')) {
            if (-not $line.StartsWith('{')) { continue }
            $item = $line | ConvertFrom-Json -AsHashtable
            if ($item['reason'] -eq 'compiler-artifact' -and $item['profile']['test'] -eq $true -and
                $item['target']['name'] -eq 'fyler' -and $item['executable']) {
                $item['executable']
            }
        })
    if ($exe.Count -ne 1 -or -not (Test-Path -LiteralPath $exe[0] -PathType Leaf)) {
        throw 'Could not identify the exact generated-feature test binary.'
    }
    [ordered]@{
        commit=$commit; test_binary_sha256=(Get-FileHash -LiteralPath $exe[0] -Algorithm SHA256).Hash
        target=$target; profile='release test'; rust=$rust
        windows=[Environment]::OSVersion.Version.ToString(); fixture_fs='fixed local NTFS'
        iterations=$Iterations; scope='generated fixture; no GUI or actual Windows watcher'
    } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report 'metadata.json') -Encoding utf8

    $functional = Run-Bounded $exe[0] @('picker::sqlite_prototype','--test-threads=1') 180 (Join-Path $report 'feature-tests.log')
    Assert-TestPassed $functional 'generated prototype behavior'
    $product = Run-Bounded $exe[0] @('global_index::','--test-threads=1') 180 (Join-Path $report 'product-index-tests.log')
    Assert-TestPassed $product 'product index using generated roots'
    $aclName = 'catalog::tests::candidate_identity_recheck_observes_directory_list_acl_changes'
    $acl = Run-Bounded $cargo ($options + @('-p','fyler-fsops','--lib',$aclName,
        '--','--exact','--nocapture','--test-threads=1')) 1200 (Join-Path $report 'ntfs-listing-acl.log')
    Assert-TestPassed $acl 'existing isolated NTFS directory-list ACL fixture'
    $private = Run-Bounded $cargo ($options + @('-p','fyler-fsops','--lib','index_cache::',
        '--','--nocapture','--test-threads=1')) 180 (Join-Path $report 'index-cache-dacl.log')
    Assert-TestPassed $private 'isolated NTFS index cache privacy fixture'
    $preview = Run-Bounded $cargo ($options + @('-p','fyler-fsops','--lib','preview::tests::indexed_',
        '--','--nocapture','--test-threads=1')) 180 (Join-Path $report 'indexed-rich-preview.log')
    Assert-TestPassed $preview 'generated indexed raster and native PDF'
    $notify = Run-Bounded $cargo ($options + @('-p','fyler-fsops','--lib','index_io::',
        '--','--nocapture','--test-threads=1')) 180 (Join-Path $report 'index-notifications.log')
    Assert-TestPassed $notify 'bounded index notification bridge and scopes'
    $restoreProof = Run-Bounded $cargo ($options + @('-p','fyler-fsops','--lib','restore_evidence',
        '--','--nocapture','--test-threads=1')) 180 (Join-Path $report 'generated-restore-evidence.log')
    Assert-TestPassed $restoreProof 'ordinary file restore witness without touching the Recycle Bin'

    $test = 'picker::sqlite_prototype::tests::generated_release_trial_report'
    $rows = @()
    $budget = [Diagnostics.Stopwatch]::StartNew()
    for ($trial=1; $trial -le $Iterations; $trial++) {
        foreach ($files in 1000,10000,100000) {
            $line = [ordered]@{files_per_root=$files;trial=$trial;Status='unavailable'}
            foreach ($metric in $metrics) { $line[$metric] = $null }
            $remaining = [int][math]::Floor((25*60)-$budget.Elapsed.TotalSeconds)
            if ($remaining -gt 0) {
                try {
                    $env:FYLER_GENERATED_SQLITE_TRIAL_COUNT = "$files"
                    $run = Run-Bounded $exe[0] @($test,'--ignored','--exact','--nocapture','--test-threads=1') (
                        [int][math]::Min(180,$remaining)) (Join-Path $report "trial-$files-$trial.log")
                    Assert-TestPassed $run "generated $files/$trial"
                    $record = Read-Record $run.Out $files
                    foreach ($metric in $metrics) { $line[$metric] = $record.PSObject.Properties[$metric].Value }
                    $line.Status = 'complete'
                } catch { Write-Warning "$($_.Exception.Message) See logs in $report." }
            }
            $rows += [pscustomobject]$line
        }
    }
    $rows | Export-Csv -LiteralPath (Join-Path $report 'trials.csv') -NoTypeInformation
    $summary = @(
        foreach ($group in ($rows | Group-Object files_per_root)) {
            foreach ($metric in $metrics) {
                Summarize $group.Group $metric | Select-Object @{n='files_per_root';e={$group.Name}},*
            }
        })
    $summary | Export-Csv -LiteralPath (Join-Path $report 'summary.csv') -NoTypeInformation
    if ($rows.Status -contains 'unavailable') { throw "Incomplete trial evidence (not zero values): $report" }
    Write-Host "Generated-only Windows release trial complete: $report"
} finally {
    foreach ($key in $keys) { [Environment]::SetEnvironmentVariable($key,$saved[$key],'Process') }
    # Only try removing the exact owned empty fixture parent. Preserve logs
    # and remnants of interrupted disposable tests; never recurse over a temp drive.
    try { [IO.Directory]::Delete($fixtures) } catch [IO.IOException] {
        Write-Warning "Disposable generated fixture remnants kept at $fixtures."
    }
}
