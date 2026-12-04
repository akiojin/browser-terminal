# S2 spike helper for the `detached` context: start pred.exe through WMI
# (Win32_Process Create), record its pid in a state file, and exit.
param(
    [Parameter(Mandatory = $true)][string]$Method,
    [Parameter(Mandatory = $true)][string]$Mode,
    [Parameter(Mandatory = $true)][string]$Cell
)
$ErrorActionPreference = 'Stop'
$run = Join-Path $PSScriptRoot 'run'
$stateDir = Join-Path $run 'state'
New-Item -ItemType Directory -Force -Path $stateDir | Out-Null
$pred = Join-Path $run 'pred.exe'
$cmd = '"' + $pred + '" ' + $Method + ' ' + $Mode + ' ' + $Cell
$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
    CommandLine      = $cmd
    CurrentDirectory = $run
}
$state = [ordered]@{
    cell             = $Cell
    context          = 'detached'
    launcher         = 'wmi Win32_Process Create'
    wmi_return_value = [int]$r.ReturnValue
    pred_pid         = [int]$r.ProcessId
    started_ms       = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
}
$state | ConvertTo-Json | Set-Content -Path (Join-Path $stateDir ($Cell + '.json')) -Encoding ascii
