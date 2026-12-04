# Penumbra Windows Hello helper (ADR-0100). Windows PowerShell 5.1.
#
# Reads one request per line from standard input and writes one reply per line,
# until standard input closes. Key names and data are only ever read from
# standard input, never interpolated into this script.
#
#   open <name>              -> penumbra ok <public key>        (creates the key if it is missing)
#   sign <name> <data>       -> penumbra ok <public key> <signature>
#   delete <name>            -> penumbra ok
#
# Failures: "penumbra denied <status>" or "penumbra error <message>".
# Binary values are base64. The public key is a SubjectPublicKeyInfo (DER).

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# Localised error messages must arrive as UTF-8, not in the console code page.
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false

function Reply([string]$text) {
    [Console]::Out.WriteLine("penumbra $text")
    [Console]::Out.Flush()
}

try {
    Add-Type -AssemblyName System.Runtime.WindowsRuntime
    $null = [Windows.Security.Credentials.KeyCredentialManager, Windows.Security.Credentials, ContentType = WindowsRuntime]
    $null = [Windows.Security.Cryptography.CryptographicBuffer, Windows.Security.Cryptography, ContentType = WindowsRuntime]
    $asTask = [System.WindowsRuntimeSystemExtensions].GetMethods() |
        Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 }
    $operation = $asTask | Where-Object { $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' } | Select-Object -First 1
    $action = $asTask | Where-Object { $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction' } | Select-Object -First 1
    $buffers = [System.Runtime.InteropServices.WindowsRuntime.WindowsRuntimeBufferExtensions]
    # Windows PowerShell cannot pass a returned IBuffer to a method directly, so it is invoked by reflection.
    $toArray = $buffers.GetMethods() | Where-Object { $_.Name -eq 'ToArray' -and $_.GetParameters().Count -eq 1 } | Select-Object -First 1
    $manager = [Windows.Security.Credentials.KeyCredentialManager]
} catch {
    Reply "error cannot load the Windows Hello API: $($_.Exception.Message -replace '\s+', ' ')"
    exit 1
}

# How long a person has to answer the Windows Hello prompt.
$promptMilliseconds = 120000

function Await($pending, [type]$type) {
    $task = $operation.MakeGenericMethod($type).Invoke($null, @($pending))
    if (-not $task.Wait($promptMilliseconds)) { throw 'Windows Hello did not answer in time' }
    $task.Result
}

function Base64($buffer) {
    [Convert]::ToBase64String([byte[]]$toArray.Invoke($null, @($buffer)))
}

function Fail($status) {
    if ("$status" -eq 'UserCanceled' -or "$status" -eq 'UserPrefersPassword') {
        Reply "denied $status"
    } else {
        Reply "error Windows Hello answered $status"
    }
}

function OpenKey([string]$name) {
    Await ($manager::OpenAsync($name)) ([Windows.Security.Credentials.KeyCredentialRetrievalResult])
}

while ($null -ne ($line = [Console]::In.ReadLine())) {
    try {
        $request = $line.Trim().Split(' ')
        $command = $request[0]
        $name = $request[1]
        if (-not (Await ($manager::IsSupportedAsync()) ([bool]))) {
            Reply 'error Windows Hello is not set up for this user (set a PIN in the sign-in options)'
            continue
        }
        $found = OpenKey $name
        if ($command -eq 'delete') {
            if ("$($found.Status)" -ne 'Success') {
                Fail $found.Status
                continue
            }
            $task = $action.Invoke($null, @($manager::DeleteAsync($name)))
            if (-not $task.Wait($promptMilliseconds)) { throw 'Windows Hello did not answer in time' }
            Reply 'ok'
            continue
        }
        if ($command -eq 'open' -and "$($found.Status)" -eq 'NotFound') {
            # Never replace an existing key: another process may have enrolled it.
            $option = [Windows.Security.Credentials.KeyCredentialCreationOption]::FailIfExists
            $found = Await ($manager::RequestCreateAsync($name, $option)) ([Windows.Security.Credentials.KeyCredentialRetrievalResult])
            if ("$($found.Status)" -eq 'CredentialAlreadyExists') { $found = OpenKey $name }
        }
        if ("$($found.Status)" -ne 'Success') {
            Fail $found.Status
            continue
        }
        $key = $found.Credential
        $public = Base64 $key.RetrievePublicKey()
        if ($command -eq 'open') {
            Reply "ok $public"
        } elseif ($command -eq 'sign') {
            $data = $buffers::AsBuffer([Convert]::FromBase64String($request[2]))
            $signed = Await ($key.RequestSignAsync($data)) ([Windows.Security.Credentials.KeyCredentialOperationResult])
            if ("$($signed.Status)" -ne 'Success') {
                Fail $signed.Status
                continue
            }
            Reply "ok $public $(Base64 $signed.Result)"
        } else {
            Reply 'error unknown request'
        }
    } catch {
        Reply "error $($_.Exception.Message -replace '\s+', ' ')"
    }
}
