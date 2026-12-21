# Offline validation of BT291_CONTROL and BT291_SEAT. Never assigns a pass.
function Assert-HandleControl($Rows, $SeatRun, $AreaRun) {
    $states = [ordered]@{
        'cold'=''; 'warm-first'='1'; 'warm-both'='11'; 'warm-empty'='00'
        'cycle-1-first'='1'; 'cycle-1-both'='11'; 'cycle-1-left'='01'; 'cycle-1-empty'='00'
        'cycle-2-first'='1'; 'cycle-2-both'='11'; 'cycle-2-left'='10'; 'cycle-2-empty'='00'
    }
    if ($Rows.Count -ne $states.Count -or ($Rows.phase -join ',') -cne ($states.Keys -join ',')) {
        throw 'Incomplete or reordered control'
    }
    $run = ([guid]$Rows[0].run).ToString()
    $holder = $Rows[0].holder
    if ($run -in $SeatRun,$AreaRun -or $holder.pid -le 0 -or $holder.created -le 0) {
        throw 'Invalid control identity'
    }
    $seen = @{}
    $pair = @{}
    foreach ($row in $Rows) {
        $phase = $row.phase
        $expected = $states[$phase]
        if ($row.run -cne $run -or $row.by_seat -ne $false -or $row.holder.pid -ne $holder.pid -or
            $row.holder.created -ne $holder.created -or $row.seats.Count -ne $expected.Length -or
            ($row.keyCount -isnot [int64] -and $row.keyCount -isnot [int]) -or $row.keyCount -lt 0 -or
            ($row.unknownCount -isnot [int64] -and $row.unknownCount -isnot [int]) -or $row.unknownCount -lt 0) {
            throw 'Control snapshot mismatch'
        }
        $total = 0
        foreach ($group in $row.unknown) {
            if (!$group.reason -or $group.count -le 0) { throw 'Missing type diagnostics' }
            $total += $group.count
        }
        if ($total -ne $row.unknownCount) { throw 'Wrong unknown count' }
        if ($phase -like '*-first') { $pair = @{} }
        for ($i = 0; $i -lt $expected.Length; $i++) {
            $s = $row.seats[$i]
            if ($s.alive -isnot [bool] -or $s.alive -ne ($expected[$i] -eq '1') -or
                $s.seq -lt 3 -or $s.gaps -ne 0 -or !$s.birth -or $s.shell.pid -le 0 -or
                $s.shell.created -le 0 -or $s.counter.pid -le 0 -or $s.counter.created -le 0) {
                throw 'Wrong control seat'
            }
            $key = @($s.birth,$s.shell.pid,$s.shell.created,$s.counter.pid,$s.counter.created) -join '/'
            if (!$pair.ContainsKey($i)) {
                if ($seen.ContainsKey($s.birth)) { throw 'Reused seat' }
                $seen[$s.birth] = $true
                $pair[$i] = $key
            }
            if ($pair[$i] -cne $key) { throw 'Control seat changed' }
        }
    }
}

function Measure-SeatCandidates($Rows) {
    if (($Rows.phase -join ',') -cne 'base,first,before,after') { throw 'Expected four snapshots' }
    $base,$first,$before,$after = $Rows
    $roles = @('input','output','shell','job')
    $owned = @($roles | ForEach-Object { $first.owner.roles.$_ })
    if (($owned | Sort-Object -Unique).Count -ne 4 -or @($owned | Where-Object { $_ -le 0 }).Count) {
        throw 'Invalid role numbers'
    }
    foreach ($row in $Rows) {
        if ($row.by_seat -ne $false -or $row.run -cne $first.run -or
            $row.holder.pid -ne $first.holder.pid -or $row.holder.created -ne $first.holder.created -or
            !$row.handles.Count -or $row.handles.Count -ne $row.kinds.Count -or
            @($row.handles | Sort-Object -Unique).Count -ne $row.handles.Count) { throw 'Invalid snapshot' }
        if ($row.phase -ne 'base') {
            foreach ($role in $roles) {
                if ($row.owner.roles.$role -ne $first.owner.roles.$role) { throw 'Changed role' }
            }
        }
    }
    $candidates = @($first.handles | Where-Object {
        $_ -notin $base.handles -and $_ -in $before.handles -and $_ -notin $owned
    })
    $roleChanges = @(foreach ($role in $roles) {
        $number = $first.owner.roles.$role
        if ($number -notin $first.handles -or $number -notin $before.handles) { throw 'Role not observed' }
        if ($number -in $after.handles) {
            $old = $before.kinds[[array]::IndexOf($before.handles,$number)]
            $new = $after.kinds[[array]::IndexOf($after.handles,$number)]
            if ($old -cne $new) { [ordered]@{role=$role; before=$old; after=$new} }
        }
    })
    $remaining = @(foreach ($number in $candidates) {
        if ($number -notin $after.handles) { continue }
        $types = foreach ($row in $first,$before,$after) {
            $row.kinds[[array]::IndexOf($row.handles,$number)]
        }
        $diagnostics = @(foreach ($row in $first,$before,$after) {
            if ($row.kinds[[array]::IndexOf($row.handles,$number)] -eq 'Unknown') {
                $groups = @($row.unknown | Where-Object { $number -in $_.numbers })
                if ($groups.Count -ne 1 -or !$groups[0].reason) { throw 'Missing candidate diagnostics' }
                [ordered]@{phase=$row.phase; flags=$groups[0].flags; typeBytes=$groups[0].typeBytes
                    reason=$groups[0].reason}
            }
        })
        [ordered]@{diagnostics=$diagnostics; first=$types[0]; before=$types[1]; after=$types[2]
            changed=($types[0] -cne $types[1] -or $types[1] -cne $types[2])}
    })
    [pscustomobject]@{run=$first.run; candidates=$candidates.Count; remaining=$remaining.Count
        unmeasuredByNumber=($remaining.Count -gt 0); types=$remaining; roleChanges=$roleChanges}
}
