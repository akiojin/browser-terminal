# S4 spike harness: runs checks 1-4 on throwaway install directories under
# work\ and writes evidence\check*.json. Only processes started here are
# stopped, by their exact pid. Nothing outside this directory is touched.
param([string[]]$Checks = @('1', '2', '3', '4'))
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
. (Join-Path $root 'lib.ps1')
$v1 = Join-Path $root 'v1'
$v2 = Join-Path $root 'v2'
$work = Join-Path $root 'work'
$ev = Join-Path $root 'evidence'
$psExe = (Get-Process -Id $PID).Path
$script = Join-Path $root 'replace-entry.ps1'
New-Item -ItemType Directory -Force -Path $work, $ev | Out-Null
$stages = @('before-rename', 'after-rename', 'mid-copy', 'after-copy', 'after-verify')

function New-Install([string]$name) {
    $d = Join-Path $work $name
    if (Test-Path $d) { Remove-Item -Recurse -Force $d }
    New-Item -ItemType Directory -Force -Path (Join-Path $d 'slots\a') | Out-Null
    Copy-Item (Join-Path $v1 'bt.exe'), (Join-Path $v1 'btw.exe') $d
    Copy-Item (Join-Path $v1 'product-stub.exe') (Join-Path $d 'slots\a')
    return $d
}

# What a file is: L1, L2, a prefix of L2 ("partial"), or unknown.
function Get-Kind([string]$file, [string]$entry) {
    $h = Get-Sha $file
    if ($h -eq (Get-Sha (Join-Path $v1 ($entry + '.exe')))) { return 'L1' }
    if ($h -eq (Get-Sha (Join-Path $v2 ($entry + '.exe')))) { return 'L2' }
    $b = [System.IO.File]::ReadAllBytes($file)
    $n = [System.IO.File]::ReadAllBytes((Join-Path $v2 ($entry + '.exe')))
    if ($b.Length -lt $n.Length) {
        $same = $true
        for ($i = 0; $i -lt $b.Length; $i++) { if ($b[$i] -ne $n[$i]) { $same = $false; break } }
        if ($same) { return ('partial-L2(' + $b.Length + '/' + $n.Length + ' bytes)') }
    }
    return ('unknown(' + $b.Length + ' bytes)')
}

# Every file in the install root except the logs, as "name=kind".
function Get-State([string]$d) {
    $parts = @()
    foreach ($f in (Get-ChildItem -Path $d -File | Sort-Object Name)) {
        if ($f.Name -in @('entry.log', 'product.log', 'replace.log')) { continue }
        $entry = if ($f.Name -like 'btw*') { 'btw' } elseif ($f.Name -like 'bt*') { 'bt' } else { $null }
        $parts += if ($entry) { $f.Name + '=' + (Get-Kind $f.FullName $entry) } else { $f.Name + '=(stray file)' }
    }
    return ($parts -join ' ')
}

function Format-Launch($t) {
    if (-not $t.started) { return 'not started, os_error=' + $t.os_error }
    if ($t.hung) { return 'HUNG (stopped by harness)' }
    if ($t.ok) { return 'ok, launcher_version=' + $t.launcher_version }
    return 'started, exit=' + $t.exit + ', product ran=' + ($null -ne $t.product_line)
}

function Save-Json([string]$name, $obj) {
    $obj | ConvertTo-Json -Depth 8 | Set-Content -Path (Join-Path $ev $name) -Encoding ascii
}

function Get-Log([string]$d, [string]$name) {
    $p = Join-Path $d $name
    if (Test-Path $p) { return @(Get-Content $p) }
    return @()
}

# Run the replacement script to completion; returns exit code and output.
function Invoke-Replace([string]$d, [string]$entry) {
    $out = & $psExe -NoProfile -ExecutionPolicy Bypass -File $script -Install $d -Entry $entry -NewDir $v2 -ExpectVersion L2 2>&1
    return [pscustomobject]@{ exit = $LASTEXITCODE; output = @($out | ForEach-Object { ('' + $_) -replace '^t=\d+ pid=\d+ ', '' }) }
}

# Start the replacement script paused at one stage, then kill it there.
function Invoke-ReplaceKilledAt([string]$d, [string]$entry, [string]$stage) {
    $marker = Join-Path $d 'replace-paused'
    $env:REPLACE_PAUSE_AT = $stage
    $p = Start-Process -FilePath $psExe -ArgumentList '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $script, '-Install', $d, '-Entry', $entry, '-NewDir', $v2, '-ExpectVersion', 'L2' -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $d 'replace.out')
    $env:REPLACE_PAUSE_AT = $null
    $deadline = (Get-NowMs) + 30000
    while (-not (Test-Path $marker) -and -not $p.HasExited -and (Get-NowMs) -lt $deadline) { Start-Sleep -Milliseconds 50 }
    $reached = Test-Path $marker
    $alive = -not $p.HasExited
    if ($alive) { Stop-Process -Id $p.Id -Force }
    $p.WaitForExit()
    if ($reached) { Remove-Item -Path $marker -Force }
    Remove-Item -Path (Join-Path $d 'replace.out') -Force -ErrorAction SilentlyContinue
    return ($reached -and $alive)
}

# ---- check 1: rename while running -----------------------------------------
function Invoke-Check1 {
    $d = New-Install 'check1'
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = Join-Path $d 'bt.exe'
    $psi.Arguments = '--tag c1-running --sleep 10 --exit 7'
    $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true; $psi.RedirectStandardOutput = $true; $psi.WorkingDirectory = $d
    $running = [System.Diagnostics.Process]::Start($psi)
    $outTask = $running.StandardOutput.ReadToEndAsync()
    $deadline = (Get-NowMs) + 5000
    while (-not (@(Get-Log $d 'product.log') -match 'c1-running') -and (Get-NowMs) -lt $deadline) { Start-Sleep -Milliseconds 50 }
    $rep = Invoke-Replace $d 'bt'
    $stillRunning = -not $running.HasExited
    $stateWhileRunning = Get-State $d
    $freshWhileRunning = Test-Entry -Install $d -Entry 'bt'
    if (-not $running.WaitForExit(20000)) { Stop-Process -Id $running.Id -Force; throw 'running bt did not exit' }
    $null = $outTask.Wait(2000)
    $runningLine = @(Get-Log $d 'product.log') -match 'c1-running' | Select-Object -First 1
    $rep2 = $null
    if (Test-Path (Join-Path $d 'bt.exe.old')) { $rep2 = Invoke-Replace $d 'bt' }
    $fresh = Test-Entry -Install $d -Entry 'bt'
    $unaffected = ($stillRunning -and $running.ExitCode -eq 7 -and $outTask.Result.Trim() -eq 'product ok' -and $runningLine -match 'launcher_version=L1')
    $res = [ordered]@{
        check = 'check1'; verdict = $(if ($unaffected -and $fresh.ok -and $fresh.launcher_version -eq 'L2') { 'PASS' } else { 'FAIL' })
        running_entry = [ordered]@{ pid = $running.Id; still_running_after_replacement = $stillRunning; exit_code = $running.ExitCode; expected_exit_code = 7; stdout = $outTask.Result.Trim(); product_line = $runningLine }
        replacement_while_running = [ordered]@{ exit = $rep.exit; output = $rep.output }
        files_while_old_entry_still_running = $stateWhileRunning
        fresh_launch_while_old_entry_still_running = Format-Launch $freshWhileRunning
        second_run_after_old_entry_exited = $(if ($rep2) { [ordered]@{ exit = $rep2.exit; output = $rep2.output } } else { 'not needed (.old already removed)' })
        fresh_launch_afterwards = Format-Launch $fresh
        files_at_end = Get-State $d
        entry_log = Get-Log $d 'entry.log'; product_log = Get-Log $d 'product.log'
    }
    Save-Json 'check1.json' $res
    Write-Host ('check1 ' + $res.verdict + ' | running exit=' + $running.ExitCode + ' | replace exit=' + $rep.exit + ' | while running: ' + $stateWhileRunning + ' | fresh: ' + (Format-Launch $fresh) + ' | end: ' + (Get-State $d))
}

# ---- check 2: kill at every replacement stage ------------------------------
function Invoke-Check2 {
    $rows = @()
    $bad = 0
    foreach ($entry in @('bt', 'btw')) {
        foreach ($stage in $stages) {
            $d = New-Install ('check2-' + $entry + '-' + $stage)
            $killed = Invoke-ReplaceKilledAt $d $entry $stage
            $state = Get-State $d
            $bt = Test-Entry -Install $d -Entry 'bt'
            $btw = Test-Entry -Install $d -Entry 'btw'
            $ok = ($killed -and ($bt.ok -or $btw.ok) -and -not $bt.hung -and -not $btw.hung)
            if (-not $ok) { $bad++ }
            $rows += [ordered]@{
                replacing = $entry; killed_at = $stage; script_was_paused_and_alive = $killed; files = $state
                bt_launch = Format-Launch $bt; btw_launch = Format-Launch $btw; at_least_one_entry_works = ($bt.ok -or $btw.ok); ok = $ok
                replace_log = @(Get-Log $d 'replace.log' | ForEach-Object { $_ -replace '^t=\d+ pid=\d+ ', '' })
            }
            Write-Host ('check2 replacing=' + $entry + ' killed_at=' + $stage + ' | ' + $state + ' | bt: ' + (Format-Launch $bt) + ' | btw: ' + (Format-Launch $btw) + ' | ok=' + $ok)
        }
    }
    Save-Json 'check2.json' ([ordered]@{ check = 'check2'; verdict = $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }); bad = $bad; cells = $rows })
    Write-Host ('check2 ' + $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }))
}

# ---- check 3: sibling recovery ---------------------------------------------
function Invoke-Check3 {
    $rows = @()
    $bad = 0
    foreach ($broken in @('bt', 'btw')) {
        $sibling = if ($broken -eq 'bt') { 'btw' } else { 'bt' }
        $full = [System.IO.File]::ReadAllBytes((Join-Path $v2 ($broken + '.exe')))
        # 'half' is the check as specified; the other sizes are supplementary.
        foreach ($cut in @(@('half', ([int]($full.Length / 2))), @('zero-bytes', 0), @('first-1024-bytes', 1024), @('all-but-last-4096', ($full.Length - 4096)))) {
            $d = New-Install ('check3-' + $broken + '-' + $cut[0])
            $bytes = New-Object byte[] $cut[1]
            [Array]::Copy($full, $bytes, $cut[1])
            [System.IO.File]::WriteAllBytes((Join-Path $d ($broken + '.exe')), $bytes)
            $tb = Test-Entry -Install $d -Entry $broken
            $ts = Test-Entry -Install $d -Entry $sibling
            $clean = (-not $tb.started -and $null -ne $tb.os_error -and $null -eq $tb.product_line)
            $ok = ($clean -and $ts.ok)
            if (-not $ok -and $cut[0] -eq 'half') { $bad++ }
            $rows += [ordered]@{
                broken_entry = $broken; truncation = $cut[0]; bytes = ('' + $cut[1] + '/' + $full.Length); specified_case = ($cut[0] -eq 'half')
                broken_launch = Format-Launch $tb; broken_os_error = $tb.os_error; broken_hung = $tb.hung; product_started_by_broken = ($null -ne $tb.product_line)
                sibling = $sibling; sibling_launch = Format-Launch $ts; ok = $ok
                entry_log = Get-Log $d 'entry.log'; product_log = Get-Log $d 'product.log'
            }
            Write-Host ('check3 broken=' + $broken + ' cut=' + $cut[0] + ' | broken: ' + (Format-Launch $tb) + ' | sibling ' + $sibling + ': ' + (Format-Launch $ts) + ' | ok=' + $ok)
        }
    }
    Save-Json 'check3.json' ([ordered]@{ check = 'check3'; verdict = $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }); bad_specified_cases = $bad; cases = $rows })
    Write-Host ('check3 ' + $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }))
}

# ---- check 4: coherence after an interrupted replacement -------------------
# Kill at one stage, then re-run the script for that entry and then for the
# other entry. 'bt' at 'mid-copy' is the check as specified; every other
# kill point is run the same way as a supplementary row.
function Invoke-Check4 {
    $rows = @()
    $bad = 0
    foreach ($entry in @('bt', 'btw')) {
        $other = if ($entry -eq 'bt') { 'btw' } else { 'bt' }
        foreach ($stage in $stages) {
            $d = New-Install ('check4-' + $entry + '-' + $stage)
            $killed = Invoke-ReplaceKilledAt $d $entry $stage
            $mixed = Get-State $d
            $wrongOrder = Invoke-Replace $d $other
            $afterWrongOrder = Get-State $d
            $r1 = Invoke-Replace $d $entry
            $r2 = Invoke-Replace $d $other
            $final = Get-State $d
            $bt = Test-Entry -Install $d -Entry 'bt'
            $btw = Test-Entry -Install $d -Entry 'btw'
            $converged = ($final -eq 'bt.exe=L2 btw.exe=L2' -and $bt.ok -and $bt.launcher_version -eq 'L2' -and $btw.ok -and $btw.launcher_version -eq 'L2' -and $r1.exit -eq 0 -and $r2.exit -eq 0)
            $specified = ($entry -eq 'bt' -and $stage -eq 'mid-copy')
            if (-not ($killed -and $converged)) { $bad++ }
            $rows += [ordered]@{
                interrupted_entry = $entry; killed_at = $stage; specified_case = $specified; script_was_paused_and_alive = $killed
                files_after_kill = $mixed
                sibling_first_attempt = [ordered]@{ entry = $other; exit = $wrongOrder.exit; files_after = $afterWrongOrder; last_line = ($wrongOrder.output | Select-Object -Last 1) }
                rerun_interrupted_entry = [ordered]@{ exit = $r1.exit; output = $r1.output }
                then_other_entry = [ordered]@{ entry = $other; exit = $r2.exit; output = $r2.output }
                files_at_end = $final; bt_launch = Format-Launch $bt; btw_launch = Format-Launch $btw; converged = $converged
            }
            Write-Host ('check4 interrupted=' + $entry + ' at=' + $stage + ' | after kill: ' + $mixed + ' | sibling-first exit=' + $wrongOrder.exit + ' | rerun exit=' + $r1.exit + ' other exit=' + $r2.exit + ' | end: ' + $final + ' | bt: ' + (Format-Launch $bt) + ' | btw: ' + (Format-Launch $btw) + ' | converged=' + $converged)
        }
    }
    Save-Json 'check4.json' ([ordered]@{ check = 'check4'; verdict = $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }); bad = $bad; cells = $rows })
    Write-Host ('check4 ' + $(if ($bad -eq 0) { 'PASS' } else { 'FAIL' }))
}

if ($Checks -contains '1') { Invoke-Check1 }
if ($Checks -contains '2') { Invoke-Check2 }
if ($Checks -contains '3') { Invoke-Check3 }
if ($Checks -contains '4') { Invoke-Check4 }
