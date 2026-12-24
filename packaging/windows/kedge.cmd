@echo off
rem kedge for Windows: runs kedge inside WSL2 (see install-windows.ps1).
rem   kedge <command>         any kedge command, e.g. kedge ps
rem   kedge open              open the dashboard
rem   kedge vm start|stop|status
setlocal
set /p KEDGE_DISTRO=<"%~dp0kedge-distro.txt"
if /i "%~1"=="vm" goto vm
rem WSL stops the distro (and every container) once no session is attached,
rem so make sure the keep-alive is running. keepalive.lock is held while it runs.
2>nul (>>"%~dp0keepalive.lock" echo off) && powershell -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "%~dp0kedge-keepalive.ps1" -Ensure
rem `kedge open --print-url` (used by the desktop app) goes to WSL and just
rem prints the address; WSL forwards its localhost to Windows.
if /i "%~1"=="open" if /i not "%~2"=="--print-url" (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0open-kedge.ps1" %2
    exit /b %errorlevel%
)
rem Run in the current folder (as /mnt/c/...) so relative paths work.
wsl.exe -d %KEDGE_DISTRO% -u root --cd "%CD%" -e kedge %*
exit /b %errorlevel%

:vm
if /i "%~2"=="start" (
    powershell -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "%~dp0kedge-keepalive.ps1" -Ensure
    wsl.exe -d %KEDGE_DISTRO% -u root -e true
    echo kedge's WSL distro %KEDGE_DISTRO% is running.
    exit /b 0
)
if /i "%~2"=="stop" (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0kedge-keepalive.ps1" -Stop
    wsl.exe --terminate %KEDGE_DISTRO%
    echo Stopped %KEDGE_DISTRO% and every container in it. "kedge vm start" starts it again.
    exit /b 0
)
if /i "%~2"=="status" (
    wsl.exe -l -v
    exit /b 0
)
echo usage: kedge vm start^|stop^|status 1>&2
exit /b 2
