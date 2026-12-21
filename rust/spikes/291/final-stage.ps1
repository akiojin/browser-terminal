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
function Get-FinalRecord($Base,$Sha,$Stage) {
    $attempt = [IO.File]::ReadAllText("$Base\final-$Sha-$Stage.attempt")
    if ($attempt -cnotmatch '^[0-9a-f]{32}$') { throw 'Wrong attempt' }
    $dir = "$Base\external-$Sha-retry-$attempt"
    $mode = $Stage.Split('-')[-1]
    $name = "both-5-$mode-paired"
    $entries = @(Get-Content -LiteralPath "$dir\index.jsonl" | ForEach-Object { $_ | ConvertFrom-Json })
    if ($entries.Count -ne 2 -or $entries[0].status -ne 'started' -or $entries[1].status -ne 'review' -or
        $entries[1].exitCode -ne 0 -or $null -ne $entries[1].failure -or !$entries[1].run) {
        throw 'Previous stage incomplete'
    }
    foreach ($row in $entries) {
        if ($row.attempt -cne $attempt -or $row.revision -cne $Sha -or $row.cell -cne $name -or
            $row.driverHash -cne $entries[0].driverHash -or $row.shell -ne $entries[0].shell) {
            throw 'Previous stage mismatch'
        }
    }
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
