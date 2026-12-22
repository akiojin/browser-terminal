#requires -Version 7.4
# Dot-source in a fresh external pwsh. Use the same function after re-login.
param([Parameter(Mandatory)][ValidatePattern('\A[a-f0-9]{40}\z')][string]$Revision)
$script:Bt291Revision = $Revision
function Invoke-Bt291Manual {
    param(
        [Parameter(Mandatory)][ValidateSet('seat','area')]$Layout,
        [Parameter(Mandatory)][ValidateSet('prepare','route','window','before','second')]$Step,
        [string]$Route, [string]$End, [switch]$VisibleWindow
    )
    $saved = @{}
    try {
        if ($VisibleWindow) {
            foreach ($key in 'HOME','USERPROFILE','HOMEDRIVE','HOMEPATH','APPDATA','LOCALAPPDATA',
                             'TMP','TEMP','CARGO_HOME','RUSTUP_HOME','PATH','GIT_CONFIG_GLOBAL','CARGO_NET_OFFLINE') {
                $saved[$key] = [Environment]::GetEnvironmentVariable($key)
            }
        }
        Invoke-Bt291Step $Layout $Step $Route $End $VisibleWindow
    } finally {
        foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key, $saved[$key]) }
    }
}

function Invoke-Bt291Step($Layout, $Step, $Route, $End, $VisibleWindow) {
    Set-StrictMode -Version Latest
    $ErrorActionPreference = 'Stop'
    . "$PSScriptRoot\direct-driver.ps1"
    $role = if ($Step -eq 'second') { 'BT291B' } else { 'BT291A' }
    $me = [Security.Principal.WindowsIdentity]::GetCurrent()
    if ($VisibleWindow) {
        if ($Step -cne 'window' -or $Layout -cnotin 'seat','area' -or $Route -or $End) { throw 'H07/H08 only' }
        . "$PSScriptRoot\visible-window.ps1"
        $base = Split-Path (Split-Path $PWD.Path -Parent) -Parent
        Initialize-WindowStorage $base
        $launcher = Get-WindowLauncher
    } else {
        if ($me.Name -ne "$env:COMPUTERNAME\$role" -or $me.Groups.Value -contains 'S-1-5-32-544') {
            throw 'Wrong logon'
        }
        $base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'BT291'
    }
    if ($PSScriptRoot -ne "$base\src\rust\spikes\291" -or $PWD.Path -ne "$base\src\rust" -or
        (Get-ChildItem Env: | Where-Object Name -Match '^BT(_|291_)')) { throw 'Need isolated checkout and fresh shell' }
    $head = git.exe rev-parse HEAD
    if ($LASTEXITCODE -or $head -cne $script:Bt291Revision) { throw 'Wrong commit' }
    $changes = git.exe status --porcelain
    if ($LASTEXITCODE -or $changes -or (node.exe --version) -notmatch '^v22\.') { throw 'Need clean checkout and Node 22' }
    $test = @{
        prepare='manual::prepare_login_entry'
        route='routes_test::operator_route'
        window='manual::close_console'
        before='manual::wait_for_second_logon'
        second='manual::second_logon_open'
    }[$Step]
    if ($Step -in 'prepare','route') {
        if ($Route -cnotin 'explorer','login' -or $End -cnotin 'update','kill','tree') { throw 'Wrong route/end' }
    } elseif ($Route -or $End) { throw 'Unexpected route/end' }
    $out = (New-Item -ItemType Directory -Path "$base\manual-$head-$([guid]::NewGuid().ToString('N'))").FullName
    Save-ExternalChain $out
    if ($VisibleWindow) {
        $launcher | ConvertTo-Json | Set-Content -LiteralPath "$out\launcher.json"
    }
    $old = $env:BT_BUILD_COMMIT, $env:CARGO_TARGET_DIR, $env:CARGO_PROFILE_DEV_DEBUG
    try {
        $env:BT_BUILD_COMMIT = $head
        $env:CARGO_TARGET_DIR = "$base\build"
        $env:CARGO_PROFILE_DEV_DEBUG = '0'
        $artifact = Build-DirectDriver $out
        $info = New-DriverStartInfo $artifact @("comparison::operator_test::$test",'--exact','--ignored','--nocapture')
    } finally {
        $env:BT_BUILD_COMMIT, $env:CARGO_TARGET_DIR, $env:CARGO_PROFILE_DEV_DEBUG = $old
    }
    $info.Environment['BT291_LAYOUT'] = $Layout
    if ($VisibleWindow) {
        $info.Environment['BT291_VISIBLE_WINDOW'] = 'yes'
        $info.RedirectStandardInput = $true
        $current = Get-WindowLauncher
        if ($current.explorerCreated -ne $launcher.explorerCreated -or $current.explorer -ne $launcher.explorer) {
            throw 'Desktop changed during build'
        }
    }
    if ($Route) {
        $info.Environment['BT291_ROUTE'] = $Route
        $info.Environment['BT291_END'] = $End
    }
    if ($Step -in 'route','second') { $info.Environment['BT291_RUN'] = ([guid](Read-Host 'run')).ToString() }
    if ($Step -eq 'second') { $info.Environment['BT291_HOLDER_PID'] = [string][uint32](Read-Host 'holder.pid') }
    $log = "$out\driver.log"
    $info.RedirectStandardOutput = $info.RedirectStandardError = $true
    $stderr = [IO.File]::Create("$log.err")
    try {
        $proc = [Diagnostics.Process]::Start($info)
        $copy = $proc.StandardError.BaseStream.CopyToAsync($stderr)
        # Leave stdin attached for the operator's "done" confirmation.
        while ($null -ne ($line = $proc.StandardOutput.ReadLine())) {
            Add-Content -LiteralPath $log -Value $line
            if ($line -match '\bBT291_\w+ \{.*\}$|^Use the second logon now\.') { Write-Host $Matches[0] }
            if ($VisibleWindow -and $line -match '\bBT291_WINDOW_READY (\{.*\})$') {
                $ready = $Matches[1] | ConvertFrom-Json
                try {
                    Assert-WindowProcesses $ready $proc $launcher $base
                    $answer = Read-Host 'Only after visual confirmation and approval: arm <run>'
                    Assert-WindowProcesses $ready $proc $launcher $base
                    if ($answer -ceq "arm $($ready.run)") {
                        $proc.StandardInput.WriteLine($answer)
                    }
                } catch {
                    Write-Warning 'Confirmation failed. Stop and retain evidence.'
                } finally { $proc.StandardInput.Close() }
            }
        }
        $proc.WaitForExit()
        $copy.GetAwaiter().GetResult() | Out-Null
        $index = @{step=$Step; layout=$Layout; revision=$head; shell=$PID; driverHash=$artifact.sha256; exitCode=$proc.ExitCode}
        if ($VisibleWindow) { $index.launcher = $launcher }
        $index |
            ConvertTo-Json | Set-Content -LiteralPath "$out\index.json"
        if ($proc.ExitCode) { throw 'Stop and retain evidence' }
        Assert-DriverEvidence $log $proc.Id
    } finally { $stderr.Dispose() }
}
