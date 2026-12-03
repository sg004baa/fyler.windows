param(
    [Parameter(Mandatory)] [string] $Hlsl,
    [Parameter(Mandatory)] [string] $Fxc,
    [Parameter(Mandatory)] [string] $SdkVersion,
    [Parameter(Mandatory)] [string] $OutputDirectory
)
$ErrorActionPreference = 'Stop'
$upstream = '0f03b8cc58d15bcf617489822fa5840832258e06'
$expectedHlsl = 'FBFCE2DE66D9F28316E0EE91EA4D7AF73055540D242804BAB613EF2DAA8D1588'
$hlslFile = Get-Item -LiteralPath $Hlsl
$fxcFile = Get-Item -LiteralPath $Fxc
if ((Get-FileHash -LiteralPath $hlslFile.FullName).Hash -ne $expectedHlsl) {
    throw "Expected shaders.hlsl from Zed $upstream"
}
$include = Join-Path $hlslFile.DirectoryName 'alpha_correction.hlsl'
$includeHash = (Get-FileHash -LiteralPath $include).Hash
if ($includeHash -ne 'D37B106F1266B40A0E17478455DFAAC1205214F597E23FBD0A26455C49806BF4') {
    throw "Expected alpha_correction.hlsl from Zed $upstream"
}
$out = New-Item -ItemType Directory -Path $OutputDirectory
$modules = 'quad', 'opaque_quad', 'shadow', 'path_tile', 'underline',
           'monochrome_sprite', 'subpixel_sprite', 'polychrome_sprite'
$shaderOutput = Join-Path $out.FullName 'shaders_bytes.rs'
$constants = foreach ($module in $modules) {
    foreach ($stage in @(@('vertex', 'vs_4_1'), @('fragment', 'ps_4_1'))) {
        $entry = "${module}_$($stage[0])"
        $profile = $stage[1]
        $binary = Join-Path $out.FullName "$entry.dxbc"
        & $fxcFile.FullName /nologo /T $profile /E $entry /Fo $binary /O3 $hlslFile.FullName | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "fxc failed for $entry with exit $LASTEXITCODE" }
        $bytes = [IO.File]::ReadAllBytes($binary)
        if ($bytes.Length -lt 4 -or [Text.Encoding]::ASCII.GetString($bytes, 0, 4) -ne 'DXBC') {
            throw "Invalid shader bytecode for $entry"
        }
        "const $($entry.ToUpperInvariant())_BYTES: &[u8] = &["
        for ($offset = 0; $offset -lt $bytes.Length; $offset += 16) {
            $end = [Math]::Min($offset + 15, $bytes.Length - 1)
            "    $($bytes[$offset..$end] -join ', '),"
        }
        '];'
    }
}
[IO.File]::WriteAllText($shaderOutput, ($constants -join "`n") + "`n")
$compilerDll = Join-Path $fxcFile.DirectoryName 'd3dcompiler_47.dll'
$metadata = [ordered]@{
    zed = $upstream
    hlslSha256 = $expectedHlsl
    hlslIncludeSha256 = $includeHash
    sdk = $SdkVersion
    fxcVersion = $fxcFile.VersionInfo.FileVersion
    fxcSha256 = (Get-FileHash -LiteralPath $fxcFile.FullName).Hash
    compilerDllSha256 = if (Test-Path -LiteralPath $compilerDll) {
        (Get-FileHash -LiteralPath $compilerDll).Hash
    }
    shadersBytesSha256 = (Get-FileHash -LiteralPath $shaderOutput).Hash
}
$metadata | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out.FullName 'shaders-metadata.json') -Encoding utf8
Get-Item -LiteralPath $shaderOutput
