# Only invoked in a fresh session of the disposable observer. No path or
# PowerShell expression is accepted from the API client.
param(
    [ValidatePattern('\A[a-f0-9]{40}\z')][string]$Revision,
    [ValidatePattern('\A[a-f0-9]{32}\z')][string]$Tag,
    [ValidatePattern('\A[a-f0-9]{32}\z')][string]$Attempt,
    [switch]$Stderr,
    [ValidatePattern('\A(index|ancestry|(seat|area)-(console|job|inside)-(update|kill|tree)|both-(2\+3|4b|5-output|5-blocked)-paired)\z')]
    [string]$Record
)
$ErrorActionPreference = 'Stop'
$base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) "BT291\external-$Revision"
if ($Attempt) { $base = "$base-retry-$Attempt" }
$file = switch ($Record) {
    'index' { 'index.jsonl' }
    'ancestry' { 'ancestry.json' }
    default { "$Record.log" }
}
if ($Stderr) {
    if ($Record -in 'index','ancestry') { throw 'Select a driver record' }
    $file += '.err'
}
$path = Join-Path $base $file
foreach ($p in $base,$path) {
    if ((Get-Item -LiteralPath $p).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Link' }
}
$records = @(
    if ($Stderr) {
        # No captured text, paths, command arguments, headers or error messages.
        $counts = [ordered]@{timeout=0; access=0; assertion=0; panic=0; build=0; driver=0; other=0}
        foreach ($line in [IO.File]::ReadLines($path)) {
            switch -Regex ($line) {
                'timed out|timeout|time limit' { $counts.timeout++; break }
                'access is denied|permission denied|os error 5\b' { $counts.access++; break }
                'assertion .*failed' { $counts.assertion++; break }
                'panicked at' { $counts.panic++; break }
                'could not compile|^error\[E\d+\]' { $counts.build++; break }
                '^error: test failed|process didn.t exit successfully|external sample failed' { $counts.driver++; break }
                default { $counts.other++ }
            }
        }
        [ordered]@{event='stderr'; cell=$Record; attempt=($Attempt ? $Attempt : 'batch'); counts=$counts}
    } elseif ($Record -eq 'ancestry') {
        Get-Content -Raw -LiteralPath $path | ConvertFrom-Json | ForEach-Object {
            $_ | Select-Object name,pid,parent,created,ambient,console
        }
    } else {
        foreach ($line in [IO.File]::ReadLines($path)) {
            if ($Record -eq 'index') {
                $line | ConvertFrom-Json | Select-Object cell,attempt,context,revision,shell,driverHash,driver,started,finished,exitCode,run,status,failure
            } elseif ($line -match '\b(BT291(?:_DRIVER|_RESTORE|_TRACE|_ROUTE_START|_ROUTE|_AWAY|_JOB|_REQUEST|_RESTART|_SAVE|_SEAT|_CYCLE|_MEASURE|_MISSING|_CONTROL)?) (\{.*\})$') {
                [ordered]@{event=$Matches[1]; data=($Matches[2] | ConvertFrom-Json)}
            }
        }
    }
)
if (!$records.Count) { throw 'No observations' }
# Limit line width for ConPTY. The envelope never contains the command echo.
$json = ConvertTo-Json -InputObject $records -Compress -Depth 40 -WarningAction Stop
$buf = [IO.MemoryStream]::new()
$zip = [IO.Compression.GZipStream]::new($buf, [IO.Compression.CompressionMode]::Compress, $true)
$zip.Write([Text.Encoding]::UTF8.GetBytes($json))
$zip.Dispose()
$payload = [Convert]::ToBase64String($buf.ToArray())
$buf.Dispose()
[Console]::WriteLine("BEGIN$Tag")
for ($i=0; $i -lt $payload.Length; $i+=56) {
    [Console]::WriteLine($payload.Substring($i,[math]::Min(56,$payload.Length-$i)))
}
[Console]::WriteLine("END$Tag")
