# Offline only. Use a synthetic API and a disposable log; never load a config.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$Revision = 'a' * 40
$Record = 'seat-console-update'
$authorization = @{Parameter=[guid]::NewGuid().ToString('N')}
$root = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))).FullName
$log = Join-Path $root "$Record.log"
$clientSource = Get-Content -Raw -LiteralPath "$PSScriptRoot\check-observer.ps1"
$readerSource = Get-Content -Raw -LiteralPath "$PSScriptRoot\read-observations.ps1"
# Load only the result collector, never the real HTTP or credential code.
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
        & ([scriptblock]::Create($source)) -Revision $Revision -Tag $tag -Record $Record
    } finally { [Console]::SetOut($previous) }
    return @{session='abcd1234'; name=$fake.name; text=$fake.command + $writer.ToString()}
}
try {
    @("ignored $($authorization.Parameter)",'BT291_ROUTE {"phase":"handover"}') | Set-Content -LiteralPath $log
    $json = Receive-Observations
    if ($json -ne '[{"event":"BT291_ROUTE","data":{"phase":"handover"}}]') { throw 'Unexpected output' }
    'BT291_ROUTE {"phase":"' + $authorization.Parameter + '"}' | Set-Content -LiteralPath $log
    $rejected = $false
    try { $null = Receive-Observations } catch { $rejected = $_.Exception.Message -eq 'Secret' }
    if (!$rejected) { throw 'Unsafe output' }
    Write-Host 'Synthetic observer checks passed.'
} finally {
    Remove-Item -LiteralPath $log -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $root
}
