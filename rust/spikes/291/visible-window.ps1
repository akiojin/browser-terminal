# H07/H08 only. The ordinary desktop supplies an identity and a visible
# console; it must not supply a checkout, user settings or build caches.
function Assert-WindowScope($Session, $Active, $OwnerMatches, $Elevated) {
    if ($Session -ne 2 -or $Active -ne 2 -or
        !$OwnerMatches -or $Elevated) { throw 'Need the non-elevated owner of visible desktop 2 for H07/H08' }
}

function Get-WindowLauncher {
    if (!('Bt291.Desktop' -as [type])) {
        Add-Type -Namespace Bt291 -Name Desktop -MemberDefinition '
            [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
            [DllImport("user32.dll")] public static extern IntPtr GetShellWindow();
            [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);
        '
    }
    $chain = @(Get-ExternalChain)
    [uint32]$shell = 0
    $thread = [Bt291.Desktop]::GetWindowThreadProcessId([Bt291.Desktop]::GetShellWindow(), [ref]$shell)
    if (!$thread -or !$shell -or $chain.Count -ne 2 -or $chain[-1].pid -ne $shell) {
        throw 'Start a new external pwsh directly from the desktop Explorer'
    }
    $me = [Security.Principal.WindowsIdentity]::GetCurrent()
    $explorer = Get-CimInstance Win32_Process -Filter "ProcessId=$shell"
    $owner = Invoke-CimMethod -InputObject $explorer -MethodName GetOwnerSid
    $session = (Get-Process -Id $PID).SessionId
    $active = [Bt291.Desktop]::WTSGetActiveConsoleSessionId()
    Assert-WindowScope $session $active ($owner.ReturnValue -eq 0 -and $owner.Sid -eq $me.User.Value) ($me.Groups.Value -contains 'S-1-5-32-544')
    $job = Get-ShellJob
    if ($job.in_job -isnot [bool] -or $job.in_job -or $null -ne $job.limit_flags -or
        [Bt291.ShellJob]::GetConsoleWindow() -eq [IntPtr]::Zero) { throw 'Need console outside all Jobs' }
    [ordered]@{role='desktop-owner'; sid=$me.User.Value; session=$session; activeConsole=$active
        shell=$PID; explorer=$shell; explorerCreated=$chain[-1].created; ambient=$job; console=$true}
}

function Assert-WindowRoot([string]$Base) {
    if ($Base -notmatch '\AE:\\BT291-window\\[0-9a-f]{32}\z') { throw 'Need a dedicated window checkout' }
    foreach ($dir in @('E:\BT291-window', $Base, "$Base\src", "$Base\src\.git", "$Base\src\rust",
                       "$Base\src\rust\spikes", "$Base\src\rust\spikes\291", "$Base\cargo",
                       "$Base\cargo\bin", "$Base\rustup", "$Base\node")) {
        $item = Get-Item -LiteralPath $dir -Force -ErrorAction Stop
        if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Expected a standalone directory, not a link'
        }
    }
    $sid = [Security.Principal.SecurityIdentifier]
    $owner = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $acl = Get-Acl -LiteralPath $Base
    if ($acl.GetOwner($sid).Value -ne $owner) { throw 'Wrong owner of private storage' }
    foreach ($rule in $acl.GetAccessRules($true, $true, $sid)) {
        if ($rule.AccessControlType -eq 'Allow' -and
            $rule.IdentityReference.Value -notin $owner,'S-1-5-18','S-1-5-32-544','S-1-3-0') {
            throw 'Storage is shared'
        }
    }
}

function Assert-WindowProcesses($Ready, $Driver, $Launcher, $Base) {
    $current = Get-WindowLauncher
    if ($current.explorer -ne $Launcher.explorer -or $current.explorerCreated -ne $Launcher.explorerCreated -or
        $Ready.close_now -ne $false -or $Driver.HasExited) { throw 'Window is no longer eligible' }
    $parent = $PID
    foreach ($id in $Driver.Id, $Ready.entry, $Ready.host.pid) {
        $p = Get-CimInstance Win32_Process -Filter "ProcessId=$([uint32]$id)"
        if (!$p -or $p.SessionId -ne 2 -or $p.ParentProcessId -ne $parent -or
            (Invoke-CimMethod -InputObject $p -MethodName GetOwnerSid).Sid -ne $Launcher.sid) {
            throw 'Window owner, session or parent mismatch'
        }
        $parent = $p.ProcessId
    }
    if ($p.ExecutablePath -notlike "$Base\temp\bt 更新 e2e-$($Driver.Id)-*\install\slots\*\browser-terminal.exe") {
        throw 'Wrong window image'
    }
}

function Initialize-WindowStorage($Base) {
    Assert-WindowRoot $Base
    if (Get-ChildItem Env: | Where-Object Name -Match '^(BT(_|291_)|GIT_|RUSTC_|RUSTFLAGS|CARGO_(BUILD_|TARGET_|PROFILE_|CONFIG))') {
        throw 'Use a fresh shell without build or Git overrides'
    }
    # One private standalone clone per attempt. Never reuse or remove an old directory.
    foreach ($name in 'home','temp','roaming','local','build') {
        $null = New-Item -ItemType Directory -Path "$Base\$name" -ErrorAction Stop
    }
    $env:HOME = $env:USERPROFILE = "$Base\home"
    $env:HOMEDRIVE = 'E:'
    $env:HOMEPATH = $env:HOME.Substring(2)
    $env:APPDATA = "$Base\roaming"
    $env:LOCALAPPDATA = "$Base\local"
    $env:TMP = $env:TEMP = "$Base\temp"
    $env:CARGO_HOME = "$Base\cargo"
    $env:RUSTUP_HOME = "$Base\rustup"
    $env:PATH = "$Base\node;$Base\cargo\bin;$env:ProgramFiles\Git\cmd;$env:SystemRoot\System32;$env:SystemRoot"
    $env:GIT_CONFIG_GLOBAL = "$Base\home\.gitconfig"
    $env:CARGO_NET_OFFLINE = 'true'
    foreach ($tool in 'cargo.exe','rustc.exe','node.exe') {
        $dir = if ($tool -eq 'node.exe') { "$Base\node" } else { "$Base\cargo\bin" }
        if ((Get-Command $tool -CommandType Application | Select-Object -First 1).Source -ne "$dir\$tool") {
            throw 'Need private toolchain'
        }
    }
}
