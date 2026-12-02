param(
    [Parameter(Mandatory)][string]$Parent,
    [ValidateSet(100, 100000)][int]$Count = 100
)
$ErrorActionPreference = 'Stop'
$root = Join-Path (Get-Item -LiteralPath $Parent).FullName ("fyler-phase0-" + [guid]::NewGuid())
$files = New-Item -ItemType Directory -Path (Join-Path $root 'list')
$transfer = New-Item -ItemType Directory -Path (Join-Path $root 'transfer')
$null = New-Item -ItemType Directory -Path (Join-Path $transfer.FullName 'shell-target')
$clock = [Diagnostics.Stopwatch]::StartNew()
for ($i = 0; $i -lt $Count; $i++) {
    $name = '{0:D6}-日本語.txt' -f $i
    [IO.File]::WriteAllBytes((Join-Path $files.FullName $name), [byte[]]@())
}
[IO.File]::WriteAllText((Join-Path $transfer.FullName '.fyler-phase0-fixture'), "phase0`n")
[IO.File]::WriteAllText((Join-Path $transfer.FullName 'outgoing.txt'), "outgoing fixture`n")
[IO.File]::WriteAllText((Join-Path $transfer.FullName 'incoming.txt'), "incoming fixture`n")
[pscustomobject]@{
    List = $files.FullName
    Transfer = $transfer.FullName
    Entries = $Count
    GenerationMs = $clock.Elapsed.TotalMilliseconds
    Transfers = @(Get-ChildItem -LiteralPath $transfer.FullName -Filter '*.txt' | Get-FileHash)
}
