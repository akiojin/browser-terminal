# S3 spike harness: runs checks 1-4 against target\release\selrec.exe and
# writes evidence\check*.json / *.txt. Scratch directories live under work\.
# Only processes started here are ever stopped, by their exact pid.
# -Tag names a variant run (e.g. 'posix' with $env:SELREC_RENAME='posix'): it is
# appended to the evidence and work names so earlier evidence is not overwritten.
param([string[]]$Checks = @('1', '2', '3', '4'), [string]$Tag = '')
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$exe = Join-Path $root 'target\release\selrec.exe'
$work = Join-Path $root 'work'
$ev = Join-Path $root 'evidence'
$psExe = (Get-Process -Id $PID).Path
New-Item -ItemType Directory -Force -Path $work, $ev | Out-Null

function Get-NowMs { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }

function New-WorkDir([string]$name) {
    $d = Join-Path $work $name
    if (Test-Path $d) { Remove-Item -Recurse -Force $d }
    New-Item -ItemType Directory -Force -Path $d | Out-Null
    return $d
}

# Run selrec and return its exit code and output as one line ("; "-joined).
function Invoke-Selrec([string[]]$arguments) {
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $out = & $exe @arguments 2>&1
    $code = $LASTEXITCODE
    $ErrorActionPreference = $prev
    return [pscustomobject]@{ code = $code; text = (@($out | ForEach-Object { '' + $_ }) -join '; ') }
}

# "a/b", "c/none", "no-record", "malformed:..." etc. from a `read`.
function Read-State([string]$dir) {
    $r = Invoke-Selrec @('read', $dir)
    if ($r.text -match '^confirmed=(\S+); previous=(\S+);') { return ($Matches[1] + '/' + $Matches[2]) }
    if ($r.text -match '^error (\S+);') { return $Matches[1] }
    return 'unparsed:' + $r.text
}

function Save-Json([string]$name, $obj) {
    $obj | ConvertTo-Json -Depth 6 | Set-Content -Path (Join-Path $ev $name) -Encoding ascii
}

# ---- check 1: concurrent flip/read integrity -------------------------------
function Invoke-Check1([string]$name, [int]$flips) {
    $d = New-WorkDir $name
    $stop = Join-Path $d 'stop'
    $readerOut = Join-Path $d 'reader.out'
    (Invoke-Selrec @('write', $d, 'a', 'b')) | Out-Null
    $reader = Start-Process -FilePath $exe -ArgumentList 'readloop', $d, $stop -NoNewWindow -PassThru -RedirectStandardOutput $readerOut
    Start-Sleep -Milliseconds 300
    $t0 = Get-NowMs
    $flip = Invoke-Selrec @('flip', $d, ('' + $flips))
    $flipMs = (Get-NowMs) - $t0
    Start-Sleep -Milliseconds 300
    Set-Content -Path $stop -Value 'stop' -Encoding ascii
    if (-not $reader.WaitForExit(15000)) { Stop-Process -Id $reader.Id -Force; throw 'reader did not stop' }
    $readerLine = (Get-Content -Path $readerOut -Raw).Trim()
    $anomFile = Join-Path $d 'readloop-anomalies.log'
    $anoms = if (Test-Path $anomFile) { @(Get-Content $anomFile | Select-Object -First 50) } else { @() }
    $f = @{}
    foreach ($m in [regex]::Matches($readerLine, '(\w+)=(\d+)')) { $f[$m.Groups[1].Value] = [int64]$m.Groups[2].Value }
    $pass = ($flip.text -match (' ok=' + $flips + ' failed=0 ')) -and $f['reads'] -gt 0 -and
        (($f['state_a_b'] + $f['state_c_a']) -eq $f['reads']) -and $f['state_a_b'] -gt 0 -and $f['state_c_a'] -gt 0
    $res = [ordered]@{
        check = $name; verdict = $(if ($pass) { 'PASS' } else { 'FAIL' }); flips = $flips; flip_wall_ms = $flipMs
        writer = $flip.text; reader = $readerLine; final_state = (Read-State $d)
        leftover_temp_files = @(Get-ChildItem -Path $d -Filter 'selection.tmp.*').Count
        anomalies_first_50 = $anoms
    }
    Save-Json ($name + '.json') $res
    Write-Host ($name + ' ' + $res.verdict + ' | ' + $flip.text + ' | ' + $readerLine)
}

# ---- check 2: kill mid-replacement -----------------------------------------
function Invoke-Check2 {
    $d = New-WorkDir 'check2'
    $old = 'no-record'
    $rows = @()
    $bad = 0
    for ($i = 1; $i -le 20; $i++) {
        $c, $p = if ($i % 2 -eq 1) { 'a', 'b' } else { 'c', 'a' }
        $want = $c + '/' + $p
        $delay = Get-Random -Minimum 0 -Maximum 51
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $proc = Start-Process -FilePath $exe -ArgumentList 'write', $d, $c, $p -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $d 'writer.out')
        $spawnMs = $sw.ElapsedMilliseconds
        [System.Threading.Thread]::Sleep($delay)
        $aliveAtKill = -not $proc.HasExited
        if ($aliveAtKill) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
        $killAtMs = $sw.ElapsedMilliseconds
        $proc.WaitForExit()
        $exit = $proc.ExitCode
        $state = Read-State $d
        $outcome = if ($state -eq $want) { 'new' }
            elseif ($state -eq $old -and $state -eq 'no-record') { 'no-record (no write has succeeded yet)' }
            elseif ($state -eq $old) { 'old' }
            else { $bad++; 'BAD' }
        $rows += [ordered]@{
            n = $i; want = $want; before = $old; random_delay_ms = $delay; spawn_call_ms = $spawnMs; kill_at_ms = $killAtMs
            writer_alive_at_kill = $aliveAtKill; writer_exit = $exit; read_after = $state; outcome = $outcome
        }
        Write-Host ('check2 n=' + $i + ' delay=' + $delay + ' alive_at_kill=' + $aliveAtKill + ' exit=' + $exit + ' before=' + $old + ' want=' + $want + ' read=' + $state + ' -> ' + $outcome)
        $old = $state
    }
    $res = [ordered]@{
        check = 'check2'; verdict = $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }); bad = $bad
        killed_while_alive = @($rows | Where-Object { $_.writer_alive_at_kill }).Count
        leftover_temp_files = @(Get-ChildItem -Path $d -Filter 'selection.tmp.*' | ForEach-Object { $_.Name + ':' + $_.Length })
        iterations = $rows
    }
    Save-Json ('check2' + $sfx + '.json') $res
    Write-Host ('check2 ' + $res.verdict + ' killed_while_alive=' + $res.killed_while_alive + ' leftover_temp=' + $res.leftover_temp_files.Count)
}

# ---- check 2b (supplementary): kill at each named stage of the replacement --
# SELREC_PAUSE_AT makes the writer stop at one stage and create <dir>\paused;
# the harness kills it there, so every kill lands on a live writer.
function Invoke-Check2b {
    $rows = @()
    $bad = 0
    foreach ($start in @('no-record', 'a/b')) {
        foreach ($stage in @('staged-empty', 'staged-written', 'staged-flushed', 'renamed')) {
            $d = New-WorkDir ('check2b-' + ($start -replace '/', '') + '-' + $stage)
            if ($start -ne 'no-record') { (Invoke-Selrec @('write', $d, 'a', 'b')) | Out-Null }
            $before = Read-State $d
            $paused = Join-Path $d 'paused'
            $env:SELREC_PAUSE_AT = $stage
            $proc = Start-Process -FilePath $exe -ArgumentList 'write', $d, 'c', 'a' -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $d 'writer.out')
            $env:SELREC_PAUSE_AT = $null
            $deadline = (Get-NowMs) + 10000
            while (-not (Test-Path $paused) -and (Get-NowMs) -lt $deadline) { Start-Sleep -Milliseconds 10 }
            $reached = Test-Path $paused
            $aliveAtKill = -not $proc.HasExited
            $tmpAtKill = @(Get-ChildItem -Path $d -Filter 'selection.tmp.*' | ForEach-Object { $_.Name + ':' + $_.Length + 'B' }) -join ','
            if ($aliveAtKill) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
            $proc.WaitForExit()
            $state = Read-State $d
            $dec = (Invoke-Selrec @('decide', $d)).text
            $expect = if ($stage -eq 'renamed') { 'c/a' } else { $before }
            $outcome = if (-not ($reached -and $aliveAtKill)) { $bad++; 'INVALID (writer was not paused and alive)' }
                elseif ($state -ne $expect) { $bad++; 'BAD' }
                elseif ($state -eq 'c/a') { 'new' }
                elseif ($state -eq 'no-record') { 'no-record (no write has succeeded yet)' }
                else { 'old' }
            $tmpAfter = @(Get-ChildItem -Path $d -Filter 'selection.tmp.*' | ForEach-Object { $_.Name + ':' + $_.Length + 'B' }) -join ','
            $rows += [ordered]@{
                before = $before; stage = $stage; paused_and_alive_at_kill = ($reached -and $aliveAtKill); writer_exit = $proc.ExitCode
                temp_at_kill = $tmpAtKill; read_after = $state; expected = $expect; outcome = $outcome
                temp_left_behind = $tmpAfter; decide_after_no_slot_dirs = $dec
            }
            Write-Host ('check2b before=' + $before + ' stage=' + $stage + ' alive_at_kill=' + $aliveAtKill + ' temp_at_kill=' + $tmpAtKill + ' read=' + $state + ' -> ' + $outcome + ' | temp left: ' + $tmpAfter)
        }
    }
    $res = [ordered]@{ check = 'check2b-supplementary-staged-kill'; verdict = $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }); bad = $bad; cells = $rows }
    Save-Json ('check2b-supplementary-staged-kill' + $sfx + '.json') $res
    Write-Host ('check2b ' + $res.verdict)
}

# ---- check 3: decision cases -----------------------------------------------
function Invoke-Check3 {
    # name, record bytes ($null = no file), slot dirs present, expected read, expected decide
    $A = [byte]97; $B = [byte]98; $X = [byte]120; $Z = [byte]122; $NL = [byte]10; $DASH = [byte]45
    $cases = @(
        @('normal',                     [byte[]]@($A, $NL, $B, $NL),      'abc', 'a/b',                                 'boot confirmed a'),
        @('confirmed-dir-deleted',      [byte[]]@($A, $NL, $B, $NL),      'bc',  'a/b',                                 'boot previous b reason=confirmed-missing'),
        @('previous-dir-deleted',       [byte[]]@($A, $NL, $B, $NL),      'ac',  'a/b',                                 'boot confirmed a'),
        @('both-dirs-deleted',          [byte[]]@($A, $NL, $B, $NL),      'c',   'a/b',                                 'error confirmed-and-previous-missing'),
        @('no-second-line',             [byte[]]@($A, $NL),               'abc', 'a/none',                              'boot confirmed a'),
        @('previous-dash',              [byte[]]@($A, $NL, $DASH, $NL),   'abc', 'a/none',                              'boot confirmed a'),
        @('no-previous-confirmed-gone', [byte[]]@($A, $NL, $DASH, $NL),   'bc',  'a/none',                              'error confirmed-missing-no-previous'),
        @('unknown-confirmed-slot',     [byte[]]@($X, $NL, $B, $NL),      'abc', 'malformed:unknown-slot',              'error malformed:unknown-slot'),
        @('unknown-previous-slot',      [byte[]]@($A, $NL, $Z, $NL),      'abc', 'malformed:unknown-slot',              'error malformed:unknown-slot'),
        @('confirmed-equals-previous',  [byte[]]@($A, $NL, $A, $NL),      'abc', 'malformed:confirmed-equals-previous', 'error malformed:confirmed-equals-previous'),
        @('non-utf8-garbage',           [byte[]]@(0xFF, 0xFE, 0x80, $NL), 'abc', 'malformed:non-utf8',                  'error malformed:non-utf8'),
        @('empty-file',                 [byte[]]@(),                      'abc', 'malformed:unknown-slot',              'error malformed:unknown-slot'),
        @('extra-third-line',           [byte[]]@($A, $NL, $B, $NL, $A, $NL), 'abc', 'malformed:extra-lines',           'error malformed:extra-lines'),
        @('missing-file',               $null,                            'abc', 'no-record',                           'error no-record')
    )
    $rows = @()
    $bad = 0
    foreach ($c in $cases) {
        $d = New-WorkDir ('check3-' + $c[0])
        foreach ($s in $c[2].ToCharArray()) { New-Item -ItemType Directory -Force -Path (Join-Path $d ('slots\' + $s)) | Out-Null }
        if ($null -ne $c[1]) { [System.IO.File]::WriteAllBytes((Join-Path $d 'selection'), [byte[]]$c[1]) }
        $read = Read-State $d
        $dec = Invoke-Selrec @('decide', $d)
        $ok = ($read -eq $c[3]) -and ($dec.text -eq $c[4])
        if (-not $ok) { $bad++ }
        $bytes = if ($null -eq $c[1]) { '(no file)' } else { (@($c[1] | ForEach-Object { '{0:x2}' -f $_ }) -join ' ') }
        $rows += [ordered]@{
            case = $c[0]; record_bytes_hex = $bytes; slots_present = $c[2]; read = $read; read_expected = $c[3]
            decide = $dec.text; decide_expected = $c[4]; decide_exit = $dec.code; ok = $ok
        }
        Write-Host ('check3 ' + $c[0] + ' read=' + $read + ' decide="' + $dec.text + '" ok=' + $ok)
    }
    $withReason = @($rows | Where-Object { $_.decide -match 'reason=confirmed-missing' } | ForEach-Object { $_.case })
    $reasonOk = ($withReason.Count -eq 1 -and $withReason[0] -eq 'confirmed-dir-deleted')
    $res = [ordered]@{
        check = 'check3'; verdict = $(if ($bad -eq 0 -and $reasonOk) { 'PASS' } else { 'FAIL' }); bad = $bad
        cases_with_reason_confirmed_missing = $withReason; cases = $rows
    }
    Save-Json ('check3' + $sfx + '.json') $res
    Write-Host ('check3 ' + $res.verdict)
}

# ---- check 4: rename contention --------------------------------------------
function Invoke-Check4([string]$name, [int]$holdMs) {
    $d = New-WorkDir $name
    $sel = Join-Path $d 'selection'
    $ready = Join-Path $d 'ready'
    (Invoke-Selrec @('write', $d, 'a', 'b')) | Out-Null
    $before = Read-State $d
    $holder = Start-Process -FilePath $psExe -ArgumentList '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $root 'hold.ps1'), '-Path', $sel, '-Milliseconds', $holdMs, '-Ready', $ready -NoNewWindow -PassThru
    $deadline = (Get-NowMs) + 15000
    while (-not (Test-Path $ready) -and (Get-NowMs) -lt $deadline) { Start-Sleep -Milliseconds 20 }
    if (-not (Test-Path $ready)) { Stop-Process -Id $holder.Id -Force; throw 'holder never became ready' }
    $holdStart = [int64]((Get-Content $ready -Raw).Trim() -split ' ')[1]
    $t0 = Get-NowMs
    $w = Invoke-Selrec @('write', $d, 'c', 'a')
    $t1 = Get-NowMs
    $holderAliveAfterWrite = -not $holder.HasExited
    $duringRead = $null
    $duringReadMs = $null
    if ($holderAliveAfterWrite) {
        $r0 = Get-NowMs
        $duringRead = Read-State $d
        $duringReadMs = (Get-NowMs) - $r0
    }
    if (-not $holder.WaitForExit(20000)) { Stop-Process -Id $holder.Id -Force; throw 'holder did not exit' }
    $after = Read-State $d
    $errLog = Join-Path $d 'selrec-error.log'
    $outcome = if ($w.code -eq 0) { 'write succeeded after the hold was released' } else { 'write failed with a recorded error after the cap' }
    $expectAfter = if ($w.code -eq 0) { 'c/a' } else { $before }
    $recorded = ($w.code -eq 0) -or (Test-Path $errLog)
    $res = [ordered]@{
        check = $name; verdict = $(if ($after -eq $expectAfter -and $recorded) { 'PASS' } else { 'FAIL' })
        hold_ms = $holdMs; outcome = $outcome; state_before = $before; state_after_hold_released = $after
        write_started_ms_after_hold_began = ($t0 - $holdStart); write_wall_ms = ($t1 - $t0); write_exit = $w.code; write_output = $w.text
        error_log = $(if (Test-Path $errLog) { @(Get-Content $errLog) } else { @() })
        holder_still_holding_after_write = $holderAliveAfterWrite
        read_during_hold = $duringRead; read_during_hold_wall_ms = $duringReadMs
        leftover_temp_files = @(Get-ChildItem -Path $d -Filter 'selection.tmp.*').Count
    }
    Save-Json ($name + '.json') $res
    Write-Host ($name + ' ' + $res.verdict + ' | ' + $outcome + ' | wall_ms=' + ($t1 - $t0) + ' | ' + $w.text + ' | during-hold read=' + $duringRead + ' | after=' + $after)
}

$sfx = if ($Tag) { '-' + $Tag } else { '' }
if ($Checks -contains '1') { Invoke-Check1 ('check1' + $sfx) 200; Invoke-Check1 ('check1b-supplementary-5000' + $sfx) 5000 }
if ($Checks -contains '1c') { Invoke-Check1 ('check1c-supplementary-50000' + $sfx) 50000 }
if ($Checks -contains '1d') { Invoke-Check1 ('check1d-supplementary-200000' + $sfx) 200000 }
if ($Checks -contains '2') { Invoke-Check2 }
if ($Checks -contains '2b') { Invoke-Check2b }
if ($Checks -contains '3') { Invoke-Check3 }
if ($Checks -contains '4') { Invoke-Check4 ('check4' + $sfx) 5000; Invoke-Check4 ('check4b-supplementary-1000' + $sfx) 1000 }
