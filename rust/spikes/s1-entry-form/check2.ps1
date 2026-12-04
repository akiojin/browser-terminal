# S1 check 2 from PowerShell. Pass -Tag to name the evidence files.
param([string]$Tag = 'ps')
$bt = Join-Path $PSScriptRoot 'layout\bt-console.exe'
$ch = Join-Path $PSScriptRoot 'child.cmd'
$ev = Join-Path $PSScriptRoot 'evidence'
New-Item -ItemType Directory -Force $ev | Out-Null
"PowerShell $($PSVersionTable.PSVersion)"

"[$Tag a] stdout and stderr, not redirected:"
& $bt -- $ch plain
"[$Tag b] LASTEXITCODE=$LASTEXITCODE"

"[$Tag a2] stdout and stderr captured separately by the caller:"
& $bt -- $ch plain 1> "$ev\c2-$Tag-stdout.txt" 2> "$ev\c2-$Tag-stderr.txt"
"[$Tag b2] LASTEXITCODE=$LASTEXITCODE"

"[$Tag c] piped stdin:"
"piped-text-from-$Tag" | & $bt -- $ch stdin
"[$Tag c] LASTEXITCODE=$LASTEXITCODE"

"[$Tag d] stdout redirected to a file by the caller:"
& $bt -- $ch plain > "$ev\c2-$Tag-redirect.txt"
"[$Tag d] LASTEXITCODE=$LASTEXITCODE"
