#requires -Version 7.4
# Offline checks only. Neither the observer nor the FR-18 drivers are started.
$path = Join-Path $PSScriptRoot 'external.ps1'
$short = @(. $path)
$full = @(& $path -All)
# Expand both-layout calls and the shared rebind/update test into FR-18 cells.
function Assert-Plan($actual, $routes, $items) {
    $expected = foreach ($layout in 'seat','area') {
        foreach ($route in $routes) {
            foreach ($ending in 'update','kill','tree') { "$layout/$route/$ending" }
        }
        foreach ($item in $items) { "$layout/$item" }
    }
    $cells = foreach ($call in $actual) {
        if ($call.layout -eq 'both' -and $call.end -eq 'paired') {
            foreach ($item in $call.route.Split('+')) { "seat/$item"; "area/$item" }
        } else {
            "$($call.layout)/$($call.route)/$($call.end)"
        }
    }
    if ($cells[0] -ne 'seat/console/update' -or (Compare-Object $expected $cells)) {
        throw 'Pilot or cell coverage mismatch'
    }
}
Assert-Plan $short @('console','job') @()
Assert-Plan $full @('console','job','inside') @('2','3','4b','5-output','5-blocked')
foreach ($cell in $full) {
    $name = "$($cell.layout)-$($cell.route)-$($cell.end)"
    $one = @(& $path -Retry $name)
    if ($one.Count -ne 1 -or $one[0].route -ne $cell.route -or
        $one[0].layout -ne $cell.layout -or $one[0].end -ne $cell.end) { throw 'Wrong retry' }
}
foreach ($bad in @(@{Retry='..\bad'},@{All=$true;Retry='both-5-output-paired'})) {
    $rejected = $false
    try { $null = & $path @bad } catch { $rejected = $true }
    if (!$rejected) { throw 'Invalid retry accepted' }
}
$root = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))).FullName
$sha = 'a' * 40
$marker = Join-Path $root "pilot-$sha.reviewed"
try {
    $deps = New-Item -ItemType Directory -Path "$root\debug\deps"
    $exe = New-Item -ItemType File -Path "$deps\update_e2e-fixture.exe"
    $json = @{reason='compiler-artifact';target=@{name='update_e2e';kind=@('test')};profile=@{test=$true};executable=$exe.FullName} |
        ConvertTo-Json -Compress
    $artifact = Resolve-DriverArtifact @('{"reason":"build-finished"}',$json) $root
    $artifact | Add-Member -NotePropertyMembers @{cargo='cargo.exe';rustc='rustc.exe'}
    $info = New-DriverStartInfo $artifact @('test','--exact')
    if ($info.FileName -ne $exe.FullName -or ($info.ArgumentList -join ' ') -ne 'test --exact' -or
        $info.Environment['BT291_PARENT'] -ne "$PID" -or $info.Environment['BT291_EXTERNAL'] -ne 'yes' -or
        $info.Environment['BT291_DISPOSABLE'] -ne 'yes') { throw 'Wrong direct invocation' }
    foreach ($bad in @(@($json,$json),@($json.Replace('update_e2e','unrelated')))) {
        $blocked = $false
        try { $null = Resolve-DriverArtifact $bad $root } catch { $blocked = $true }
        if (!$blocked) { throw 'Ambiguous or missing artifact accepted' }
    }
    $context = @{parent=$PID;process=@{pid=45;created=1};ambient=@{in_job=$false;limit_flags=$null}}
    $line = "BT291_DRIVER $($context | ConvertTo-Json -Compress)"
    $line | Set-Content "$root\driver.log"
    Assert-DriverEvidence "$root\driver.log" 45
    foreach ($bad in @('',$line.Replace('false','true'),"$line`n$line")) {
        $bad | Set-Content "$root\driver.log"
        $blocked = $false
        try { Assert-DriverEvidence "$root\driver.log" 45 } catch { $blocked = $true }
        if (!$blocked) { throw 'Bad driver evidence accepted' }
    }
    $batch = New-EvidenceDirectory $root $sha ''
    $blocked = $false
    try { $null = New-EvidenceDirectory $root $sha 'both-5-output-paired' } catch { $blocked = $true }
    if (!$blocked) { throw 'Pilot bypass' }
    $null = New-Item -ItemType File -Path $marker -Value ([guid]::NewGuid().ToString())
    $one = New-EvidenceDirectory $root $sha 'both-5-output-paired'
    $two = New-EvidenceDirectory $root $sha 'both-5-output-paired'
    if ($one.path -eq $two.path -or $one.path -ne "$($batch.path)-retry-$($one.attempt)") { throw 'Retry collision' }
} finally {
    Remove-Item -LiteralPath "$root\driver.log","$root\debug\deps\update_e2e-fixture.exe","$root\debug\deps" -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue
    Get-ChildItem -LiteralPath $root -Directory | ForEach-Object { Remove-Item -LiteralPath $_.FullName }
    Remove-Item -LiteralPath $root
}

function Assert-Rejected($log, $cell) {
    try { $null = Read-RouteEvidence $log $cell } catch { return }
    throw 'Accepted invalid evidence'
}

# Exercise the real pipe copies, driver check and index writer with a child
# pwsh. Only its PID and creation time are real; all trial events are fixtures.
function Test-DriverCapture($cell, $lines, $fixtureId) {
    $exe = (Get-Process -Id $PID).Path
    $artifact = [pscustomobject]@{exe=$exe; sha256=(Get-FileHash -LiteralPath $exe).Hash; cargo='cargo.exe'; rustc='rustc.exe'}
    $child = @'
param($Mode, $Fixture)
$ErrorActionPreference = 'Stop'
$context = @{
    parent = [int]$env:BT291_PARENT
    process = @{pid=$PID; created=(Get-Process -Id $PID).StartTime.ToFileTimeUtc()}
    ambient = @{in_job=$false; limit_flags=$null}
}
if ($Mode -ne 'missing') { "BT291_DRIVER $($context | ConvertTo-Json -Compress)" }
if ($Mode -ne 'incomplete') { Get-Content -LiteralPath $Fixture }
[Console]::Error.WriteLine('fixture stderr')
if ($Mode -eq 'nonzero') { exit 17 }
exit 0
'@
    foreach ($mode in 'valid','missing','incomplete','nonzero') {
        $dir = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))).FullName
        $log = "$dir\seat-console-update.log"
        try {
            $child | Set-Content -LiteralPath "$dir\child.ps1"
            $lines | Set-Content -LiteralPath "$dir\fixture.txt"
            $arguments = @('-NoProfile','-NonInteractive','-File',"$dir\child.ps1",$mode,"$dir\fixture.txt")
            $failed = $false
            try {
                $entry = Invoke-DriverCell $cell $artifact $arguments @{path=$dir;attempt='batch'} ('a' * 40) @{}
            } catch {
                if ($mode -eq 'valid') { throw }
                $failed = $true
            }
            $rows = @(Get-Content -LiteralPath "$dir\index.jsonl" | ForEach-Object { $_ | ConvertFrom-Json })
            if ($rows.Count -ne 2 -or $rows[0].status -ne 'started' -or $null -ne $rows[0].exitCode -or
                !$rows[1].finished -or (Get-Content -LiteralPath "$log.err" -Raw).Trim() -ne 'fixture stderr') {
                throw "Incomplete capture: $mode"
            }
            $end = $rows[1]
            $expectedCode = if ($mode -eq 'nonzero') { 17 } else { 0 }
            if ($null -eq $end.exitCode -or $end.exitCode -ne $expectedCode) { throw "Lost exit code: $mode" }
            if ($mode -eq 'valid') {
                if ($entry.cell -ne 'seat-console-update' -or $entry.run -ne $fixtureId -or
                    $end.status -ne 'review' -or $end.run -ne $fixtureId -or $null -ne $end.failure) {
                    throw 'Valid driver output did not reach review'
                }
            } else {
                $failure = if ($mode -eq 'nonzero') { 'driver' } else { 'evidence' }
                if (!$failed -or $end.status -ne 'stopped' -or $end.failure -ne $failure -or $null -ne $end.run) {
                    throw "Wrong failure classification: $mode"
                }
            }
        } finally {
            Remove-Item -LiteralPath "$dir\child.ps1","$dir\fixture.txt","$dir\index.jsonl",$log,"$log.err" -ErrorAction SilentlyContinue
            Remove-Item -LiteralPath $dir
        }
    }
}

$log = [IO.Path]::GetTempFileName()
try {
    foreach ($cell in $full) {
        if ($cell.layout -eq 'both') { continue }
        $fixtureId = [guid]::NewGuid().ToString()
        $job = $cell.route -eq 'job'
        $inside = $cell.route -eq 'inside'
        $update = $cell.end -eq 'update'
        $start = @{run=$fixtureId; source='operator'; by_seat=$cell.layout -eq 'seat'; route=$cell.route; end=$cell.end}
        $result = $start.Clone()
        $result.initial = @{via=if ($job) {'job-wrapper'} else {'driver-console'}; test_job=if ($job) {$true}}
        $result.initial.console = $true
        $result.initial.ambient = @{in_job=$job; limit_flags=if ($job) {8192}}
        $result.successor = @{via=if ($update) {'updater-relay'} else {'driver-console'}; test_job=if ($job) {$false}}
        $result.successor.ambient = @{in_job=$false;limit_flags=$null}
        $result.phase = if ($update) {'handover'} elseif ($inside) {'quiescing'} else {'serving'}
        $result.continued = $result.away_samples = 2
        $count = if ($start.by_seat) { 4 } else { 2 }
        $lines = @(
            "test ... BT291_ROUTE_START $($start | ConvertTo-Json -Compress)"
            "BT291_AWAY $(@{run=$fixtureId} | ConvertTo-Json -Compress)"
            if ($job) { "BT291_JOB $(@{run=$fixtureId} | ConvertTo-Json -Compress)" }
            if ($inside) {
                foreach ($phase in 'before','away','after') {
                    $req = @{run=$fixtureId; phase=$phase; answered=$phase -eq 'after'}
                    "BT291_REQUEST $($req | ConvertTo-Json -Compress)"
                }
            }
            1..$count | ForEach-Object { "BT291_TRACE $(@{sample=@{run=$fixtureId}} | ConvertTo-Json -Compress)" }
            "BT291_ROUTE $($result | ConvertTo-Json -Compress)"
        )
        $lines | Set-Content -LiteralPath $log
        if ((Read-RouteEvidence $log $cell) -ne $fixtureId) { throw 'Wrong ID' }
        if ($cell.layout -eq 'seat' -and $cell.route -eq 'console' -and $cell.end -eq 'update') {
            Test-DriverCapture $cell $lines $fixtureId
        }
        $lines.Replace('operator','control') | Set-Content -LiteralPath $log
        Assert-Rejected $log $cell
        $lines.Replace('"in_job":false','"in_job":true').Replace('"limit_flags":8192','"limit_flags":0') | Set-Content -LiteralPath $log
        Assert-Rejected $log $cell
        $lines[0..($lines.Count - 2)] | Set-Content -LiteralPath $log
        Assert-Rejected $log $cell
    }

    $seat = [guid]::NewGuid().ToString()
    $area = [guid]::NewGuid().ToString()
    foreach ($item in '2+3','4b','5-output','5-blocked') {
        $lines = foreach ($id in $seat,$area) {
            $data = @{by_seat=($id -eq $seat);run=$id}
            if ($item -like '5-*') {
                foreach ($stage in 'base','first') {
                    $data.phase = $stage
                    "BT291_SEAT $($data | ConvertTo-Json -Compress)"
                }
            }
            "BT291_TRACE $(@{sample=@{run=$id; seats=@(1)}} | ConvertTo-Json -Compress)"
            if ($item -eq '2+3') {
                "BT291 $($data | ConvertTo-Json -Compress)"
            } elseif ($item -eq '4b') {
                "BT291_RESTORE $(@{run=$id;context=$context} | ConvertTo-Json -Depth 5 -Compress)"
                "BT291_RESTART $($data | ConvertTo-Json -Compress)"
                "BT291_SAVE $($data | ConvertTo-Json -Compress)"
            } else {
                foreach ($stage in 'before','after') {
                    $data.phase = $stage
                    "BT291_SEAT $($data | ConvertTo-Json -Compress)"
                }
            }
        }
        if ($item -like '5-*') {
            $control = [guid]::NewGuid().ToString()
            $states = [ordered]@{
                'cold'=''; 'warm-first'='1'; 'warm-both'='11'; 'warm-empty'='00'
                'cycle-1-first'='1'; 'cycle-1-both'='11'; 'cycle-1-left'='01'; 'cycle-1-empty'='00'
                'cycle-2-first'='1'; 'cycle-2-both'='11'; 'cycle-2-left'='10'; 'cycle-2-empty'='00'
            }
            foreach ($phase in $states.Keys) {
                if ($phase -like '*-first') { $births = @([guid]::NewGuid(),[guid]::NewGuid()) }
                $seats = @(for ($i=0; $i -lt $states[$phase].Length; $i++) {
                    @{birth=$births[$i]; alive=($states[$phase][$i] -eq '1'); seq=5; gaps=0
                        shell=@{pid=100+$i; created=1}; counter=@{pid=200+$i; created=1}}
                })
                $point = @{phase=$phase; run=$control; holder=@{pid=7; created=8}; seats=$seats
                    by_seat=$false; keyCount=9; unknownCount=0; unknown=@()}
                $lines += "BT291_CONTROL $($point | ConvertTo-Json -Depth 6 -Compress)"
            }
            $lines.Replace($control,$area) | Set-Content -LiteralPath $log
            $rejected = $false
            try { $null = Read-PairedEvidence $log $item } catch { $rejected = $true }
            if (!$rejected) { throw 'Reused measured ID for control' }
        }
        $lines | Set-Content -LiteralPath $log
        $result = Read-PairedEvidence $log $item
        if ($result.seat -ne $seat -or $result.area -ne $area) { throw 'Wrong paired IDs' }
        $lines[0..($lines.Count - 2)] | Set-Content -LiteralPath $log
        $rejected = $false
        try { $null = Read-PairedEvidence $log $item } catch { $rejected = $true }
        if (!$rejected) { throw 'Accepted an incomplete pair' }
    }
    Write-Host 'Plan, child process capture and synthetic evidence checks passed.'
} finally {
    Remove-Item -LiteralPath $log
}
