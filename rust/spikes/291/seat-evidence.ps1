# Offline validation of BT291_CONTROL and BT291_SEAT. Never assigns a pass.
. "$PSScriptRoot\cycles.ps1"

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
