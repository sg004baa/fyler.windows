param(
    [Parameter(Mandatory)][ValidateSet('Server', 'Client')][string]$Mode,
    [Parameter(Mandatory)][ValidatePattern('^[a-zA-Z0-9-]{1,48}$')][string]$Id
)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class Phase0Logon
{
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(IntPtr token, int kind, IntPtr data, int size, out int bytes);

    public static ulong Luid(IntPtr token)
    {
        const int TokenStatistics = 10;
        GetTokenInformation(token, TokenStatistics, IntPtr.Zero, 0, out int size);
        if (size < 16) throw new Win32Exception(Marshal.GetLastWin32Error());
        IntPtr data = Marshal.AllocHGlobal(size);
        try
        {
            if (!GetTokenInformation(token, TokenStatistics, data, size, out _))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            // TOKEN_STATISTICS starts with TokenId followed by AuthenticationId.
            return unchecked((ulong)Marshal.ReadInt64(data, 8));
        }
        finally { Marshal.FreeHGlobal(data); }
    }
}
'@

function Get-Key {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        '{0}/{1:x16}' -f $identity.User.Value, [Phase0Logon]::Luid($identity.AccessToken.DangerousGetHandle())
    } finally {
        $identity.Dispose()
    }
}

$name = "fyler-phase0-logon-$Id"
$options = [IO.Pipes.PipeOptions]::Asynchronous -bor [IO.Pipes.PipeOptions]::CurrentUserOnly
$deadline = [Threading.CancellationTokenSource]::new(15000)
$challenge = [byte[]]@(0x46)
$reply = [byte[]]@(0)
$stream = $null
try {
    if ($Mode -eq 'Server') {
        $expected = Get-Key
        $stream = [IO.Pipes.NamedPipeServerStream]::new(
            $name, [IO.Pipes.PipeDirection]::InOut, 1, [IO.Pipes.PipeTransmissionMode]::Byte, $options)
        [Console]::WriteLine('server-ready')
        $stream.WaitForConnectionAsync($deadline.Token).GetAwaiter().GetResult()
        if ($stream.ReadAsync($reply, 0, 1, $deadline.Token).GetAwaiter().GetResult() -ne 1) {
            throw 'No challenge byte'
        }
        $comparison = [pscustomobject]@{ Match = $false }
        $stream.RunAsClient([IO.Pipes.PipeStreamImpersonationWorker]{
            $comparison.Match = (Get-Key) -eq $expected
        })
        $response = [byte[]]@([byte]($comparison.Match -and $reply[0] -eq $challenge[0]))
        $stream.WriteAsync($response, 0, 1, $deadline.Token).GetAwaiter().GetResult()
        [Console]::WriteLine("server-accepted=$($response[0] -eq 1)")
    } else {
        $stream = [IO.Pipes.NamedPipeClientStream]::new(
            '.', $name, [IO.Pipes.PipeDirection]::InOut, $options,
            [Security.Principal.TokenImpersonationLevel]::Identification)
        $stream.ConnectAsync(5000, $deadline.Token).GetAwaiter().GetResult()
        $stream.WriteAsync($challenge, 0, 1, $deadline.Token).GetAwaiter().GetResult()
        if ($stream.ReadAsync($reply, 0, 1, $deadline.Token).GetAwaiter().GetResult() -ne 1) {
            throw 'No response byte'
        }
        [Console]::WriteLine("client-accepted=$($reply[0] -eq 1)")
    }
} finally {
    if ($stream) { $stream.Dispose() }
    $deadline.Dispose()
}
