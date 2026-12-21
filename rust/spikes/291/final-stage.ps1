# A only. Bind each one-shot stage to its own evidence directory. The normal
# account still retrieves records solely via the observer.
function Read-CycleLog($Log,$Mode) {
    $header = @(foreach ($line in [IO.File]::ReadLines($Log)) {
        if ($line -match '\bBT291_CYCLE (\{.*\})$') { $Matches[1] | ConvertFrom-Json }
    })
    if ($header.Count -ne 1 -or $header[0].mode -cne $Mode) { throw 'Missing cycle identity' }
    $run = ([guid]$header[0].run).ToString()
    $rows = @(foreach ($line in [IO.File]::ReadLines($Log)) {
        if ($line -match '\bBT291_CONTROL (\{.*\})$') { $Matches[1] | ConvertFrom-Json }
    })
    if (!$rows.Count) { return [pscustomobject]@{run=$run; mode=$Mode; status='missing'; points=@(); patterns=@()} }
    $result = Measure-CycleControl $rows $Mode
    if ($result.run -cne $run) { throw 'Mixed control run' }
    return $result
}

# A failed driver never becomes a successful measurement. Only an audited
# collection failure can unblock a different, independent one-shot stage.
function Get-MissingRecord($Base,$Sha,$Stage,$Dir,$Name,$Entry,[switch]$Review) {
    $log = "$Dir\$Name.log"
    $mode = $Stage.Split('-')[-1]
    $events = @(foreach ($line in [IO.File]::ReadLines($log)) {
        if ($line -match '\bBT291_(DRIVER|CYCLE|CONTROL|MEASURE|SEAT|MISSING) (\{.*\})$') {
            [pscustomobject]@{event=$Matches[1]; data=($Matches[2] | ConvertFrom-Json)}
        }
    })
    $drivers = @($events | Where-Object event -eq DRIVER | ForEach-Object data)
    $d = $drivers[0]
    if ($drivers.Count -ne 1 -or $d.process.pid -ne $Entry.driver.pid -or
        $d.process.created -ne $Entry.driver.created -or $d.parent -ne $Entry.shell -or
        $d.console -ne $true -or $d.ambient.in_job -ne $false -or $null -ne $d.ambient.limit_flags) {
        throw 'Unverified execution source'
    }
    $ancestry = @(Get-Content -LiteralPath "$Dir\ancestry.json" -Raw | ConvertFrom-Json)
    if ($ancestry[0].pid -ne $Entry.shell -or $ancestry[0].ambient.in_job -ne $false -or
        $null -ne $ancestry[0].ambient.limit_flags -or !$ancestry[0].console) { throw 'Wrong shell' }
    $p = Get-Process -Id $d.process.pid -ErrorAction SilentlyContinue
    if ($p -and $p.StartTime.ToFileTimeUtc() -eq $d.process.created) { throw 'Driver still running' }
    $headers = @($events | Where-Object event -in CYCLE,MEASURE)
    $holders = @{}
    if ($Stage -like 'control-*') {
        if ($headers.Count -ne 1 -or $headers[0].event -ne 'CYCLE') { throw 'Wrong control header' }
        $control = Read-CycleLog $log $mode
        if ($control.status -eq 'fail') { throw 'Cannot downgrade growth' }
        $run = $control.run
    } else {
        if ($headers.Count -notin 1,2 -or $headers[0].event -ne 'MEASURE' -or !$headers[0].data.by_seat -or
            ($headers.Count -eq 2 -and ($headers[1].data.by_seat -or $headers[1].event -ne 'MEASURE' -or
             $headers[1].data.run -eq $headers[0].data.run))) { throw 'Wrong measurement header' }
        foreach ($h in $headers) {
            if ($h.data.blocked -ne $false) { throw 'Wrong measurement mode' }
            $run = ([guid]$h.data.run).ToString()
        }
    }
    foreach ($sample in @($events | Where-Object event -in CONTROL,SEAT)) {
        $row = $sample.data
        if ($row.run -notin $headers.data.run -or !$row.holder.pid -or !$row.holder.created -or
            (($Stage -like 'control-*') -ne ($sample.event -eq 'CONTROL'))) { throw 'Unexpected sample' }
        $key = "$($row.holder.pid)/$($row.holder.created)"
        if ($holders.ContainsKey($row.run) -and $holders[$row.run] -ne $key) { throw 'Holder changed' }
        $holders[$row.run] = $key
    }
    $missing = @($events | Where-Object event -eq MISSING | ForEach-Object data)
    if ($Entry.failure -eq 'driver') {
        if ($Entry.exitCode -le 0 -or $missing.Count -ne 1 -or $missing[0].cause -ne 'pss' -or
            $missing[0].run -cne $run) { throw 'No positive acquisition failure evidence' }
    } elseif ($Entry.failure -ne 'timeout') { throw 'Unsafe failure class' }
    $hashes = @(foreach ($file in $log,"$log.err","$Dir\index.jsonl","$Dir\ancestry.json") {
        (Get-FileHash -LiteralPath $file -ErrorAction Stop).Hash
    })
    $token = "$Sha $Stage $($Entry.attempt) $run $($hashes -join ' ')"
    $receipt = "$Dir\missing.reviewed"
    if ($Review) {
        $audit = Read-Host 'Enter the audit approval Issue 291 comment ID'
        if ($audit -cnotmatch '\A[1-9][0-9]{8,19}\z') { throw 'Missing audit post' }
        $answer = Read-Host 'After independent checks enter: RUN natural-exit zero-survivors normal-unchanged evidence-intact no-conflict'
        if ($answer -cne "$run natural-exit zero-survivors normal-unchanged evidence-intact no-conflict") {
            throw 'Missing safety confirmation'
        }
        $null = New-Item -ItemType File -Path $receipt -Value "$token $audit" -ErrorAction Stop
    }
    $value = [IO.File]::ReadAllText($receipt)
    if ($value -cnotmatch ('\A'+[regex]::Escape($token)+' ([1-9][0-9]{8,19})\z')) { throw 'Audit binding changed' }
    return [ordered]@{attempt=$Entry.attempt; run=$run; status='missing'; audit=$Matches[1]
        hash=($hashes -join ' '); driver=$Entry.driverHash}
}

function Get-FinalRecord($Base,$Sha,$Stage,[switch]$Review) {
    $attempt = [IO.File]::ReadAllText("$Base\final-$Sha-$Stage.attempt")
    if ($attempt -cnotmatch '^[0-9a-f]{32}$') { throw 'Wrong attempt' }
    $dir = "$Base\external-$Sha-retry-$attempt"
    $mode = $Stage.Split('-')[-1]
    $name = "both-5-$mode-paired"
    $entries = @(Get-Content -LiteralPath "$dir\index.jsonl" | ForEach-Object { $_ | ConvertFrom-Json })
    if ($entries.Count -ne 2 -or $entries[0].status -ne 'started') {
        throw 'Previous stage incomplete'
    }
    foreach ($row in $entries) {
        if ($row.attempt -cne $attempt -or $row.revision -cne $Sha -or $row.cell -cne $name -or
            $row.driverHash -cne $entries[0].driverHash -or $row.shell -ne $entries[0].shell) {
            throw 'Previous stage mismatch'
        }
    }
    if ($entries[1].status -eq 'stopped') {
        return Get-MissingRecord $Base $Sha $Stage $dir $name $entries[1] -Review:$Review
    }
    if ($Review -or $entries[1].status -ne 'review' -or $entries[1].exitCode -ne 0 -or
        $null -ne $entries[1].failure -or !$entries[1].run) { throw 'Previous stage not reviewed' }
    if ($Stage -like 'control-*') {
        $log = "$dir\$name.log"
        $control = Read-CycleLog $log $mode
        if ($control.run -cne $entries[1].run) { throw 'Control ID mismatch' }
        return [ordered]@{attempt=$attempt; run=$control.run; status=$control.status
            hash=(Get-FileHash -LiteralPath $log).Hash; driver=$entries[1].driverHash}
    }
}

function Get-CycleBinding($Base,$Sha) {
    $out = Get-FinalRecord $Base $Sha 'control-output'
    $blocked = Get-FinalRecord $Base $Sha 'control-blocked'
    if ($out.run -eq $blocked.run -or $out.attempt -eq $blocked.attempt -or
        $out.driver -cne $blocked.driver) { throw 'Mixed controls' }
    return [ordered]@{revision=$Sha; output=$out; blocked=$blocked}
}

function Confirm-CycleReview($Base,$Sha) {
    $binding = Get-CycleBinding $Base $Sha
    $answer = Read-Host 'After the audit post, enter the reviewed output and blocked run IDs separated by one space'
    if ($answer -cne "$($binding.output.run) $($binding.blocked.run)") { throw 'Not reviewed' }
    $value = $binding | ConvertTo-Json -Compress -Depth 5
    $null = New-Item -ItemType File -Path "$Base\cycles-$Sha.reviewed" -Value $value -ErrorAction Stop
    if ([IO.File]::ReadAllText("$Base\cycles-$Sha.reviewed") -cne $value) { throw 'Marker mismatch' }
    Write-Host 'Cycle review recorded.'
}

function New-FinalAttempt($Base,$Sha,$Stage) {
    $marker = "$Base\cycles-$Sha.reviewed"
    switch ($Stage) {
        'control-output' {
            if (Test-Path -LiteralPath $marker) { throw 'Already reviewed' }
        }
        'control-blocked' {
            if (Test-Path -LiteralPath $marker) { throw 'Already reviewed' }
            $null = Get-FinalRecord $Base $Sha 'control-output'
        }
        { $_ -in 'main-output','main-blocked' } {
            $binding = Get-CycleBinding $Base $Sha
            if ([IO.File]::ReadAllText($marker) -cne ($binding | ConvertTo-Json -Compress -Depth 5)) {
                throw 'Both audited controls required'
            }
            $mode = $Stage.Split('-')[-1]
            if ($binding[$mode].status -eq 'fail') { throw 'Growth: skip this measurement' }
            if ($mode -eq 'blocked' -and $binding.output.status -ne 'fail') {
                $null = Get-FinalRecord $Base $Sha 'main-output'
            }
        }
        default { throw 'Unknown final stage' }
    }
    $attempt = [guid]::NewGuid().ToString('N')
    $path = "$Base\external-$Sha-retry-$attempt"
    $null = New-Item -ItemType File -Path "$Base\final-$Sha-$Stage.attempt" -Value $attempt -ErrorAction Stop
    $null = New-Item -ItemType Directory -Path $path -ErrorAction Stop
    return @{path=$path; attempt=$attempt}
}
