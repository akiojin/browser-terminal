@echo off
rem S1 check 2 child: stdout + stderr, optional stdin echo, exit code 42.
echo child-stdout-line
echo child-stderr-line 1>&2
if "%~1"=="stdin" (
  set /p LINE=
)
if "%~1"=="stdin" echo child-stdin-echo:%LINE%
exit /b 42
