# Removes kedge's Windows command and shortcut, and the kedge package inside WSL.
# Images and containers in WSL (/var/lib/kedge) are kept.
$ErrorActionPreference = "Continue"
$dest = Join-Path $env:LOCALAPPDATA "Programs\kedge"
$distroFile = Join-Path $dest "kedge-distro.txt"
# Stop the keep-alive first: it holds files in $dest open.
$keepalive = Join-Path $dest "kedge-keepalive.ps1"
if (Test-Path $keepalive) { & $keepalive -Stop }
Remove-Item -Force (Join-Path ([Environment]::GetFolderPath("Startup")) "Kedge (keep running).lnk") -ErrorAction SilentlyContinue
if (Test-Path $distroFile) {
    $distro = (Get-Content $distroFile -Raw).Trim()
    wsl.exe -d $distro -u root -e apt-get remove -y kedge | Out-Null
}
Remove-Item -Force (Join-Path ([Environment]::GetFolderPath("Programs")) "Kedge.lnk") -ErrorAction SilentlyContinue
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
[Environment]::SetEnvironmentVariable("Path", (($userPath -split ";") | Where-Object { $_ -and $_ -ne $dest }) -join ";", "User")
Remove-Item -Recurse -Force $dest -ErrorAction SilentlyContinue
Write-Host "kedge removed from Windows."
