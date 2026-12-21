#requires -Version 7.4
# Dot-source in a fresh external pwsh. Use the same function after re-login.
param([Parameter(Mandatory)][ValidatePattern('\A[a-f0-9]{40}\z')][string]$Revision)
$script:Bt291Revision = $Revision
function Invoke-Bt291Manual {
    param(
        [Parameter(Mandatory)][ValidateSet('seat','area')]$Layout,
        [Parameter(Mandatory)][ValidateSet('prepare','route','window','before','second')]$Step,
        [string]$Route, [string]$End
    )
    Set-StrictMode -Version Latest
    $ErrorActionPreference = 'Stop'
    . "$PSScriptRoot\direct-driver.ps1"
    $role = if ($Step -eq 'second') { 'BT291B' } else { 'BT291A' }
    $me = [Security.Principal.WindowsIdentity]::GetCurrent()
    if ($me.Name -ne "$env:COMPUTERNAME\$role" -or $me.Groups.Value -contains 'S-1-5-32-544') {
        throw 'Wrong logon'
    }
    $base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'BT291'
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
        }
        $proc.WaitForExit()
        $copy.GetAwaiter().GetResult() | Out-Null
        @{step=$Step; layout=$Layout; revision=$head; shell=$PID; driverHash=$artifact.sha256; exitCode=$proc.ExitCode} |
            ConvertTo-Json | Set-Content -LiteralPath "$out\index.json"
        if ($proc.ExitCode) { throw 'Stop and retain evidence' }
        Assert-DriverEvidence $log $proc.Id
    } finally { $stderr.Dispose() }
}
