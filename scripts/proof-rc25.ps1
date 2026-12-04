# One-hop self-update proof: rc.24 -> rc.25 (Issue #68 fix verification).
# This hop is the first apply run by the FIXED worker (rc.23+): it must log its
# restart plan + spawned PID + two confirmations to update.log, and record the
# separate "restart" axis in update-result.json.
# Runs detached (WMI Win32_Process Create) so it survives the server restart.
# ASCII-only on purpose (detached PowerShell + Japanese paths).
$dir = Join-Path $env:USERPROFILE 'tools\browser-terminal'
Set-Location $dir
$log = Join-Path $dir 'proof-rc25.log'
$resFile = Join-Path $env:APPDATA 'browser-terminal\update-result.json'
$updLog = Join-Path $env:APPDATA 'browser-terminal\update.log'

function L([string]$m) {
  Add-Content -Path $log -Value ("{0} {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $m)
}

function ServerPid {
  $p = Get-CimInstance Win32_Process -Filter "Name='node.exe'" |
    Where-Object { $_.CommandLine -match 'server\.js|tray\.js' } | Select-Object -First 1
  if ($p) { return [int]$p.ProcessId } else { return 0 }
}

L 'proof start'
$before = ''
if (Test-Path $resFile) { $before = (Get-Content $resFile -Raw) }

# End the server's shell children so the session guard passes legitimately.
$sp = ServerPid
L ("server pid before kill: {0}" -f $sp)
if ($sp -ne 0) {
  Get-CimInstance Win32_Process |
    Where-Object { $_.ParentProcessId -eq $sp -and $_.Name -ne 'node.exe' } |
    ForEach-Object {
      L ("kill shell child pid={0} name={1}" -f $_.ProcessId, $_.Name)
      Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
    }
}
Start-Sleep -Seconds 2

& node src\tray.js update apply 2>&1 | ForEach-Object { L "apply: $_" }

$seen = $false
for ($i = 0; $i -lt 72; $i++) {
  Start-Sleep -Seconds 5
  if (Test-Path $resFile) {
    $now = (Get-Content $resFile -Raw)
    if ($now -ne $before) {
      L ("result file: " + $now)
      $seen = $true
      break
    }
  }
}
if (-not $seen) { L 'result file did not change within 360s' }

Start-Sleep -Seconds 30
L ("server pid 30s after apply: {0}" -f (ServerPid))
& node src\tray.js status 2>&1 | ForEach-Object { L "status: $_" }
Start-Sleep -Seconds 60
L ("server pid 90s after apply: {0}" -f (ServerPid))
& node src\tray.js status 2>&1 | ForEach-Object { L "status: $_" }
if (Test-Path $updLog) {
  L '--- update.log tail ---'
  Get-Content $updLog -Tail 30 | ForEach-Object { L "updatelog: $_" }
}
L 'proof done'
