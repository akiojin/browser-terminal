# S4 spike: replace ONE entry binary (bt or btw) in an install directory with
# a new build. Candidate procedure:
#   rename <entry>.exe -> <entry>.exe.old, copy the new file into place,
#   verify it launches the product, remove <entry>.exe.old.
# Plus two rules this script adds so that it can be re-run after an
# interruption and never leaves zero working entries:
#   - precondition: the sibling entry has no .old pending and launches;
#   - recovery: if <entry>.exe.old already exists, either roll forward (the
#     file in place is the new build and launches) or restore the .old and
#     start over.
# Stage pauses for the kill checks: set REPLACE_PAUSE_AT to one of
#   before-rename, after-rename, mid-copy, after-copy, after-verify
# and the script writes <Install>\replace-paused and waits there.
# Exit codes: 0 done, 1 refused (precondition), 2 verify failed and rolled
# back, 3 replaced but <entry>.exe.old could not be removed.
param(
    [Parameter(Mandatory = $true)][string]$Install,
    [Parameter(Mandatory = $true)][ValidateSet('bt', 'btw')][string]$Entry,
    [Parameter(Mandatory = $true)][string]$NewDir,
    [Parameter(Mandatory = $true)][string]$ExpectVersion
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'lib.ps1')

$path = Join-Path $Install ($Entry + '.exe')
$old = $path + '.old'
$new = Join-Path $NewDir ($Entry + '.exe')
$sibling = if ($Entry -eq 'bt') { 'btw' } else { 'bt' }
$siblingPath = Join-Path $Install ($sibling + '.exe')

function Write-Step([string]$msg) {
    $line = 't=' + (Get-NowMs) + ' pid=' + $PID + ' entry=' + $Entry + ' ' + $msg
    Add-Content -Path (Join-Path $Install 'replace.log') -Value $line -Encoding ascii
    Write-Host $line
}

function Suspend-At([string]$stage) {
    if ($env:REPLACE_PAUSE_AT -eq $stage) {
        Write-Step ('paused at ' + $stage)
        Set-Content -Path (Join-Path $Install 'replace-paused') -Value $stage -Encoding ascii
        Start-Sleep -Seconds 600
    }
}

function Test-New {
    $t = Test-Entry -Install $Install -Entry $Entry
    $good = ($t.ok -and $t.launcher_version -eq $ExpectVersion)
    Write-Step ('verify started=' + $t.started + ' os_error=' + $t.os_error + ' exit=' + $t.exit + ' launcher_version=' + $t.launcher_version + ' good=' + $good)
    return $good
}

Write-Step ('begin expect=' + $ExpectVersion)

# --- precondition: the sibling must be whole before this entry is touched ----
if (Test-Path ($siblingPath + '.old')) {
    Write-Step ('refused: ' + $sibling + '.exe.old exists; finish replacing ' + $sibling + ' first')
    exit 1
}
$s = Test-Entry -Install $Install -Entry $sibling
if (-not $s.ok) {
    Write-Step ('refused: sibling ' + $sibling + ' does not launch (started=' + $s.started + ' os_error=' + $s.os_error + ' exit=' + $s.exit + ')')
    exit 1
}
Write-Step ('sibling ' + $sibling + ' launches, launcher_version=' + $s.launcher_version)

# --- recovery from an interrupted earlier run --------------------------------
if (Test-Path $old) {
    if ((Test-Path $path) -and (Get-Sha $path) -eq (Get-Sha $new) -and (Test-New)) {
        Write-Step 'recovery: new build is in place and launches; rolling forward'
        Remove-Item -Path $old -Force
        Write-Step 'done (rolled forward)'
        exit 0
    }
    Write-Step 'recovery: file in place is missing, partial or not launching; restoring .old'
    if (Test-Path $path) { Remove-Item -Path $path -Force }
    Rename-Item -Path $old -NewName ($Entry + '.exe')
} elseif ((Test-Path $path) -and (Get-Sha $path) -eq (Get-Sha $new)) {
    Write-Step 'already at the new build; nothing to do'
    exit 0
}

# --- the candidate procedure --------------------------------------------------
Suspend-At 'before-rename'
Rename-Item -Path $path -NewName ($Entry + '.exe.old')
Write-Step 'renamed to .old'
Suspend-At 'after-rename'

$bytes = [System.IO.File]::ReadAllBytes($new)
$half = [int]($bytes.Length / 2)
$fs = [System.IO.File]::Open($path, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
try {
    $fs.Write($bytes, 0, $half)
    $fs.Flush($true)
    Suspend-At 'mid-copy'
    $fs.Write($bytes, $half, $bytes.Length - $half)
    $fs.Flush($true)
} finally {
    $fs.Close()
}
Write-Step ('copied ' + $bytes.Length + ' bytes into place')
Suspend-At 'after-copy'

if (-not (Test-New)) {
    Remove-Item -Path $path -Force
    Rename-Item -Path $old -NewName ($Entry + '.exe')
    Write-Step 'verify failed; rolled back to the old build'
    exit 2
}
Suspend-At 'after-verify'

try {
    Remove-Item -Path $old -Force
} catch {
    $e = $_.Exception.GetBaseException()
    Write-Step ('replaced, but could not remove .old: ' + $e.GetType().Name + ' hresult=0x' + ('{0:x8}' -f $e.HResult))
    exit 3
}
Write-Step 'done'
exit 0
