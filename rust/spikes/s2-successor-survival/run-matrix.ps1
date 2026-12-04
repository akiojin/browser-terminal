# S2 spike harness: runs the context x method x death matrix sequentially.
# Every cell appends one JSON line to run\results.jsonl. Processes are only
# ever killed by the exact pid recorded for the cell, and only after checking
# that the pid still maps to this spike's own exe path.
param(
    [string]$RunId = 'r1',
    [string[]]$Contexts = @('injob', 'detached'),
    [string[]]$Methods = @('direct', 'relay', 'breakaway'),
    [string[]]$Deaths = @('exit', 'kill', 'treekill')
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$run = Join-Path $root 'run'
$stateDir = Join-Path $run 'state'
$predExe = Join-Path $run 'pred.exe'
$succExe = Join-Path $run 'successor.exe'
$psExe = (Get-Process -Id $PID).Path
$port = 17937
New-Item -ItemType Directory -Force -Path $stateDir | Out-Null

function Get-NowMs { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }

function Write-Log([string]$msg) {
    $line = 't=' + (Get-NowMs) + ' ' + $msg
    Add-Content -Path (Join-Path $run 'harness.log') -Value $line -Encoding ascii
    Write-Host $line
}

# Lines of a run\ log that belong to one cell.
function Get-CellLines([string]$file, [string]$cell) {
    $p = Join-Path $run $file
    if (-not (Test-Path $p)) { return @() }
    $pat = '(^| )cell=' + [regex]::Escape($cell) + '( |$)'
    return @(Get-Content -Path $p | Where-Object { $_ -match $pat })
}

function Get-Field([string]$line, [string]$key) {
    if ($line -match ('(^| )' + $key + '=(\S+)')) { return $Matches[2] }
    return $null
}

# True only when the pid is alive AND is this spike's exe at the given path.
function Test-Ours($id, [string]$exe) {
    if (-not $id) { return $false }
    try {
        $p = Get-Process -Id $id -ErrorAction SilentlyContinue
        return ($null -ne $p -and -not $p.HasExited -and $p.Path -eq $exe)
    } catch { return $false }
}

function Wait-Gone($id, [string]$exe, [int]$timeoutMs) {
    $deadline = (Get-NowMs) + $timeoutMs
    while ((Test-Ours $id $exe) -and (Get-NowMs) -lt $deadline) { Start-Sleep -Milliseconds 100 }
    return (-not (Test-Ours $id $exe))
}

# One TCP connect + read of the reply line; returns the line or an error tag.
function Invoke-Probe {
    $c = New-Object System.Net.Sockets.TcpClient
    try {
        $ar = $c.BeginConnect('127.0.0.1', $port, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne(700)) { return 'connect-timeout' }
        $c.EndConnect($ar)
        $s = $c.GetStream()
        $s.ReadTimeout = 700
        $r = New-Object System.IO.StreamReader($s)
        $line = $r.ReadLine()
        if ($null -eq $line) { return 'empty' }
        return $line
    } catch {
        return 'error:' + $_.Exception.GetBaseException().GetType().Name
    } finally {
        $c.Close()
    }
}

function Invoke-Cell([string]$ctx, [string]$method, [string]$death) {
    $cell = $RunId + '.' + $ctx + '-' + $method + '-' + $death
    $mode = if ($death -eq 'exit') { 'exit' } else { 'wait' }
    $stateFile = Join-Path $stateDir ($cell + '.json')
    Write-Log ('cell=' + $cell + ' phase=begin')

    $pre = Invoke-Probe
    if ($pre -like 'ok*') { throw ('port ' + $port + ' already answers before ' + $cell + ': ' + $pre) }

    # --- start the predecessor -------------------------------------------
    if ($ctx -eq 'injob') {
        $p = Start-Process -FilePath $predExe -ArgumentList $method, $mode, $cell -WorkingDirectory $run -NoNewWindow -PassThru
        $predPid = [int]$p.Id
        $p.Dispose()
        [ordered]@{
            cell = $cell; context = 'injob'; launcher = 'Start-Process -NoNewWindow'
            pred_pid = $predPid; started_ms = (Get-NowMs)
        } | ConvertTo-Json | Set-Content -Path $stateFile -Encoding ascii
    } else {
        & $psExe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $root 'start-detached.ps1') -Method $method -Mode $mode -Cell $cell | Out-Null
        $st = Get-Content -Path $stateFile -Raw | ConvertFrom-Json
        $predPid = [int]$st.pred_pid
    }
    Write-Log ('cell=' + $cell + ' phase=pred-started pred_pid=' + $predPid)

    # --- wait for the successor's first heartbeat (up to 10 s) ------------
    $succPid = $null
    $firstHb = $null
    $deadline = (Get-NowMs) + 10000
    while ((Get-NowMs) -lt $deadline) {
        # @() matters: a one-line result unrolls to a string and $hb[0] would be a char.
        $hb = @(Get-CellLines 'successor-heartbeat.log' $cell)
        if ($hb.Count -gt 0) {
            $firstHb = [int64](Get-Field $hb[0] 't')
            $succPid = [int](Get-Field $hb[0] 'pid')
            break
        }
        Start-Sleep -Milliseconds 200
    }
    Write-Log ('cell=' + $cell + ' phase=first-heartbeat successor_pid=' + $succPid + ' first_hb=' + $firstHb)

    # Evidence: the direct children of pred while it is still alive.
    $children = ''
    try {
        $kids = @(Get-CimInstance -ClassName Win32_Process -Filter ('ParentProcessId=' + $predPid))
        $children = (@($kids | ForEach-Object { $_.Name + ':' + $_.ProcessId }) -join ',')
    } catch { $children = 'query-failed' }

    # --- predecessor death ------------------------------------------------
    $deathNote = ''
    if ($death -eq 'exit') {
        if (Wait-Gone $predPid $predExe 20000) { $deathNote = 'pred exited on its own' }
        else { $deathNote = 'pred still alive 20 s after start' }
    } else {
        if ($firstHb) {
            $w = ($firstHb + 5000) - (Get-NowMs)
            if ($w -gt 0) { Start-Sleep -Milliseconds ([int]$w) }
        }
        if (-not (Test-Ours $predPid $predExe)) {
            $deathNote = 'pred was not alive at death time'
        } elseif ($death -eq 'kill') {
            Stop-Process -Id $predPid -Force
            $deathNote = 'Stop-Process -Force'
        } else {
            $ErrorActionPreference = 'Continue'
            $out = & taskkill.exe /PID $predPid /T /F 2>&1
            $code = $LASTEXITCODE
            $ErrorActionPreference = 'Stop'
            $out | Out-File -FilePath (Join-Path $stateDir ($cell + '.taskkill.txt')) -Encoding utf8
            $deathNote = 'taskkill /T /F exit=' + $code
        }
    }
    $tDeath = Get-NowMs
    Write-Log ('cell=' + $cell + ' phase=death note="' + $deathNote + '"')

    # --- 15 probes, one per second ------------------------------------------
    $answered = 0
    $replies = @()
    for ($i = 1; $i -le 15; $i++) {
        $w = ($tDeath + 1000 * $i) - (Get-NowMs)
        if ($w -gt 0) { Start-Sleep -Milliseconds ([int]$w) }
        $reply = Invoke-Probe
        $ok = ($null -ne $succPid -and $reply -eq ('ok pid=' + $succPid))
        if ($ok) { $answered++ }
        $replies += $reply
        Add-Content -Path (Join-Path $run 'probe.log') -Encoding ascii -Value ('t=' + (Get-NowMs) + ' cell=' + $cell + ' n=' + $i + ' ok=' + $ok + ' reply="' + $reply + '"')
    }
    $tEnd = Get-NowMs

    # --- heartbeat analysis ---------------------------------------------------
    $hbT = @(Get-CellLines 'successor-heartbeat.log' $cell | ForEach-Object { [int64](Get-Field $_ 't') })
    $maxGap = 0
    for ($i = 1; $i -lt $hbT.Count; $i++) {
        $g = $hbT[$i] - $hbT[$i - 1]
        if ($g -gt $maxGap) { $maxGap = $g }
    }
    $hbAfter = @($hbT | Where-Object { $_ -gt $tDeath }).Count
    $tail = if ($hbT.Count -gt 0) { $tEnd - $hbT[$hbT.Count - 1] } else { -1 }
    $hbOk = ($hbT.Count -gt 0 -and $maxGap -le 4000 -and $tail -le 4000)
    $verdict = if ($answered -eq 15 -and $hbOk) { 'PASS' } else { 'FAIL' }

    # --- cleanup by exact pid ---------------------------------------------------
    $succAliveAtEnd = Test-Ours $succPid $succExe
    if ($succAliveAtEnd) { Stop-Process -Id $succPid -Force }
    $succGone = Wait-Gone $succPid $succExe 5000
    $predAliveAtEnd = Test-Ours $predPid $predExe
    if ($predAliveAtEnd) { Stop-Process -Id $predPid -Force }
    $predGone = Wait-Gone $predPid $predExe 5000

    $predResult = @(Get-CellLines 'pred.log' $cell | Where-Object { $_ -match ' phase=result ' })
    $predStatus = if ($predResult.Count -gt 0) { ($predResult[0] -replace '^.* phase=result ', '') } else { 'no-result-line' }

    $res = [ordered]@{
        cell = $cell; context = $ctx; method = $method; death = $death; verdict = $verdict
        answered = $answered; pred_pid = $predPid; successor_pid = $succPid
        pred_spawn = $predStatus; pred_children_before_death = $children; death_note = $deathNote
        t_first_hb = $firstHb; t_death = $tDeath; t_probe_end = $tEnd
        hb_count = $hbT.Count; hb_after_death = $hbAfter; hb_max_gap_ms = $maxGap; hb_tail_ms = $tail
        successor_alive_at_probe_end = $succAliveAtEnd; successor_gone_after_cleanup = $succGone
        pred_alive_at_probe_end = $predAliveAtEnd; pred_gone_after_cleanup = $predGone
        replies = ($replies -join '|')
    }
    Add-Content -Path (Join-Path $run 'results.jsonl') -Encoding ascii -Value ($res | ConvertTo-Json -Compress)
    Write-Log ('cell=' + $cell + ' phase=end verdict=' + $verdict + ' answered=' + $answered + '/15 hb_after_death=' + $hbAfter + ' hb_max_gap_ms=' + $maxGap + ' hb_tail_ms=' + $tail)
    if (-not $succGone -or -not $predGone) { throw ('cleanup failed for ' + $cell + '; stopping the run') }
}

Write-Log ('run=' + $RunId + ' phase=run-begin harness_pid=' + $PID + ' ps=' + $PSVersionTable.PSVersion)
foreach ($ctx in $Contexts) {
    foreach ($method in $Methods) {
        foreach ($death in $Deaths) {
            Invoke-Cell $ctx $method $death
        }
    }
}
Write-Log ('run=' + $RunId + ' phase=run-end')
