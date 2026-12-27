#Requires -Version 7.4
[CmdletBinding()]
param(
    [switch] $DisposableVm,
    [switch] $WithShell,
    [switch] $WithInstaller,
    [switch] $StartDesktop
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not $DisposableVm) {
    throw 'Use a clean, disposable Windows VM and specify -DisposableVm. Do not use a personal profile.'
}
$who = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($who.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Use a non-elevated test account.'
}
$roaming = Join-Path $env:APPDATA fyler
$local = Join-Path $env:LOCALAPPDATA fyler
$app = Join-Path $env:LOCALAPPDATA 'Programs\fyler'
$uninstall = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{93358674-85C3-456A-81DC-DB8BB2EE9A09}_is1'
$verbs = @(
    'HKCU:\Software\Classes\Directory\shell\fyler.open.93358674',
    'HKCU:\Software\Classes\Directory\Background\shell\fyler.open.93358674',
    'HKCU:\Software\Classes\Drive\shell\fyler.open.93358674')
foreach ($path in (@($roaming,$local,$app,$uninstall) + $verbs)) {
    if (Test-Path -LiteralPath $path) { throw "This profile is not clean: $path" }
}
if (Get-Process -Name fyler -ErrorAction SilentlyContinue) { throw 'An existing desktop is running.' }

$repo = Split-Path -Parent $PSScriptRoot
$dir = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP "fyler-104-$([guid]::NewGuid())")).FullName
$log = Join-Path $dir 'verification.txt'
$target = 'x86_64-pc-windows-msvc'
$exe = Join-Path $repo "target\$target\release\fyler.exe"
$previous = @{}
foreach ($key in 'FYLER_CONFIG_DIR','FYLER_NVIM_EXE','FYLER_TEST_APP_EXE','FYLER_UNDO_DIR','XDG_CONFIG_HOME','XDG_STATE_HOME','CARGO_TARGET_DIR') {
    $previous[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
}

function Note([string] $Message) {
    $Message | Tee-Object -FilePath $log -Append | Write-Host
}
function Test-Cargo([string[]] $Suite, [switch] $Ignored) {
    $options = @('test','--locked','--release','--target',$target) + $Suite + @('--','--test-threads=1')
    if ($Ignored) { $options += '--ignored' }
    Note "cargo $options"
    $passed = $false
    & cargo @options 2>&1 | ForEach-Object {
        $line = "$_"
        if ($line -match '^test result: ok\. [1-9][0-9]* passed; 0 failed;') { $passed = $true }
        $line
    } | Tee-Object -FilePath $log -Append | Out-Host
    if ($LASTEXITCODE -ne 0 -or -not $passed) { throw "Failed or empty test suite: $Suite" }
}
function New-NavigationFixture([string] $Parent, [string] $Settings) {
    $navigation = (New-Item -ItemType Directory -Path (Join-Path $Parent 'navigation')).FullName
    $source = (New-Item -ItemType Directory -Path (Join-Path $navigation 'source')).FullName
    New-Item -ItemType Directory -Path (Join-Path $navigation 'destination') | Out-Null
    & git -C $navigation init --quiet '--template=' '--initial-branch=at-18'
    if ($LASTEXITCODE -ne 0) { throw 'Could not initialize AT-18 fixture.' }
    foreach ($file in 'copy.fylerfixture','move.fylerfixture') {
        [IO.File]::WriteAllText((Join-Path $source $file), "Generated fixture: $file")
    }
    [IO.Directory]::CreateDirectory($Settings) | Out-Null
    $handle = [IO.File]::Open((Join-Path $Settings 'config.toml'), [IO.FileMode]::CreateNew)
    try {
        $quoted = ConvertTo-Json -InputObject $navigation -Compress
        $bytes = [Text.Encoding]::UTF8.GetBytes("[bookmarks]`nnav = $quoted`n")
        $handle.Write($bytes,0,$bytes.Length)
    } finally { $handle.Dispose() }
    return $navigation
}
function Test-Installer {
    $iscc = 'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
    $stage = (New-Item -ItemType Directory -Path (Join-Path $dir stage)).FullName
    Copy-Item -LiteralPath $exe,LICENSE-MIT,LICENSE-APACHE,README.md -Destination $stage
    # Distinct setup payloads: checking the marker and DisplayVersion catches
    # a noop upgrade even though both packages use the same candidate binary.
    $setups = @{}
    foreach ($version in '0.0.0','0.0.1') {
        [IO.File]::WriteAllText("$stage\fixture-version.txt",$version)
        & $iscc "/O$dir" "/DAppVersion=$version" "/DStageDir=$stage" 'installer\fyler.iss'
        if ($LASTEXITCODE -ne 0) { throw 'Installer compile failed' }
        $setups[$version] = Join-Path $dir "fyler-v$version-windows-x64-setup.exe"
        Note "Setup $version SHA256 $((Get-FileHash -LiteralPath $setups[$version]).Hash)"
    }
    $files = @{}
    foreach ($file in @("$roaming\config.toml","$roaming\recent.toml",
            "$roaming\session.toml","$roaming\session.recovered.toml","$roaming\workspaces.toml",
            "$local\undo\resolved\backup.bin","$local\undo\pending\save-items.jsonl",
            "$local\edit-checkpoints\pending\1.json")) {
        [IO.Directory]::CreateDirectory((Split-Path -Parent $file)) | Out-Null
        $handle = [IO.File]::Open($file, [IO.FileMode]::CreateNew)
        try { $handle.Write([guid]::NewGuid().ToByteArray(),0,16) } finally { $handle.Dispose() }
        $files[$file] = (Get-FileHash -LiteralPath $file).Hash
    }
    foreach ($version in '0.0.0','0.0.1','0.0.1','remove') {
        $program = if ($version -eq 'remove') { "$app\unins000.exe" } else { $setups[$version] }
        $opts = @('/VERYSILENT','/NORESTART','/SUPPRESSMSGBOXES')
        if ($version -ne 'remove') { $opts += '/TASKS=!contextmenu' }
        $run = Start-Process -FilePath $program -ArgumentList $opts -Wait -PassThru
        if ($run.ExitCode -ne 0) { throw "Installer failed: $program" }
        if ($version -ne 'remove') {
            $display = Get-ItemPropertyValue -LiteralPath $uninstall -Name DisplayVersion
            if ($display -ne $version -or [IO.File]::ReadAllText("$app\fixture-version.txt") -ne $version) {
                throw "Expected installation $version, found $display"
            }
            if ((Get-FileHash -LiteralPath "$app\fyler.exe").Hash -ne (Get-FileHash -LiteralPath $exe).Hash) {
                throw 'Installed program differs from the recorded candidate'
            }
        }
        foreach ($verb in $verbs) {
            if (Test-Path -LiteralPath $verb) { throw "Unexpected Explorer registration: $verb" }
        }
        foreach ($file in $files.Keys) {
            if ((Get-FileHash -LiteralPath $file).Hash -ne $files[$file]) { throw "Changed: $file" }
        }
        Note "$program : $($files.Count) fixture hashes preserved"
    }
    for ($i = 0; $i -lt 30 -and (Test-Path -LiteralPath $app); $i++) { Start-Sleep 1 }
    if ((Test-Path -LiteralPath $app) -or (Test-Path -LiteralPath $uninstall)) { throw 'Uninstall did not finish.' }
    Note 'D-08 silent fixture install/upgrade/reinstall/uninstall passed. Explorer opt-in and interactive uninstall not tested.'
}

Push-Location $repo
try {
    Note "Evidence directory: $dir"
    $env:FYLER_CONFIG_DIR = Join-Path $dir 'settings'
    $env:FYLER_TEST_APP_EXE = $exe
    $env:FYLER_UNDO_DIR = Join-Path $dir 'undo'
    $env:XDG_CONFIG_HOME = Join-Path $dir 'config'
    $env:XDG_STATE_HOME = Join-Path $dir 'state'
    $env:CARGO_TARGET_DIR = Join-Path $repo 'target'
    if (-not $env:FYLER_NVIM_EXE) { $env:FYLER_NVIM_EXE = (Get-Command nvim.exe -CommandType Application).Source }
    $env:FYLER_NVIM_EXE = (Resolve-Path -LiteralPath $env:FYLER_NVIM_EXE).Path
    $commit = & git rev-parse HEAD
    if ($LASTEXITCODE -ne 0) { throw 'Missing source revision' }
    $diff = & git status --porcelain
    if ($LASTEXITCODE -ne 0 -or $diff) { throw 'Start from a clean checkout of the revision under test.' }
    Note "HEAD $commit / Windows $([Environment]::OSVersion.Version) / $(rustc -V)"
    $version = & $env:FYLER_NVIM_EXE --version
    if ($LASTEXITCODE -ne 0) { throw 'Neovim unavailable' }
    Note $version[0]
    & cargo build --locked --release --target $target -p fyler-app
    if ($LASTEXITCODE -ne 0) { throw 'MSVC release build failed' }
    Note "fyler.exe SHA256 $((Get-FileHash -LiteralPath $exe).Hash)"
    foreach ($filter in 'launch::','launch_broker::','config::','shell_icons::','session::','explorer_registration::',
        'dirty_checkpoint::','window_layout::','undo_journal::',
        'save_host::tests::full_journal_prevents_new_changes','save_host::tests::interrupted_move_evidence',
        'picker::','save_flow::filter','save_flow::tests::filter','save_host::recycle','recycle_listing::','workspace_window::dialogs::','workspace_window::recycle_bin::','compress_flow::','extract_flow::','preview::') {
        Test-Cargo -Suite @('-p','fyler-app','--bin','fyler',$filter)
    }
    foreach ($filter in 'compress::','extract::','shell_icon::','gitstatus::','terminal::','preview::') {
        Test-Cargo -Suite @('-p','fyler-fsops','--lib',$filter)
    }
    # Fault injection is compiled into the test harness only. Restrict it to
    # this generated extraction test, never to normal launch or other suites.
    $injection = [Environment]::GetEnvironmentVariable('FYLER_TEST_FULL_SAVE_JOURNAL','Process')
    try {
        $env:FYLER_TEST_FULL_SAVE_JOURNAL = 'result'
        Test-Cargo -Suite @('-p','fyler-app','--bin','fyler','extraction_preserves_recovery_after_item_result_write_failure') -Ignored
    } finally {
        [Environment]::SetEnvironmentVariable('FYLER_TEST_FULL_SAVE_JOURNAL',$injection,'Process')
    }
    Test-Cargo -Suite @('-p','fyler-app','--test','preview_process')
    Test-Cargo -Suite @('-p','fyler-app','--test','preview_process','revoked_acl_hides_candidate') -Ignored
    Test-Cargo -Suite @('-p','fyler-engine-nvim','--test','headless_rpc') -Ignored
    Test-Cargo -Suite @('-p','fyler-app','--bin','fyler','pane_runtime::') -Ignored
    Test-Cargo -Suite @('-p','fyler-app','--test','save_host_process','vim_range_substitution') -Ignored
    if ($WithShell) {
        # Generated fixtures only. These tests use the real Recycle Bin of this VM.
        Test-Cargo -Suite @('-p','fyler-fsops','--test','recycle_purge_shell')
        Test-Cargo -Suite @('-p','fyler-fsops','--test','recycle_restore_shell')
        Test-Cargo -Suite @('-p','fyler-app','--bin','fyler','save_host::transport::')
        Test-Cargo -Suite @('-p','fyler-app','--test','save_host_process')
    } else { Note 'SKIPPED: Recycle Bin and additional Host process fixtures' }
    if ($WithInstaller) { Test-Installer } else { Note 'SKIPPED: D-08 installer' }
    Note 'Automated checks finished. Real keyboard, IME, Explorer and display acceptance are NOT implied.'
    if ($StartDesktop) {
        $tree = (New-Item -ItemType Directory -Path (Join-Path $dir '日本語 folder')).FullName
        foreach ($file in 'a.txt','b.txt','c.txt','.hidden.txt') {
            [IO.File]::WriteAllText((Join-Path $tree $file), "Generated fixture: $file")
        }
        $env:FYLER_CONFIG_DIR = Join-Path $dir 'desktop-settings'
        $navigation = New-NavigationFixture $dir $env:FYLER_CONFIG_DIR
        Note "AT-18: :FylerBookmark nav / $navigation / FYLER_CONFIG_DIR=$env:FYLER_CONFIG_DIR"
        $process = Start-Process -FilePath $exe -WorkingDirectory $tree -PassThru -ArgumentList @(
            ('"{0}\a.txt"' -f $tree), ('"{0}\c.txt"' -f $tree))
        Note "MANUAL: PID $($process.Id) / $tree / verify a+c only. Close the test desktop normally."
    }
} finally {
    foreach ($key in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($key,$previous[$key],'Process')
    }
    Pop-Location
}
