# Final item 5 only. Numbers are local to a single holder. Never assign a pass here.
function Get-CycleType($Row, $Number) {
    $i = [array]::IndexOf($Row.handles,$Number)
    if ($i -lt 0) { throw 'Missing number' }
    $kind = $Row.kinds[$i]
    if (!$kind -or $kind -match '[|:]') { throw 'Invalid type' }
    if ($kind -cne 'Unknown') { return $kind }
    $g = @($Row.unknown | Where-Object { $Number -in $_.numbers })
    if ($g.Count -ne 1) { throw 'Missing Unknown classification' }
    $flags = $g[0].flags
    $bytes = $g[0].typeBytes
    $reason = $g[0].reason
    if (($flags -isnot [int] -and $flags -isnot [long]) -or
        $reason -cnotin 'no-type-flag','null-type-pointer','zero-length','over-limit','odd-length','unidentified-type' -or
        (($flags -band 1) -eq 0) -ne ($reason -ceq 'no-type-flag') -or
        ($null -eq $bytes) -ne ($reason -ceq 'no-type-flag') -or
        ($null -ne $bytes -and $bytes -isnot [int] -and $bytes -isnot [long])) {
        throw 'Invalid Unknown classification'
    }
    return "Unknown:$flags/$bytes/$reason"
}

function Get-CyclePattern($F,$P,$A,$Number) {
    return (@(foreach ($row in $F,$P,$A) { Get-CycleType $row $Number }) -join '|')
}

function Get-CycleTrend($Points) {
    if ($Points.Count -ne 10) { return 'missing' }
    $d = @(2..9 | ForEach-Object { $Points[$_] - $Points[$_-1] })
    if (!@($d | Where-Object { $_ -ne 0 }).Count) { return 'flat' }
    if (!@($d | Where-Object { $_ -lt 0 }).Count -and $Points[9]-$Points[1] -ge 4) { return 'growth' }
    return 'intermediate'
}

function Assert-CyclePair($Rows,$Mode,$Seen) {
    $b,$f,$p,$a,$e = $Rows
    $expected = @('','1','11','01','00')
    $pair = @{}
    for ($j=0; $j -lt 5; $j++) {
        $row = $Rows[$j]
        $state = $expected[$j]
        if ($row.seats.Count -ne $state.Length -or $row.closedMs.Count -ne [math]::Max(0,$j-2)) {
            throw 'Unexpected seat count'
        }
        foreach ($ms in $row.closedMs) {
            if ($null -eq $ms -or $ms -lt 0 -or $ms -gt 10000) { throw 'Control closure deadline' }
        }
        for ($i=0; $i -lt $state.Length; $i++) {
            $s = $row.seats[$i]
            if (!$s.birth -or $s.shell.pid -le 0 -or $s.shell.created -le 0 -or
                $s.counter.pid -le 0 -or $s.counter.created -le 0 -or $s.seq -lt 3 -or $s.gaps -ne 0 -or
                $s.alive -isnot [bool] -or $s.alive -ne ($state[$i] -eq '1') -or
                $s.eof -ne (!$s.alive) -or (!$s.alive -and (!$s.tail -or $s.writing_ms -ne 0))) {
                throw 'Unexpected seat state'
            }
            $identity = @($s.birth,$s.shell.pid,$s.shell.created,$s.counter.pid,$s.counter.created) -join '/'
            if (!$pair.ContainsKey($i)) {
                if ($Seen.ContainsKey($s.birth)) { throw 'Reused seat' }
                $Seen[$s.birth] = $true
                $pair[$i] = $identity
            }
            if ($pair[$i] -cne $identity) { throw 'Changed seat' }
        }
        if ($j -eq 0) { continue }
        if ($row.owner.birth -cne $f.seats[0].birth -or
            $row.owner.shell.pid -ne $f.seats[0].shell.pid -or
            $row.owner.shell.created -ne $f.seats[0].shell.created) { throw 'Wrong owner' }
        foreach ($role in 'input','output','shell','job') {
            if ($row.owner.roles.$role -ne $f.owner.roles.$role -or
                ($j -le 2 -and $row.roleReview.$role -cne 'same-number-and-type')) { throw 'Wrong role' }
        }
    }
    if ($p.seats[0].seq -le $f.seats[0].seq -or ($Mode -eq 'blocked' -and $p.seats[0].writing_ms -lt 250) -or
        $p.progress.Count -ne 3 -or $a.progress.Count -ne 3 -or $a.closedMs[0] -ne $e.closedMs[0]) {
        throw 'Missing load or progress'
    }
    $last = 0
    foreach ($seq in @($p.progress)+@($a.progress)) {
        if ($seq -le $last) { throw 'Other seat stalled' }
        $last = $seq
    }
}

function Measure-CycleControl($Rows,[ValidateSet('output','blocked')]$Mode) {
    if (!$Rows.Count) { throw 'No control identity' }
    $run = ([guid]$Rows[0].run).ToString()
    $holder = $Rows[0].holder
    $order = @(foreach ($n in 1..10) { foreach ($stage in 'B','F','P','A','E') { "cycle-$n-$stage" } })
    $previous = -1
    foreach ($r in $Rows) {
        $pos = [array]::IndexOf($order,$r.phase)
        if ($pos -le $previous -or $r.mode -cne $Mode -or $r.run -cne $run -or $r.by_seat -ne $false -or
            $holder.pid -le 0 -or $holder.created -le 0 -or $r.holder.pid -ne $holder.pid -or
            $r.holder.created -ne $holder.created -or !$r.handles.Count -or $r.handles.Count -ne $r.kinds.Count -or
            @($r.handles | Sort-Object -Unique).Count -ne $r.handles.Count) { throw 'Invalid control snapshot' }
        $previous = $pos
    }
    if ($Rows.Count -ne 50) {
        return [pscustomobject]@{run=$run; mode=$Mode; status='missing'; points=@(); patterns=@()}
    }
    $seen = @{}
    $stock = @()
    $eligible = @()
    $lastH = $Rows[0].handles.Count
    $points = @(foreach ($n in 1..10) {
        $offset = ($n-1)*5
        $five = $Rows[$offset..($offset+4)]
        Assert-CyclePair $five $Mode $seen
        $b,$f,$p,$a,$e = $five
        $roles = @('input','output','shell','job' | ForEach-Object { $f.owner.roles.$_ })
        if (@($roles | Sort-Object -Unique).Count -ne 4 -or @($roles | Where-Object {
            $_ -le 0 -or $_ -notin $f.handles -or $_ -notin $p.handles }).Count) { throw 'Missing role' }
        $new = @($f.handles | Where-Object { $_ -notin $b.handles -and $_ -in $p.handles -and $_ -notin $roles })
        $left = @($new | Where-Object { $_ -in $a.handles })
        $added = @($left | Where-Object { $_ -in $e.handles })
        $kept = @($stock | Where-Object { $_ -in $b.handles -and $_ -in $f.handles -and $_ -in $p.handles -and
            $_ -in $a.handles -and $_ -in $e.handles })
        $lost = $stock.Count - $kept.Count
        $stock = @($kept)+@($added)
        $patterns = @(foreach ($id in $left) {
            $pattern = Get-CyclePattern $f $p $a $id
            if ($n -eq 1 -and $id -in $added -and (Get-CycleType $e $id) -ceq $pattern.Split('|')[-1]) {
                $eligible += $pattern
            }
            $pattern
        })
        $types = @(foreach ($id in $stock) { Get-CycleType $e $id })
        [pscustomobject]@{cycle=$n; turnover=($lost -gt 0 -and $added.Count -gt 0); candidates=$new.Count; after=$left.Count; added=$added.Count; lost=$lost
            kept=$kept.Count; C=$stock.Count; H=$e.handles.Count; U=@($types -like 'Unknown:*').Count
            deltaC=($added.Count-$lost); deltaH=($e.handles.Count-$lastH)
            types=$types; reusedRoles=@($stock | Where-Object { $_ -in $roles }).Count; patterns=$patterns; initialDelta=($e.handles.Count-$Rows[0].handles.Count)
            totals=@($five | ForEach-Object { $_.handles.Count })
            kinds=@($five | ForEach-Object { ,@($_.kinds | Group-Object | Select-Object Name,Count) })}
        $lastH = $e.handles.Count
    })
    $c = Get-CycleTrend $points.C
    $h = Get-CycleTrend $points.H
    $u = Get-CycleTrend $points.U
    $mix = @(foreach ($pt in $points[1..9]) {
        (@($pt.types | ForEach-Object { $_.Split(':')[0] } | Sort-Object) -join '|')
    })
    $status = if ($c -eq 'growth' -or $u -eq 'growth') { 'fail' }
        elseif ($c -eq 'flat' -and $h -eq 'flat' -and @($mix | Sort-Object -Unique).Count -eq 1) { 'bounded' }
        else { 'intermediate' }
    $patterns = @(foreach ($pat in $eligible) {
        $type = $pat.Split('|')[-1]
        $counts = @(foreach ($pt in $points) { @($pt.types -ceq $type).Count })
        if ($type -like 'Unknown:*' -and @($points.U | Sort-Object -Unique).Count -ne 1) { continue }
        if (@($counts | Sort-Object -Unique).Count -eq 1 -and
            !@($points | Where-Object reusedRoles -gt 0).Count) { $pat }
    })
    [pscustomobject]@{run=$run; mode=$Mode; status=$status; points=$points; patterns=$patterns
        investigate=($c -eq 'flat' -and $h -eq 'growth'); cTrend=$c; hTrend=$h; unknownTrend=$u}
}

# The remaining external checks (including seat attribution) are still mandatory.
function Compare-CycleCandidates($Control,$Area,[ValidateSet('output','blocked')]$Mode) {
    $summary = Measure-SeatCandidates $Area
    if ($Mode -eq 'blocked' -and $Area[2].writingMs -lt 250) { throw 'Blocked write not evidenced' }
    if ($Control.mode -cne $Mode -or $Control.run -eq $summary.run -or $Control.status -eq 'fail') {
        throw 'Wrong control or prohibited measurement'
    }
    $b,$f,$p,$a = $Area
    $roles = @('input','output','shell','job' | ForEach-Object { $f.owner.roles.$_ })
    $gone = $true
    $reuse = @(foreach ($role in 'input','output','shell','job') {
        $state = $a.roleReview.$role
        $id = $f.owner.roles.$role
        if ($state -eq 'missing' -and $id -notin $a.handles) { continue }
        $oldType = Get-CycleType $p $id
        $newType = Get-CycleType $a $id
        if ($state -eq 'different-type' -and $newType -notlike 'Unknown:*' -and $newType -cne $oldType) {
            [pscustomobject]@{role=$role; state=$state; before=$oldType; after=$newType}
            continue
        }
        if ($role -eq 'shell' -and $state -eq 'different-process' -and $newType -ceq 'Process') {
            $targets = @($a.processTargets | Where-Object number -eq $id)
            if ($targets.Count -eq 1 -and $targets[0].pid -gt 0 -and $targets[0].pid -ne $f.owner.shell.pid) {
                [pscustomobject]@{role=$role; state=$state; before=$f.owner.shell.pid; after=$targets[0].pid}
                continue
            }
        }
        $gone = $false
    })
    $patterns = @(foreach ($id in $f.handles) {
        if ($id -notin $roles -and $id -notin $b.handles -and $id -in $p.handles -and $id -in $a.handles) {
            Get-CyclePattern $f $p $a $id
        }
    })
    if ($patterns.Count -ne $summary.remaining) { throw 'Candidate count mismatch' }
    $matches = @(if ($Control.status -eq 'bounded' -and $gone -and $a.consoleClosed -eq $true) {
        foreach ($g in @($patterns | Group-Object -CaseSensitive)) {
            $parts = $g.Name.Split('|')
            if ($g.Name -match 'Unknown:' -and @($parts | Sort-Object -Unique).Count -ne 1) { continue }
            $limit = @($Control.patterns -ceq $g.Name).Count
            if ($limit -eq $g.Count) { [pscustomobject]@{pattern=$g.Name; count=$limit} }
        }
    })
    $count = 0
    foreach ($match in $matches) { $count += $match.count }
    [pscustomobject]@{control=$Control.run; run=$summary.run; rolesGone=$gone; roleReuse=$reuse; patterns=$patterns
        matched=$matches; unmatched=($patterns.Count-$count); review=$summary}
}
