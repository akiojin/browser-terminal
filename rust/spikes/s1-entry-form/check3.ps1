# S1 check 3: Japanese arguments through the entry binary.
# ASCII-only: the Japanese string is built from code points.
$layout = Join-Path $PSScriptRoot 'layout'
$bt = Join-Path $layout 'bt-console.exe'
$units = 0x65E5, 0x672C, 0x8A9E, 0x0020, 0x30C6, 0x30B9, 0x30C8
$jp = -join ($units | ForEach-Object { [char]$_ })
$expectHex = ($units | ForEach-Object { '{0:X4}' -f $_ }) -join ' '
"PowerShell $($PSVersionTable.PSVersion); sending UTF-16 units: $expectHex"

$env:BT_SPIKE_LOG = '1'
& $bt -- stub-target $jp
$code = $LASTEXITCODE
Remove-Item Env:BT_SPIKE_LOG
"bt-console exit code: $code"

$utf8 = New-Object System.Text.UTF8Encoding $false
$stubLine  = @([IO.File]::ReadAllLines((Join-Path $layout 'stub-args.log'), $utf8) | Where-Object { $_ -match 'mode=stub-target' })[-1]
$entryLine = @([IO.File]::ReadAllLines((Join-Path $layout 'entry.log'), $utf8) | Where-Object { $_ -match 'relay-start' })[-1]
"entry.log (args bt-console received): $entryLine"
"stub-args.log (args the child received): $stubLine"
$q = [string][char]34
$m1 = $stubLine.Contains('utf16=[' + $expectHex + ']')
$m2 = $stubLine.Contains('args=[' + $q + $jp + $q + ']')
$m3 = $entryLine.Contains('| ' + $expectHex + ']')
"child utf16 matches exactly: $m1"
"child text matches exactly:  $m2"
"entry utf16 contains the sent units as one argument: $m3"
$bytes = [IO.File]::ReadAllBytes((Join-Path $layout 'stub-args.log'))
$needle = $utf8.GetBytes($jp)
$hit = $false
for ($i = 0; $i -le $bytes.Length - $needle.Length -and -not $hit; $i++) {
    $j = 0; while ($j -lt $needle.Length -and $bytes[$i + $j] -eq $needle[$j]) { $j++ }
    if ($j -eq $needle.Length) { $hit = $true }
}
"stub-args.log contains the UTF-8 bytes $(($needle | ForEach-Object { '{0:X2}' -f $_ }) -join ' '): $hit"
