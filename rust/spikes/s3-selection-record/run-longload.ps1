# S3 follow-up harness: long concurrent flip/read load with several reader
# processes. The rename and re-read modes come from the caller's environment
# (SELREC_RENAME, SELREC_REREAD). Writes evidence\<Name>.json. Only processes
# started here are stopped, by their exact pid.
param(
    [Parameter(Mandatory = $true)][string]$Name,
    [int]$Flips = 140000,
    [int]$Readers = 6
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$exe = Join-Path $root 'target\release\selrec.exe'
$d = Join-Path $root ('work\' + $Name)
$ev = Join-Path $root 'evidence'
if (Test-Path $d) { Remove-Item -Recurse -Force $d }
New-Item -ItemType Directory -Force -Path $d, $ev | Out-Null
$stop = Join-Path $d 'stop'
& $exe write $d a b | Out-Null
$procs = @()
for ($i = 1; $i -le $Readers; $i++) {
    $procs += Start-Process -FilePath $exe -ArgumentList 'readloop', $d, $stop -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $d ('reader-' + $i + '.out'))
}
Start-Sleep -Milliseconds 500
$t0 = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
$writer = '' + (& $exe flip $d $Flips)
$wall = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - $t0
Start-Sleep -Milliseconds 300
Set-Content -Path $stop -Value 'stop' -Encoding ascii
foreach ($p in $procs) { if (-not $p.WaitForExit(30000)) { Stop-Process -Id $p.Id -Force; throw ('reader ' + $p.Id + ' did not stop') } }
$lines = @(1..$Readers | ForEach-Object { (Get-Content (Join-Path $d ('reader-' + $_ + '.out')) -Raw).Trim() })
$sum = [ordered]@{}
foreach ($l in $lines) {
    foreach ($m in [regex]::Matches($l, '(\w+)=(\d+)')) {
        $k = $m.Groups[1].Value; $v = [int64]$m.Groups[2].Value
        if ($k -eq 'max_rereads_one_read') { if (-not $sum.Contains($k) -or $v -gt $sum[$k]) { $sum[$k] = $v } }
        else { $sum[$k] = [int64]$sum[$k] + $v }
    }
}
$anomFile = Join-Path $d 'readloop-anomalies.log'
$anoms = if (Test-Path $anomFile) { @(Get-Content $anomFile | Select-Object -First 50) } else { @() }
$pass = ($writer -match (' ok=' + $Flips + ' failed=0 ')) -and $sum['reads'] -gt 0 -and (($sum['state_a_b'] + $sum['state_c_a']) -eq $sum['reads'])
$state = '' + ((& $exe read $d) -join '; ')
[ordered]@{
    run = $Name; verdict = $(if ($pass) { 'PASS' } else { 'FAIL' }); rename_mode = '' + $env:SELREC_RENAME; reread_mode = '' + $env:SELREC_REREAD
    flips = $Flips; readers = $Readers; flip_wall_ms = $wall; writer = $writer; readers_sum = $sum; reader_lines = $lines
    final_read = $state; leftover_temp_files = @(Get-ChildItem -Path $d -Filter 'selection.tmp.*').Count; anomalies_first_50 = $anoms
} | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $ev ($Name + '.json')) -Encoding ascii
Write-Host ($Name + ' ' + $(if ($pass) { 'PASS' } else { 'FAIL' }) + ' wall_ms=' + $wall + ' | ' + $writer + ' | ' + (($sum.GetEnumerator() | ForEach-Object { $_.Key + '=' + $_.Value }) -join ' '))