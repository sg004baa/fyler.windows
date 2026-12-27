param(
    [Parameter(Mandatory)] [string] $Executable,
    [Parameter(Mandatory)] [string] $EvidenceDirectory
)
$ErrorActionPreference = 'Stop'
$exe = (Get-Item -LiteralPath $Executable).FullName
$evidence = (New-Item -ItemType Directory -Path $EvidenceDirectory).FullName
$started = [Collections.Generic.List[Diagnostics.Process]]::new()

function Assert-That($Condition, [string] $Label) {
    if (-not $Condition) { throw "Failed: $Label" }
    Write-Output "pass,$Label"
}
function Start-Experiment($Name, [string[]] $Arguments) {
    $info = [Diagnostics.ProcessStartInfo]::new($exe)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    foreach ($argument in $Arguments) { $info.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($info)
    $started.Add($process)
    [pscustomobject]@{ Process=$process; Name=$Name }
}
function Save-Process($Run) {
    $output = $Run.Process.StandardOutput.ReadToEnd()
    $errorText = $Run.Process.StandardError.ReadToEnd()
    [IO.File]::WriteAllText((Join-Path $evidence "$($Run.Name).out"), $output)
    [IO.File]::WriteAllText((Join-Path $evidence "$($Run.Name).err"), $errorText)
    [pscustomobject]@{ Exit=$Run.Process.ExitCode; Output=$output }
}
function Finish-Experiment($Run) {
    if (-not $Run.Process.WaitForExit(12000)) { throw "Timed out: $($Run.Name)" }
    Save-Process $Run
}
function Wait-Line($Run, [string] $Prefix) {
    do {
        $read = $Run.Process.StandardOutput.ReadLineAsync()
        if (-not $read.Wait(10000) -or $null -eq $read.Result) {
            throw "Missing $Prefix in $($Run.Name)"
        }
        $line = $read.Result
        Add-Content (Join-Path $evidence "$($Run.Name).live") $line
    } until ($line.StartsWith($Prefix))
}
function Invoke-Client($Label, $Fixture, $Request) {
    $requestJson = $Request | ConvertTo-Json -Compress
    $result = Finish-Experiment (Start-Experiment $Label @('client', $Fixture, $requestJson))
    if ($result.Exit -ne 0) { throw "Client exited $($result.Exit): $Label" }
    $result.Output | ConvertFrom-Json
}

try {
    (Get-FileHash -LiteralPath $exe).Hash | Set-Content (Join-Path $evidence 'exe.sha256')
    $fixture = [guid]::NewGuid().ToString('N')
    $result = Finish-Experiment (Start-Experiment init @('init', $fixture))
    Assert-That ($result.Exit -eq 0) 'generated controlled fixture'
    $root = $result.Output.Trim()
    $current = Start-Experiment host @('host', $fixture, '2200')
    Wait-Line $current 'ready,'
    $duplicate = Finish-Experiment (Start-Experiment second-host @('host', $fixture, '0'))
    Assert-That ($duplicate.Exit -ne 0) 'second writer rejected while owner alive'

    foreach ($fault in 'partial', 'oversized', 'anonymous') {
        $result = Finish-Experiment (Start-Experiment "frame-$fault" @('probe', $fixture, $fault))
        Assert-That ($result.Exit -eq 0) "rejected or discarded $fault frame"
    }
    $none = Invoke-Client empty-history $fixture @{command='history'}
    Assert-That ($none.jobs.Count -eq 0) 'rejected frames left no durable requests'
    $no = Invoke-Client unapproved $fixture @{command='submit';id='aa';operation='copy';approved=$false}
    Assert-That ($no.error -and -not (Test-Path -LiteralPath (Join-Path $root 'aa.txt'))) 'unapproved fixture mutation rejected'
    $request = @{command='submit';id='ab';operation='copy';approved=$true}
    $caller = Start-Experiment first-client @('job-child', $fixture, 'client', ($request | ConvertTo-Json -Compress))
    Wait-Line $current 'filesystem,ab,staged'
    $caller.Process.StandardInput.Close()
    $terminated = Finish-Experiment $caller
    Assert-That ($terminated.Exit -eq 0 -and $terminated.Output -match '(?m)^job_closed,' -and
        $terminated.Output -notmatch '(?m)^\{') 'GUI lifetime job terminated the submitting client before its reply'
    Assert-That (-not $current.Process.HasExited) 'host survives client process death'
    $status = Invoke-Client restarted-pending $fixture @{command='status';id='ab'}
    Assert-That ($status.state -eq 'started') 'replacement client can observe in-flight state without waiting for Shell or filesystem'
    Wait-Line $current 'journal,ab,completed'
    $status = Invoke-Client restarted-status $fixture @{command='status';id='ab'}
    Assert-That ($status.state -eq 'completed') 'replacement client observed durable completion'
    $sourceHash = (Get-FileHash -LiteralPath (Join-Path $root 'source.txt')).Hash
    Assert-That ((Get-FileHash -LiteralPath (Join-Path $root 'ab.txt')).Hash -eq $sourceHash) 'copy contents match source'
    $again = Invoke-Client replay $fixture $request
    Assert-That ($again.state -eq 'completed') 'same ID returned recorded result'
    $conflict = Invoke-Client changed-plan $fixture @{command='submit';id='ab';operation='move';approved=$true}
    Assert-That ($conflict.error -and (Test-Path -LiteralPath (Join-Path $root 'source.txt'))) 'same ID with another plan rejected'
    $move = Invoke-Client move $fixture @{command='submit';id='ac';operation='move';approved=$true}
    Assert-That ($move.state -eq 'completed' -and -not (Test-Path -LiteralPath (Join-Path $root 'source.txt'))) 'move completed and source removed'
    Assert-That ((Get-FileHash -LiteralPath (Join-Path $root 'ac.txt')).Hash -eq $sourceHash) 'move contents match source'
    $stop = Invoke-Client shutdown $fixture @{command='shutdown'}
    $finished = Finish-Experiment $current
    Assert-That ($stop.state -eq 'stopping' -and $finished.Exit -eq 0) 'explicit normal stop returned and host exited'

    $fixture = [guid]::NewGuid().ToString('N')
    $result = Finish-Experiment (Start-Experiment crash-init @('init', $fixture))
    $root = $result.Output.Trim()
    $current = Start-Experiment crash-host @('host', $fixture, '8000')
    Wait-Line $current 'ready,'
    $command = @{command='submit';id='ba';operation='move';approved=$true} | ConvertTo-Json -Compress
    $caller = Start-Experiment interrupted-client @('client', $fixture, $command)
    Wait-Line $current 'filesystem,ba,staged'
    $current.Process.Kill()
    $null = Finish-Experiment $current
    $null = Finish-Experiment $caller
    $current = Start-Experiment recovery-host @('host', $fixture, '0')
    Wait-Line $current 'ready,'
    $status = Invoke-Client recovered $fixture @{command='status';id='ba'}
    $fs = $status.evidence | ConvertFrom-Json
    Assert-That ($status.state -eq 'unresolved' -and $fs.source -eq 'fixture' -and
        $fs.staging -eq 'fixture' -and $fs.destination -eq 'absent') 'restart classified and preserved interrupted operation'
    $blocked = Invoke-Client locked $fixture @{command='submit';id='bb';operation='copy';approved=$true}
    Assert-That ($blocked.error -and -not (Test-Path -LiteralPath (Join-Path $root 'bb.txt'))) 'unresolved state locked further changes'
    $history = Invoke-Client history $fixture @{command='history'}
    Assert-That ($history.jobs.Count -eq 1 -and $history.jobs[0].id -eq 'ba') 'recovery history matches durable request'
    $null = Invoke-Client recovery-shutdown $fixture @{command='shutdown'}
    Assert-That ((Finish-Experiment $current).Exit -eq 0) 'recovery host terminated normally'
    $shellFixture = [guid]::NewGuid().ToString('N')
    $result = Finish-Experiment (Start-Experiment shell-init @('init', $shellFixture))
    $root = $result.Output.Trim()
    $current = Start-Experiment shell-host @('host', $shellFixture, '0')
    Wait-Line $current 'ready,'
    foreach ($spec in @(
        @{id='ca';operation='copy';cancel=$true;state='cancelled'},
        @{id='cb';operation='copy';cancel=$false;state='completed'},
        @{id='cc';operation='move';cancel=$false;state='completed'}
    )) {
        $command = @{
            command='submit';id=$spec.id;operation=$spec.operation;approved=$true;
            shell=@{owner=0;cancel=$spec.cancel}
        } | ConvertTo-Json -Compress
        $result = Finish-Experiment (Start-Experiment "shell-$($spec.id)" @('shell-client', $shellFixture, $command))
        $reply = $result.Output | ConvertFrom-Json
        Assert-That ($result.Exit -eq 0 -and $reply.state -eq $spec.state) "IFileOperation $($spec.operation) cancel=$($spec.cancel) recorded $($spec.state)"
        $destination = Join-Path $root "$($spec.id).txt"
        if ($spec.cancel) {
            Assert-That (-not (Test-Path -LiteralPath $destination)) 'cancelled Shell operation left destination absent'
        } else {
            Assert-That ((Get-FileHash -LiteralPath $destination).Hash -eq $sourceHash) 'Shell destination contents match source'
        }
    }
    Assert-That (-not (Test-Path -LiteralPath (Join-Path $root 'source.txt'))) 'Shell move removed source'
    $null = Invoke-Client shell-shutdown $shellFixture @{command='shutdown'}
    Assert-That ((Finish-Experiment $current).Exit -eq 0) 'Shell host terminated normally'
    $jobFixture = [guid]::NewGuid().ToString('N')
    $null = Finish-Experiment (Start-Experiment job-init @('init', $jobFixture))
    $insideJob = Start-Experiment job-host @('job-child', $jobFixture, 'host', '0')
    Wait-Line $insideJob 'ready,'
    $insideJob.Process.StandardInput.Close()
    Assert-That ((Finish-Experiment $insideJob).Exit -eq 0) 'control host assigned to the GUI lifetime job was terminated'
    $offline = Finish-Experiment (Start-Experiment job-offline @('client', $jobFixture, '{"command":"history"}'))
    Assert-That ($offline.Exit -ne 0) 'no Host pipe remains after closing its owning job'

    $corruptFixture = [guid]::NewGuid().ToString('N')
    $corruptInit = Finish-Experiment (Start-Experiment corrupt-init @('init', $corruptFixture))
    $corruptRoot = $corruptInit.Output.Trim()
    $journal = Join-Path $corruptRoot 'journal.sqlite'
    [IO.File]::WriteAllText($journal, 'this generated journal is invalid')
    $before = (Get-FileHash -LiteralPath $journal).Hash
    $refused = Finish-Experiment (Start-Experiment corrupt-host @('host', $corruptFixture, '0'))
    Assert-That ($refused.Exit -ne 0 -and (Get-FileHash -LiteralPath $journal).Hash -eq $before -and
        (Get-FileHash -LiteralPath (Join-Path $corruptRoot 'source.txt')).Hash -eq $sourceHash) 'startup refused corrupt SQLite and preserved fixture and journal'
    $sampleId = [guid]::NewGuid().ToString('N')
    $null = Finish-Experiment (Start-Experiment sample-init @('init', $sampleId))
    $local = Finish-Experiment (Start-Experiment timing-a @('measure-local', $sampleId))
    Assert-That ($local.Exit -eq 0 -and ($local.Output | Select-String '(?m)^A,20,')) 'A internal control returned 20 timed reads'
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $current = Start-Experiment timing-host @('host', $sampleId, '0')
    Wait-Line $current 'ready,'
    $ready = $watch.Elapsed.TotalMilliseconds
    $remote = Finish-Experiment (Start-Experiment timing-c @('measure-pipe', $sampleId))
    Assert-That ($remote.Exit -eq 0 -and ($remote.Output | Select-String '(?m)^C,20,')) 'C direct IPC returned 20 timed reads'
    $current.Process.Refresh()
    @{
        readyMs=$ready; privateBytes=$current.Process.PrivateMemorySize64;
        workingSet=$current.Process.WorkingSet64; cpuMs=$current.Process.TotalProcessorTime.TotalMilliseconds;
        handles=$current.Process.HandleCount
    } | ConvertTo-Json | Set-Content (Join-Path $evidence 'host-sample.json')
    $null = Invoke-Client timing-shutdown $sampleId @{command='shutdown'}
    Assert-That ((Finish-Experiment $current).Exit -eq 0) 'timed host terminated normally'
} finally {
    foreach ($process in $started) {
        if (-not $process.HasExited) { $process.Kill() }
        $process.Dispose()
    }
}
