# S5 spike driver: runs one harness on one session and writes
# evidence\<label>-<session>-run<N>.{bin,json,chunks.txt}.
# Every capture gets a fresh, empty APPDATA under work\ so that PSReadLine's
# history file stays inside this directory and starts empty each time; TERM is
# set the way the Node product sets it. Both apply equally to all harnesses.
param(
    [Parameter(Mandatory = $true)][ValidateSet('portable', 'direct', 'node')][string]$Harness,
    [Parameter(Mandatory = $true)][ValidateSet('main', 'jp', 'jp2')][string]$Session,
    [Parameter(Mandatory = $true)][int]$Run,
    [string]$Label = '',
    [string[]]$Extra = @()
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
if (-not $Label) { $Label = $Harness }
$ev = Join-Path $root 'evidence'
$appdata = Join-Path $root ('work\appdata-' + $Label + '-' + $Session + '-run' + $Run)
if (Test-Path $appdata) { Remove-Item -Recurse -Force $appdata }
New-Item -ItemType Directory -Force -Path $ev, $appdata | Out-Null
$prefix = Join-Path $ev ($Label + '-' + $Session + '-run' + $Run)
$sessionFile = 'session-' + $Session + '.txt'
$saved = $env:APPDATA
$savedTerm = $env:TERM
Push-Location $root
try {
    $env:APPDATA = $appdata
    $env:TERM = 'xterm-256color'
    switch ($Harness) {
        'portable' { & (Join-Path $root 'target\release\pty-portable.exe') $sessionFile $prefix @Extra }
        'direct'   { & (Join-Path $root 'target\release\pty-direct.exe') $sessionFile $prefix @Extra }
        'node'     { & node (Join-Path $root 'pty-node.js') $sessionFile $prefix @Extra }
    }
    if ($LASTEXITCODE -ne 0) { throw ('harness exit code ' + $LASTEXITCODE) }
} finally {
    $env:APPDATA = $saved
    $env:TERM = $savedTerm
    Pop-Location
}