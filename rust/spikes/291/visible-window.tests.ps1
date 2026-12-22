#requires -Version 7.4
# Synthetic gates only. Never start a driver, a product or a console.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\visible-window.ps1"
. "$PSScriptRoot\manual.ps1" -Revision ('a' * 40)
function Expect-Rejection([scriptblock]$Call, $Reason) {
    try { & $Call } catch {
        if ($_.Exception.Message -notlike "*$Reason*") { throw }
        return
    }
    throw "Accepted invalid input ($Reason)"
}
Assert-WindowScope 2 2 $true $false
Expect-Rejection { Assert-WindowScope 14 2 $true $false } 'desktop 2'
Expect-Rejection { Assert-WindowScope 2 14 $true $false } 'desktop 2'
Expect-Rejection { Assert-WindowScope 2 2 $false $false } 'desktop 2'
Expect-Rejection { Assert-WindowScope 2 2 $true $true } 'desktop 2'
Expect-Rejection { Assert-WindowRoot 'C:\Users\ordinary\src' } 'dedicated'
Expect-Rejection { Assert-WindowRoot 'E:\BT291-window\..\ordinary' } 'dedicated'
foreach ($step in 'prepare','route','before','second') {
    Expect-Rejection { Invoke-Bt291Manual seat $step -VisibleWindow } 'H07/H08 only'
}
Expect-Rejection { Invoke-Bt291Manual area window explorer update -VisibleWindow } 'H07/H08 only'
# Force a storage error, including when this test runs inside a real checkout.
$old = $env:TEMP
foreach ($layout in 'seat','area') {
    Push-Location $env:SystemRoot
    try {
        Expect-Rejection { Invoke-Bt291Manual $layout window -VisibleWindow } 'dedicated'
    } finally { Pop-Location }
    if ($env:TEMP -ne $old) { throw 'Did not restore environment' }
}
& {
    $fixture = 'E:\dummy'
    $launcher = @{sid='owner'; explorer=4; explorerCreated='start'}
    $driver = @{Id=7; HasExited=$false}
    $ready = @{entry=8; host=@{pid=9}; close_now=$false}
    $rows = @{
        'ProcessId=7' = @{ProcessId=7; ParentProcessId=$PID; SessionId=2}
        'ProcessId=8' = @{ProcessId=8; ParentProcessId=7; SessionId=2}
        'ProcessId=9' = @{ProcessId=9; ParentProcessId=8; SessionId=2
            ExecutablePath="$fixture\temp\bt 更新 e2e-7-0\install\slots\a\browser-terminal.exe"}
    }
    function Get-WindowLauncher { $launcher }
    function Get-CimInstance($ClassName, $Filter) { $rows[$Filter] }
    function Invoke-CimMethod($InputObject, $MethodName) { @{Sid='owner'} }
    Assert-WindowProcesses $ready $driver $launcher $fixture
    Expect-Rejection { Assert-WindowProcesses $ready $driver $launcher 'E:\other' } 'image'
    $rows['ProcessId=8'].SessionId = 14
    Expect-Rejection { Assert-WindowProcesses $ready $driver $launcher $fixture } 'mismatch'
    $rows['ProcessId=8'].SessionId = 2
    $rows['ProcessId=9'].ParentProcessId = 17
    Expect-Rejection { Assert-WindowProcesses $ready $driver $launcher $fixture } 'mismatch'
    $driver.HasExited = $true
    Expect-Rejection { Assert-WindowProcesses $ready $driver $launcher $fixture } 'eligible'
}
'Window preflight and synthetic identity tests passed.'
