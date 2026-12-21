# Offline only. Use a synthetic API and a disposable log; never load a config.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$Revision = 'a' * 40
$Record = 'seat-console-update'
$Attempt = ''
$Stderr = $false
$retryId = [guid]::NewGuid().ToString('N')
$authorization = @{Parameter=[guid]::NewGuid().ToString('N')}
$root = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))).FullName
$log = Join-Path $root "$Record.log"
$retryRoot = (New-Item -ItemType Directory -Path "$root-retry-$retryId").FullName
$retryLog = Join-Path $retryRoot "$Record.log"
$clientSource = Get-Content -Raw -LiteralPath "$PSScriptRoot\check-observer.ps1"
$readerSource = Get-Content -Raw -LiteralPath "$PSScriptRoot\read-observations.ps1"
# Load the listener check and result collector, never the real HTTP or credential code.
$listener = [scriptblock]::Create($clientSource).Ast.Find({
    param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Assert-ObserverListener'
},$true)
. ([scriptblock]::Create($listener.Extent.Text))
$fn = [scriptblock]::Create($clientSource).Ast.Find({
    param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Receive-Observations'
},$true)
. ([scriptblock]::Create($fn.Extent.Text.Replace('$PSScriptRoot', '$testScripts')))
$testScripts = $PSScriptRoot
$fake = @{}
function Send-ObserverRequest($Path, $Body) {
    if ($Path -eq '/api/sessions') {
        $fake.name = $Body.name
        return @{id='abcd1234'; name=$fake.name; assignment=0; alive=$true}
    }
    if ($Path -eq '/api/exec') {
        if ($Body.expected_name -ne $fake.name -or $Body.session -ne 'abcd1234' -or
            $Body.expected_session -ne $Body.session -or $Body.command.Contains($authorization.Parameter)) { throw 'Target' }
        $null = [scriptblock]::Create($Body.command)
        $fake.command = $Body.command
        return @{ok=$true; session=$Body.session; seq=12}
    }
    if ($Path -ne '/api/transcript?session=abcd1234&since=12') { throw 'Unexpected request' }
    $tag = $fake.name.Substring(6)
    $source = $readerSource -replace '(?m)^\$base = Join-Path .*$', '$base = $root'
    $writer = [IO.StringWriter]::new()
    $previous = [Console]::Out
    try {
        [Console]::SetOut($writer)
        $options = @{}
        if ($fake.command -match "-Attempt '([a-f0-9]{32})'") { $options.Attempt = $Matches[1] }
        if ($fake.command.Contains(' -Stderr')) { $options.Stderr = $true }
        & ([scriptblock]::Create($source)) -Revision $Revision -Tag $tag -Record $Record @options
    } finally { [Console]::SetOut($previous) }
    return @{session='abcd1234'; name=$fake.name; text=$fake.command + $writer.ToString()}
}
try {
    if ($IsWindows) {
        # Run the real decision sequence against synthetic metadata and lines.
        # Exclude HTTP implementations entirely. No socket or account lookup.
        $probe = $clientSource.Substring($clientSource.LastIndexOf('try {', $clientSource.IndexOf('if ($OwnerCheck)')))
        $probe = $probe.Replace('[IO.File]::ReadAllLines($file)', '$fixture')
        $probe = $probe -replace '(?m)^    \$expectedOwner = .*$', '    $expectedOwner = "owner"'
        $probe = $probe.Replace('exit 1','return')
        $probe = [scriptblock]::Create($probe)
        & {
            $Port = 50001
            $ObserverPid = 15
            $OwnerCheck = $false
            $client = $result = $null
            $user = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
            $rights = [Security.AccessControl.FileSystemRights]
            function Read-LocalInput { 'C:\fixture\BT291\observer' }
            function Get-Item { @{Attributes=0;CreationTimeUtc=1;LastWriteTimeUtc=1} }
            function Get-Acl {
                if ($failure -eq 'access:metadata') { throw 'sensitive' }
                $a = [pscustomobject]@{AreAccessRulesProtected=$true}
                $a | Add-Member ScriptMethod GetOwner { @{Value='owner'} }
                $a | Add-Member ScriptMethod GetAccessRules {
                    @{AccessControlType='Allow';IdentityReference=@{Value='owner'};FileSystemRights=$rights::FullControl}
                    @{AccessControlType='Allow';IdentityReference=@{Value=$user};FileSystemRights=($rights::Read -bor $rights::Synchronize)}
                }
                $a
            }
            function Get-CimInstance($Namespace,$ClassName,$Filter,$Property,$ErrorAction) {
                if ($Namespace -ne 'root/StandardCimv2' -or $ClassName -ne 'MSFT_NetTCPConnection' -or
                    $Filter -ne "LocalPort=$Port AND State=2" -or $ErrorAction -ne 'Stop') { throw 'Wrong query' }
                $row = @{LocalAddress='127.0.0.1';LocalPort=$Port;State=2;OwningProcess=$ObserverPid}
                switch ($failure) {
                    'listener:query' { throw 'sensitive' }
                    'listener' { return }
                    'duplicate' { $row.Clone(); $row.LocalAddress = '::1' }
                    'wildcard' { $row.LocalAddress = '0.0.0.0' }
                    'ipv6' { $row.LocalAddress = '::1' }
                    'pid' { $row.OwningProcess++ }
                    'port' { $row.LocalPort++ }
                    'state' { $row.State++ }
                }
                $row
            }
            function Send-ObserverRequest { throw 'sensitive' }
            foreach ($failure in 'access:metadata','listener:query','listener','duplicate','wildcard','ipv6',
                                  'pid','port','state','config:format','version') {
                $fixture = @('bind = "127.0.0.1"', "port = $Port", 'api_enabled = true',
                    'tray_enabled = false','persist_sessions = false','shell = "pwsh.exe"',
                    ('token = "' + ('A' * 43) + '="'))
                if ($failure -eq 'config:format') { $fixture[6] = 'sensitive' }
                $actual = & $probe 6>&1
                $expected = if ($failure -in 'duplicate','wildcard','ipv6','pid','port','state') { 'listener' } else { $failure }
                if ("$actual" -cne "Observer check failed at $expected. Stop.") { throw "Wrong diagnostic for $failure" }
            }
        }
    }
    @("ignored $($authorization.Parameter)",'BT291_ROUTE {"phase":"handover"}') | Set-Content -LiteralPath $log
    $json = Receive-Observations
    if ($json -ne '[{"event":"BT291_ROUTE","data":{"phase":"handover"}}]') { throw 'Unexpected output' }
    @('BT291_DRIVER {"process":{"pid":10},"ambient":{"in_job":false}}',
      'BT291_CONTROL {"phase":"cold"}',
      'BT291_RESTORE {"context":{"ambient":{"in_job":false}}}') | Set-Content -LiteralPath $log
    $events = Receive-Observations | ConvertFrom-Json
    if (($events.event -join ',') -ne 'BT291_DRIVER,BT291_CONTROL,BT291_RESTORE') { throw 'Missing driver or restore' }
    $Record = 'ancestry'
    '[{"pid":11,"ambient":{"in_job":false,"limit_flags":null},"path":"omit"}]' | Set-Content "$root\ancestry.json"
    $chain = Receive-Observations | ConvertFrom-Json
    if ($chain.pid -ne 11 -or $chain.ambient.in_job -ne $false -or $chain.PSObject.Properties['path']) {
        throw 'Wrong ancestry'
    }
    $Record = 'seat-console-update'
    'BT291_ROUTE {"phase":"' + $authorization.Parameter + '"}' | Set-Content -LiteralPath $log
    $rejected = $false
    try { $null = Receive-Observations } catch { $rejected = $_.Exception.Message -eq 'Secret' }
    if (!$rejected) { throw 'Unsafe output' }
    $Attempt = $retryId
    'BT291_ROUTE {"phase":"retry"}' | Set-Content -LiteralPath $retryLog
    if ((Receive-Observations) -ne '[{"event":"BT291_ROUTE","data":{"phase":"retry"}}]') { throw 'Wrong attempt' }
    $Stderr = $true
    @("panicked at $($authorization.Parameter)",'timed out: sensitive text','Authorization: Bearer secret') |
        Set-Content -LiteralPath "$retryLog.err"
    $json = Receive-Observations
    $summary = $json | ConvertFrom-Json
    if ($summary.attempt -ne $retryId -or $summary.counts.panic -ne 1 -or $summary.counts.timeout -ne 1 -or
        $summary.counts.other -ne 1 -or $json -match 'sensitive|Authorization|secret') { throw 'Incorrect stderr summary' }
    Write-Host 'Synthetic observer checks passed.'
} finally {
    Remove-Item -LiteralPath $retryLog,"$retryLog.err" -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $retryRoot
    Remove-Item -LiteralPath $log,"$root\ancestry.json" -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $root
}
