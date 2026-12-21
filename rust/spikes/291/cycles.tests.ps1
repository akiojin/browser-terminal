# Synthetic only. No driver or observer is started.
$ErrorActionPreference='Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot\seat-evidence.ps1"
. "$PSScriptRoot\final-stage.ps1"

function Assert-Result($Value,$Message) { if (!$Value) { throw $Message } }
function Assert-Throws([scriptblock]$Action) {
    try { $null = & $Action } catch { return }
    throw 'Expected rejection'
}

function New-CycleFixture($Mode,$Counts) {
    $run = [guid]::NewGuid().ToString()
    $prev = 0
    foreach ($n in 1..10) {
        $pair = @(foreach ($i in 0,1) {
            @{birth=[guid]::NewGuid().ToString(); shell=@{pid=10+$i; created=$n}
                counter=@{pid=20+$i; created=$n}}
        })
        foreach ($phase in 'B','F','P','A','E') {
            $state = @{B='';F='1';P='11';A='01';E='00'}[$phase]
            $seats = @(for ($j=0;$j -lt $state.Length;$j++) {
                $alive = $state[$j] -eq '1'
                $pair[$j] + @{alive=$alive; eof=!$alive; tail=!$alive; gaps=0
                    seq=if($phase -eq 'F'){3}else{9}
                    writing_ms=if($Mode -eq 'blocked' -and $phase -eq 'P' -and !$j){300}else{0}}
            })
            $handles = @(100)
            $kinds = @('File')
            $count = if ($phase -eq 'B') { $prev } else { $Counts[$n-1] }
            for ($k=0;$k -lt $count;$k++) {
                $handles += 101+$k
                $kinds += 'Unknown'
            }
            $group = @(if ($count) {
                @{numbers=@($handles[1..$count]); flags=0; reason='no-type-flag'; typeBytes=$null}
            })
            if ($phase -in 'F','P') {
                $handles += 1,2,3,4
                $kinds += 'File','File','Process','Job'
            }
            $progress = @(if ($phase -eq 'P') {4,5,6} elseif ($phase -eq 'A') {7,8,9})
            $closed = @(if ($phase -in 'A','E') {10}; if ($phase -eq 'E') {12})
            $review = @{}
            foreach ($role in 'input','output','shell','job') { $review[$role]='same-number-and-type' }
            [pscustomobject]@{phase="cycle-$n-$phase";mode=$Mode;run=$run;holder=@{pid=7;created=8}
                by_seat=$false;seats=$seats;progress=$progress;closedMs=$closed;roleReview=$review
                owner=$pair[0]+@{roles=@{input=1;output=2;shell=3;job=4}}
                handles=$handles;kinds=$kinds;unknown=$group;consoleClosed=$true}
        }
        $prev=$count
    }
}

$flat = @(New-CycleFixture output (@(1)*10))
$control = Measure-CycleControl $flat output
Assert-Result ($control.status -eq 'bounded' -and $control.points[9].kept -eq 1) 'Plateau'
Assert-Result ($control.points[9].deltaH -eq 0 -and $control.points[9].deltaC -eq 0) 'Differences'
$growth = @(New-CycleFixture blocked (1..10))
Assert-Result ((Measure-CycleControl $growth blocked).status -eq 'fail') 'Growing by one'
Assert-Result ((Get-CycleTrend @(9,1,2,2,3,3,4,4,5,5)) -eq 'growth') 'Four intermittent increases'
Assert-Result ((Get-CycleTrend @(1,1,2,2,2,3,3,4,4,4)) -eq 'intermediate') 'Three increases'
Assert-Result ((Get-CycleTrend @(1,1,2,1,2,3,3,4,5,6)) -eq 'intermediate') 'Mixed'
Assert-Result ((Measure-CycleControl $flat[0..48] output).status -eq 'missing') 'Missing E'
Assert-Throws { Measure-CycleControl ($flat[1,0]+$flat[2..49]) output }
Assert-Throws { Measure-CycleControl $flat blocked }
$changed = @(New-CycleFixture output (@(1)*10))
$changed[49].kinds[1] = 'Key'
Assert-Result ((Measure-CycleControl $changed output).status -eq 'intermediate') 'Changed type'
$swap = @(New-CycleFixture output (@(1)*10))
# The previous number disappears at the third B. A different Unknown appears at F.
foreach ($r in $swap[10..49]) {
    if ($r.phase -eq 'cycle-3-B') {
        $r.handles = @(100,150)
        $r.kinds = @('File','File')
        $r.unknown = @()
    } else {
        $r.handles[1] = 151
        $r.unknown[0].numbers = @(151)
    }
}
$turned = Measure-CycleControl $swap output
Assert-Result ($turned.status -eq 'bounded' -and $turned.points[2].turnover -and
    $turned.points[2].lost -eq 1 -and $turned.points[2].added -eq 1) 'Flat with turnover'
$outside = @(New-CycleFixture output (@(1)*10))
foreach ($n in 3..10) {
    $e = $outside[$n*5-1]
    foreach ($i in 3..$n) { $e.handles += 500+$i; $e.kinds += 'File' }
}
$extra = Measure-CycleControl $outside output
Assert-Result ($extra.investigate -and $extra.status -eq 'intermediate') 'Outside candidate set'

$area = @(New-CycleFixture output (@(1)*10))[0..3]
$area[0].phase='base'
$area[1].phase='first'
$area[2].phase='before'
$area[3].phase='after'
Assert-Result ((Compare-CycleCandidates $control $area output).unmatched -eq 0) 'Matched Unknown'
$area[3].unknown[0].flags=2
Assert-Result ((Compare-CycleCandidates $control $area output).unmatched -eq 1) 'Flag mismatch'
$area[3].unknown[0].flags=0
$area[3].unknown[0].reason='null-type-pointer'
$area[3].unknown[0].flags=1
$area[3].unknown[0].typeBytes=8
Assert-Result ((Compare-CycleCandidates $control $area output).unmatched -eq 1) 'Reason mismatch'
$area[3].unknown[0]=@{flags=0;typeBytes=$null;reason='no-type-flag';numbers=@(101)}
$area[3].handles += 4
$area[3].kinds += 'IRTimer'
Assert-Result ((Compare-CycleCandidates $control $area output).unmatched -eq 1) 'Role number present'
function Write-ControlFixture($Root,$Sha,$Stage,$Data) {
    $attempt = New-FinalAttempt $Root $Sha $Stage
    $name = "both-5-$($Stage.Split('-')[1])-paired"
    $entry = @{revision=$Sha;attempt=$attempt.attempt;cell=$name;run=$Data[0].run;driverHash='test'
        shell=10;exitCode=0;failure=$null;status='started'}
    $entry | ConvertTo-Json -Compress | Set-Content "$($attempt.path)\index.jsonl"
    $entry.status='review'
    $entry | ConvertTo-Json -Compress | Add-Content "$($attempt.path)\index.jsonl"
    $lines = @("BT291_CYCLE $(@{mode=$Data[0].mode;run=$Data[0].run} | ConvertTo-Json -Compress)")
    $lines += foreach ($pt in $Data) {
        "BT291_CONTROL $($pt | ConvertTo-Json -Depth 12 -Compress)"
    }
    $lines | Set-Content "$($attempt.path)\$name.log"
}
$root = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString('N')))).FullName
$sha = 'a'*40
try {
    Write-ControlFixture $root $sha control-output $flat
    Assert-Throws { New-FinalAttempt $root $sha control-output }
    Write-ControlFixture $root $sha control-blocked $growth
    $binding = Get-CycleBinding $root $sha
    Assert-Result ($binding.output.status -eq 'bounded' -and $binding.blocked.status -eq 'fail') 'Log recovery'
    Set-Content "$root\pilot-$sha.reviewed" 'old'
    Assert-Throws { New-FinalAttempt $root $sha main-output }
    $marker = "$root\cycles-$sha.reviewed"
    $wrong = Get-CycleBinding $root $sha
    $wrong.blocked.run = [guid]::NewGuid().ToString()
    $wrong | ConvertTo-Json -Depth 5 -Compress | Set-Content $marker -NoNewline
    Assert-Throws { New-FinalAttempt $root $sha main-output }
    function Read-Host { "$($binding.output.run) $($binding.blocked.run)" }
    Remove-Item -LiteralPath $marker
    Confirm-CycleReview $root $sha
    Assert-Throws { New-FinalAttempt $root $sha main-blocked }
    $null = New-FinalAttempt $root $sha main-output
    Assert-Throws { New-FinalAttempt $root $sha main-output }
} finally {
    Remove-Item -LiteralPath $root -Recurse
}
# Seconds: sample, settling, starts, drains, progress, blocked writes, fixed overhead.
$holderSeconds = 50*2 + 20 + 20*3 + 20*2 + 20*0.4 + 10*1 + 15
Assert-Result ($holderSeconds -lt 300 -and $holderSeconds+30 -lt 360) 'Budget'
"Cycle fixtures passed. Estimate $holderSeconds s holder / $($holderSeconds+30) s driver."
