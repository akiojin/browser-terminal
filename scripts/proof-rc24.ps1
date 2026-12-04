# Two-hop self-update proof: rc.22 -> rc.23 -> rc.24 (Issue #68 verification).
# Runs detached (launched via WMI Win32_Process Create) so it survives the
# server restarts it drives. Everything is recorded to proof-rc24.log next
# to this script. ASCII-only on purpose (detached PowerShell + Japanese paths).
$dir = Join-Path $env:USERPROFILE 'tools\browser-terminal'
Set-Location $dir
$log = Join-Path $dir 'proof-rc24.log'
$resFile = Join-Path $env:APPDATA 'browser-terminal\update-result.json'

function L([string]$m) {
  Add-Content -Path $log -Value ("{0} {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $m)
}

function ServerPid {
  $p = Get-CimInstance Win32_Process -Filter "Name='node.exe'" |
    Where-Object { $_.CommandLine -match 'tray\.js' } | Select-Object -First 1
  if ($p) { return [int]$p.ProcessId } else { return 0 }
}

function StartServer([string]$why) {
  L "starting server ($why)"
  Start-Process node -ArgumentList 'src\tray.js' -WorkingDirectory $dir -WindowStyle Hidden
  for ($i = 0; $i -lt 24; $i++) {
    Start-Sleep -Seconds 5
    if ((ServerPid) -ne 0) { L ("server up pid={0}" -f (ServerPid)); return }
  }
  L 'server did not come up within 120s'
}

function KillShells {
  $sp = ServerPid
  if ($sp -eq 0) { return }
  Get-CimInstance Win32_Process |
    Where-Object { $_.ParentProcessId -eq $sp -and $_.Name -ne 'node.exe' } |
    ForEach-Object {
      L ("kill shell child pid={0} name={1}" -f $_.ProcessId, $_.Name)
      Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
    }
}

function ApplyHop([int]$hop) {
  L "=== hop $hop begin ==="
  if ((ServerPid) -eq 0) { StartServer "before hop $hop" }
  KillShells
  Start-Sleep -Seconds 2
  $before = ''
  if (Test-Path $resFile) { $before = (Get-Item $resFile).LastWriteTimeUtc.ToString('o') }
  & node src\tray.js update apply 2>&1 | ForEach-Object { L "apply: $_" }
  $seen = $false
  for ($i = 0; $i -lt 60; $i++) {
    Start-Sleep -Seconds 5
    if (Test-Path $resFile) {
      $stamp = (Get-Item $resFile).LastWriteTimeUtc.ToString('o')
      if ($stamp -ne $before) {
        L ("result file: " + (Get-Content $resFile -Raw))
        $seen = $true
        break
      }
    }
  }
  if (-not $seen) { L 'result file did not change within 300s' }
  Start-Sleep -Seconds 20
  L ("server pid 20s after hop {0}: {1}" -f $hop, (ServerPid))
  & node src\tray.js status 2>&1 | ForEach-Object { L "status: $_" }
  L "=== hop $hop end ==="
}

L 'proof start'
ApplyHop 1
ApplyHop 2
L 'proof done'
