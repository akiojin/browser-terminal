@echo off
rem S1 check 2 from cmd.exe. Paths are relative to this script (ASCII-only file).
setlocal
set "BT=%~dp0layout\bt-console.exe"
set "CH=%~dp0child.cmd"
set "EV=%~dp0evidence"
if not exist "%EV%" mkdir "%EV%"

echo [cmd a] stdout and stderr, not redirected:
"%BT%" -- "%CH%" plain
echo [cmd b] ERRORLEVEL=%ERRORLEVEL%

echo [cmd a2] stdout and stderr captured separately by the caller:
"%BT%" -- "%CH%" plain 1>"%EV%\c2-cmd-stdout.txt" 2>"%EV%\c2-cmd-stderr.txt"
echo [cmd b2] ERRORLEVEL=%ERRORLEVEL%

echo [cmd c] piped stdin:
echo piped-text-from-cmd| "%BT%" -- "%CH%" stdin
echo [cmd c] ERRORLEVEL=%ERRORLEVEL%

echo [cmd d] stdout redirected to a file by the caller:
"%BT%" -- "%CH%" plain > "%EV%\c2-cmd-redirect.txt"
echo [cmd d] ERRORLEVEL=%ERRORLEVEL%
endlocal
