<#
Keeps kedge's WSL distro running.

WSL shuts a distro down about 15 seconds after its last wsl.exe session ends,
even when services (like kedge and its containers) are running inside. Docker
Desktop avoids this by keeping a process attached; this does the same: one
hidden `wsl.exe ... sleep infinity`, restarted if it ends.

  kedge-keepalive.ps1           run the keep-alive (started hidden at sign-in)
  kedge-keepalive.ps1 -Ensure   start it in the background if it isn't running
  kedge-keepalive.ps1 -Stop     stop it (the distro then stops when idle)

Only one copy runs: it holds keepalive.lock open while it runs.
#>
param([switch]$Ensure, [switch]$Stop)
$here = $PSScriptRoot
$lockPath = Join-Path $here "keepalive.lock"
$distroFile = Join-Path $here "kedge-distro.txt"

function Test-Running {
    try { $f = [IO.File]::Open($lockPath, "OpenOrCreate", "ReadWrite", "None"); $f.Close(); return $false }
    catch { return $true }
}

if ($Stop) {
    Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" |
        Where-Object { $_.CommandLine -like "*kedge-keepalive.ps1*" -and $_.ProcessId -ne $PID } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    Get-CimInstance Win32_Process -Filter "Name='wsl.exe'" |
        Where-Object { $_.CommandLine -like "*KEDGE_KEEPALIVE=1*" } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    exit 0
}

if ($Ensure) {
    if (-not (Test-Running)) {
        Start-Process -FilePath "powershell.exe" -WindowStyle Hidden -ArgumentList @(
            "-NoProfile", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"")
    }
    exit 0
}

try { $lock = [IO.File]::Open($lockPath, "OpenOrCreate", "ReadWrite", "None") }
catch { exit 0 } # another copy is already keeping it alive

while (Test-Path $distroFile) { # kedge uninstalled: stop
    $distro = (Get-Content $distroFile -Raw).Trim()
    # The env var marks this process so -Stop and the uninstaller can find it.
    $p = Start-Process -FilePath "wsl.exe" -WindowStyle Hidden -PassThru -ArgumentList @(
        "-d", $distro, "--exec", "/usr/bin/env", "KEDGE_KEEPALIVE=1", "sleep", "infinity")
    $p.WaitForExit()
    # Ended: `wsl --shutdown`, Windows update, or the distro is gone. Retry
    # gently so a shutdown isn't fought every second.
    Start-Sleep -Seconds 30
}
$lock.Close()
