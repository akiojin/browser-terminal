# S1 check 1 (part 2): verify >= 10 minutes of heartbeats, then remove the
# temporary Run value and stop the stub (by pid only).
$ErrorActionPreference = 'Stop'
$layout = Join-Path $PSScriptRoot 'layout'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$name   = 'bt-spike-s1'
$state  = Get-Content (Join-Path $PSScriptRoot 'check1-state.json') -Raw | ConvertFrom-Json
$stubPid = [int]$state.stubPid

$alive = Get-CimInstance Win32_Process -Filter "ProcessId=$stubPid AND Name='bt-console.exe'"
"stub pid=$stubPid alive before cleanup: $([bool]$alive)"

$beats = @(Get-Content (Join-Path $layout 'stub-heartbeat.log') | Where-Object { $_ -match " pid=$stubPid$" })
$epochs = @($beats | ForEach-Object { [long]([regex]::Match($_, 'epoch=(\d+)').Groups[1].Value) })
$span = $epochs[-1] - $epochs[0]
$maxGap = 0
for ($i = 1; $i -lt $epochs.Count; $i++) { $g = $epochs[$i] - $epochs[$i - 1]; if ($g -gt $maxGap) { $maxGap = $g } }
"heartbeats from pid ${stubPid}: count=$($beats.Count) span_seconds=$span max_gap_seconds=$maxGap"
"first: $($beats[0])"
"last:  $($beats[-1])"
"survived >= 600 s: $($span -ge 600 -and [bool]$alive)"

$argLines = @(Get-Content (Join-Path $layout 'stub-args.log') | Where-Object { $_ -match " pid=$stubPid " })
"stub-args.log lines for pid ${stubPid}: $($argLines.Count)"
$argLines | ForEach-Object { "  $_" }
"started with exactly --stub: $($argLines.Count -eq 1 -and $argLines[0] -match 'mode=stub argc=1 args=\[.--stub.\] utf16=\[002D 002D 0073 0074 0075 0062\] ')"

Remove-ItemProperty -Path $runKey -Name $name
$left = (Get-Item -Path $runKey).GetValueNames() -contains $name
"Run value '$name' still present after removal: $left"

if ($alive) { Stop-Process -Id $stubPid -Force; Start-Sleep -Seconds 2 }
"stub pid=$stubPid running after stop: $([bool](Get-CimInstance Win32_Process -Filter "ProcessId=$stubPid"))"
$rest = @(Get-CimInstance Win32_Process -Filter "Name='bt-console.exe' OR Name='bt-gui.exe' OR Name='stub-target.exe'" |
    Where-Object { $_.ExecutablePath -like (Join-Path $layout '*') })
"spike processes from layout still running: $($rest.Count)"
