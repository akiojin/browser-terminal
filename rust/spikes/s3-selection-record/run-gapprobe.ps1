# S3 follow-up harness: one gapprobe run. Starts the observers, runs the
# writer for -Seconds, stops the observers, correlates episodes with rename
# calls, and writes evidence\gap-<Name>.txt. Scratch files live under work\.
# Only processes started here are stopped, by their exact pid.
param(
    [Parameter(Mandatory = $true)][string]$Name,
    [int]$Seconds = 240,
    [int]$Open = 0,
    [int]$Attr = 0,
    [int]$Dir = 0,
    [int]$PaceMs = 0,
    [string]$Rename = 'posix'
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$exe = Join-Path $root 'target\release\gapprobe.exe'
$d = Join-Path $root ('work\gap-' + $Name)
$ev = Join-Path $root 'evidence'
if (Test-Path $d) { Remove-Item -Recurse -Force $d }
New-Item -ItemType Directory -Force -Path $d, $ev | Out-Null
[System.IO.File]::WriteAllBytes((Join-Path $d 'selection'), [byte[]]@(97, 10, 98, 10))
$stop = Join-Path $d 'stop'

$observers = @()
$i = 0
foreach ($spec in @(@('open', $Open), @('attr', $Attr), @('dir', $Dir))) {
    for ($k = 0; $k -lt $spec[1]; $k++) {
        $i++
        $out = Join-Path $d ('episodes-' + $spec[0] + '-' + $i + '.txt')
        $p = Start-Process -FilePath $exe -ArgumentList 'observe', $d, $spec[0], $stop, $out -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $d ('observer-' + $i + '.out'))
        $observers += [pscustomobject]@{ proc = $p; file = $out }
    }
}
Start-Sleep -Milliseconds 500
$writerLine = '' + (& $exe writer $d $Seconds $PaceMs $Rename)
Start-Sleep -Milliseconds 300
Set-Content -Path $stop -Value 'stop' -Encoding ascii
foreach ($o in $observers) {
    if (-not $o.proc.WaitForExit(20000)) { Stop-Process -Id $o.proc.Id -Force; throw ('observer ' + $o.proc.Id + ' did not stop') }
}
$summaries = @($observers | ForEach-Object { Get-Content $_.file | Where-Object { $_ -like 'S *' } })
$episodeLines = @($observers | ForEach-Object { Get-Content $_.file | Where-Object { $_ -like 'E *' } })
$files = @($observers | ForEach-Object { $_.file })
$corr = @(& $exe correlate $d @files)

$report = @()
$report += 'run=' + $Name + ' rename=' + $Rename + ' seconds=' + $Seconds + ' pace_ms=' + $PaceMs + ' observers: open=' + $Open + ' attr=' + $Attr + ' dir=' + $Dir
$report += 'writer: ' + $writerLine
$report += 'observer totals:'
$report += $summaries
$report += 'episodes=' + $episodeLines.Count
$report += 'episodes correlated with rename calls:'
$report += $corr
$report += 'raw episode lines (E kind stage code_first code_last failures last_ok_end first_fail_start last_fail_end first_ok_end; QPC ticks):'
$report += $episodeLines
$report | Set-Content -Path (Join-Path $ev ('gap-' + $Name + '.txt')) -Encoding ascii
$report | Select-Object -First (6 + $summaries.Count + $corr.Count) | ForEach-Object { Write-Host $_ }
