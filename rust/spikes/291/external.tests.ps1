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

function Assert-Rejected($log, $cell) {
    try { $null = Read-RouteEvidence $log $cell } catch { return }
    throw 'Accepted invalid evidence'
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
                "BT291_RESTART $($data | ConvertTo-Json -Compress)"
                "BT291_SAVE $($data | ConvertTo-Json -Compress)"
            } else {
                foreach ($stage in 'before','after') {
                    $data.phase = $stage
                    "BT291_SEAT $($data | ConvertTo-Json -Compress)"
                }
            }
        }
        $lines | Set-Content -LiteralPath $log
        $result = Read-PairedEvidence $log $item
        if ($result.seat -ne $seat -or $result.area -ne $area) { throw 'Wrong paired IDs' }
        $lines[0..($lines.Count - 2)] | Set-Content -LiteralPath $log
        $rejected = $false
        try { $null = Read-PairedEvidence $log $item } catch { $rejected = $true }
        if (!$rejected) { throw 'Accepted an incomplete pair' }
    }
    Write-Host 'Plan and synthetic evidence checks passed.'
} finally {
    Remove-Item -LiteralPath $log
}
