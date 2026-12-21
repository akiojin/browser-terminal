#requires -Version 7.4
# Run on the observing side after A has identified the exact disposable copy.
# This probe has no arbitrary URL, command, response or header output.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][int]$ObserverPid,
    [Parameter(Mandatory)][ValidateRange(1,65535)][int]$Port,
    [string]$Account = 'BT291A',
    [switch]$OwnerCheck,
    [ValidatePattern('\A[a-f0-9]{40}\z')][string]$Revision,
    [ValidatePattern('\A[a-f0-9]{32}\z')][string]$Attempt,
    [switch]$Stderr,
    [ValidatePattern('\A(index|ancestry|(seat|area)-(console|job|inside)-(update|kill|tree)|both-(2\+3|4b|5-output|5-blocked)-paired)\z')]
    [string]$Record
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$VerbosePreference = $DebugPreference = 'SilentlyContinue'
if (($Attempt -or $Stderr) -and !$Record) { throw 'Record required' }
if ($Stderr -and $Record -in 'index','ancestry') { throw 'Select a driver record' }
$ok = $false
$script:stage = 'location'
$client = $result = $null
function Read-LocalInput([string]$Prompt) {
    if ([Console]::IsInputRedirected) { return [Console]::ReadLine() }
    Read-Host $Prompt -MaskInput
}
# Use the local TCP provider directly, without NetTCPIP/WinCompat. State 2
# is Listen. Count both address families before checking the address and PID.
function Assert-ObserverListener {
    $nextStage = $script:stage
    $script:stage = 'listener:query'
    $listeners = @(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetTCPConnection `
        -Filter "LocalPort=$Port AND State=2" -Property LocalAddress,LocalPort,State,OwningProcess -ErrorAction Stop)
    $script:stage = 'listener'
    if ($listeners.Count -ne 1 -or $listeners[0].State -ne 2 -or $listeners[0].LocalPort -ne $Port -or
        $listeners[0].LocalAddress -ne '127.0.0.1' -or
        $listeners[0].OwningProcess -ne $ObserverPid) { throw 'Listener' }
    $script:stage = $nextStage
}
# All paths are chosen below. Never return a request, transcript or error body.
function Send-ObserverRequest([string]$Path, $Body) {
    Assert-ObserverListener
    $method = if ($null -eq $Body) { [Net.Http.HttpMethod]::Get } else { [Net.Http.HttpMethod]::Post }
    $request = [Net.Http.HttpRequestMessage]::new($method, "http://127.0.0.1:$Port$Path")
    $response = $null
    try {
        $request.Headers.Authorization = $authorization
        if ($null -ne $Body) {
            $request.Content = [Net.Http.StringContent]::new(($Body | ConvertTo-Json -Compress),[Text.Encoding]::UTF8,'application/json')
        }
        $response = $client.Send($request)
        if ($response.StatusCode -ne 200) { throw 'HTTP' }
        return ($response.Content.ReadAsStringAsync().GetAwaiter().GetResult() | ConvertFrom-Json)
    } finally {
        if ($response) { $response.Dispose() }
        $request.Dispose()
    }
}

function Receive-Observations {
    $tag = [guid]::NewGuid().ToString('N')
    $name = "bt291-$tag"
    $seat = Send-ObserverRequest '/api/sessions' @{name=$name}
    if ($seat.id -cnotmatch '\A[0-9a-f]{8}\z' -or $seat.name -cne $name -or !$seat.alive) { throw 'Seat' }
    $hash = (Get-FileHash -LiteralPath "$PSScriptRoot\read-observations.ps1" -Algorithm SHA256).Hash
    # Only the checked-in reader is allowed, with strictly enumerated inputs.
    $options = ''
    if ($Attempt) { $options += " -Attempt '$Attempt'" }
    if ($Stderr) { $options += ' -Stderr' }
    $cmd = '$r=Join-Path $env:LOCALAPPDATA "BT291\src\rust\spikes\291\read-observations.ps1";' +
           'if ((Get-FileHash -LiteralPath $r).Hash -eq "' + $hash + '") { & $r ' +
           "-Revision '$Revision' -Tag '$tag' -Record '$Record'$options }"
    $sent = Send-ObserverRequest '/api/exec' @{
        session=$seat.id; expected_session=$seat.id; expected_name=$name
        expected_assignment=$seat.assignment; command=$cmd
    }
    if (!$sent.ok -or $sent.session -ne $seat.id) { throw 'Exec' }
    $since = [uint64]$sent.seq
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    do {
        Start-Sleep -Milliseconds 300
        $view = Send-ObserverRequest "/api/transcript?session=$($seat.id)&since=$since" $null
        if ($view.session -ne $seat.id -or $view.name -ne $name) { throw 'Wrong reply' }
        if ($view.text -cmatch "BEGIN$tag\s+([A-Za-z0-9+/=\s]+?)\s+END$tag") {
            $buf = [IO.MemoryStream]::new([Convert]::FromBase64String($Matches[1]))
            $zip = [IO.Compression.GZipStream]::new($buf,[IO.Compression.CompressionMode]::Decompress)
            $reader = [IO.StreamReader]::new($zip)
            try {
                $json = $reader.ReadToEnd()
                if ($json.Contains($authorization.Parameter)) { throw 'Secret' }
                $null = ConvertFrom-Json -InputObject $json
                return $json
            } finally { $reader.Dispose() }
        }
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Observation timeout'
}
try {
    if ($OwnerCheck) {
        if ($Record -or $Revision -or $Attempt -or $Stderr) { throw 'Metadata only' }
        $folder = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'BT291\observer'
    } else {
        $folder = Read-LocalInput 'Absolute local path of A observer directory'
    }
    if ($folder -notmatch '^[A-Za-z]:\\.+\\BT291\\observer$' -or $Port -eq 17337) { throw 'Location' }
    $script:stage = 'access:metadata'
    $file = Join-Path $folder 'config.toml'
    $acl = Get-Acl -LiteralPath $file
    if ((Get-Item -LiteralPath $file).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Link' }
    $script:stage = 'access:identity'
    $sid = [Security.Principal.SecurityIdentifier]
    $rules = $acl.GetAccessRules($true,$true,$sid)
    $self = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $owner = $acl.GetOwner($sid).Value
    $expectedOwner = [Security.Principal.NTAccount]::new($env:COMPUTERNAME, $Account).Translate($sid).Value
    $script:stage = 'access:owner'
    if ($owner -ne $expectedOwner) { throw 'Owner' }
    $script:stage = 'access:acl'
    if ($OwnerCheck) {
        if ($self -ne $owner) { throw 'Wrong owner logon' }
        $reader = [Security.Principal.SecurityIdentifier]::new((Read-LocalInput 'Expected normal account SID')).Value
    } else { $reader = $self }
    if (!$acl.AreAccessRulesProtected -or $owner -eq $reader -or $rules.Count -ne 2) { throw 'ACL' }
    $seen = @{}
    foreach ($rule in $rules) {
        $id = $rule.IdentityReference.Value
        if ($rule.AccessControlType -ne 'Allow' -or $id -notin @($owner,$reader) -or $seen.ContainsKey($id)) { throw 'ACL' }
        $seen[$id] = $true
        if ($id -eq $owner -and $rule.FileSystemRights -ne [Security.AccessControl.FileSystemRights]::FullControl) { throw 'ACL' }
        if ($id -eq $reader -and
            $rule.FileSystemRights -ne ([Security.AccessControl.FileSystemRights]::Read -bor
                [Security.AccessControl.FileSystemRights]::Synchronize)) { throw 'Reader must be read only' }
    }
    Assert-ObserverListener
    if ($OwnerCheck) {
        $script:stage = 'listener:copy'
        $copy = Get-Process -Id $ObserverPid
        if ($copy.Path -ne "$folder\browser-terminal.exe" -or $copy.SessionId -ne (Get-Process -Id $PID).SessionId) {
            throw 'Wrong observer copy'
        }
        Write-Host 'Owner ACL and listener verified locally only.'
        return
    }
    $script:stage = 'access:read'
    $before = Get-Item -LiteralPath $file
    # Only accept the exact file format generated by the A bootstrap.
    $lines = [IO.File]::ReadAllLines($file)
    $script:stage = 'config:format'
    if ($lines.Count -ne 7 -or $lines[0] -cne 'bind = "127.0.0.1"' -or
        $lines[1] -cne "port = $Port" -or $lines[2] -cne 'api_enabled = true' -or
        $lines[3] -cne 'tray_enabled = false' -or $lines[4] -cne 'persist_sessions = false' -or
        $lines[5] -cne 'shell = "pwsh.exe"' -or $lines[6] -cnotmatch '^token = "([a-zA-Z0-9+/]{43}=)"$') {
        throw 'Format'
    }
    $authorization = [Net.Http.Headers.AuthenticationHeaderValue]::new('Bearer', $Matches[1])
    $script:stage = 'access:recheck'
    $after = Get-Item -LiteralPath $file
    if ($before.CreationTimeUtc -ne $after.CreationTimeUtc -or $before.LastWriteTimeUtc -ne $after.LastWriteTimeUtc) {
        throw 'Changed'
    }
    $script:stage = 'version'
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.UseProxy = $handler.AllowAutoRedirect = $handler.UseCookies = $false
    $client = [Net.Http.HttpClient]::new($handler)
    $client.Timeout = [TimeSpan]::FromSeconds(5)
    $client.MaxResponseContentBufferSize = 524288
    $version = Send-ObserverRequest '/version' $null
    if ($version.name -cne 'browser-terminal' -or $version.pid -ne $ObserverPid) { throw 'Identity' }
    if ($Record) {
        $script:stage = 'record'
        if (!$Revision) { throw 'Missing revision' }
        $result = Receive-Observations
    }
    $ok = $true
} catch {
    $ok = $false
} finally {
    if ($client) { $client.Dispose() }
}
if (!$ok) { Write-Host "Observer check failed at $script:stage. Stop."; exit 1 }
if ($result) { Write-Output $result } else { Write-Host 'Observer PID verified.' }
