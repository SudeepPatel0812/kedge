<#
Installs kedge on Windows.

Containers need a Linux kernel, so, like Docker Desktop, kedge runs inside
WSL2. This installs kedge into a WSL distro (your default one, or Ubuntu) and gives
Windows a `kedge` command and a "Kedge" Start menu shortcut that opens the
dashboard in its own window.

Run it from this folder:
    powershell -ExecutionPolicy Bypass -File .\install-windows.ps1
    powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -Distro Debian
(Without -Distro it uses your default WSL distro, or installs Ubuntu.)
#>
param([string]$Distro = "")
$ErrorActionPreference = "Stop"

# Without -Distro: the default WSL distro (unless it's Docker Desktop's), else Ubuntu.
if (-not $Distro) {
    $Distro = "Ubuntu"
    $lxss = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Lxss"
    $default = (Get-ItemProperty -Path $lxss -Name DefaultDistribution -ErrorAction SilentlyContinue).DefaultDistribution
    if ($default) {
        $name = (Get-ItemProperty -Path "$lxss\$default" -Name DistributionName -ErrorAction SilentlyContinue).DistributionName
        if ($name -and $name -notlike "docker-desktop*") { $Distro = $name }
    }
}
Write-Host "Using WSL distro: $Distro"
$here = $PSScriptRoot

function Invoke-Wsl {
    param([string[]]$Command, [switch]$Root, [switch]$AllowFail)
    $wslArgs = @("-d", $Distro)
    if ($Root) { $wslArgs += @("-u", "root") }
    $wslArgs += "-e"
    $wslArgs += $Command
    $out = & wsl.exe @wslArgs
    if (-not $AllowFail -and $LASTEXITCODE -ne 0) { throw "This failed inside WSL: $($Command -join ' ')" }
    return $out
}

if (-not (Get-Command wsl.exe -ErrorAction SilentlyContinue)) {
    throw "WSL isn't installed. Open PowerShell as administrator, run 'wsl --install', restart Windows, then run this installer again."
}

# wsl.exe prints UTF-16; strip the NULs before comparing names.
$distros = ((wsl.exe -l -q | Out-String) -replace "`0", "") -split "`r?`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ }
if ($distros -notcontains $Distro) {
    # Its first run asks for a Linux username, so it needs a window of its own:
    # this script may be running without a console (from KedgeSetup.exe).
    Write-Host "Installing $Distro in WSL. A window opens to create your Linux user."
    Start-Process -FilePath "wsl.exe" -ArgumentList @("--install", "-d", $Distro)
    throw "Finish setting up $Distro in the window that opened (create your Linux user), then run this installer again."
}
$list = (wsl.exe -l -v | Out-String) -replace "`0", ""
if ($list -match "(?m)^\*?\s*$([regex]::Escape($Distro))\s+\S+\s+1\s*$") {
    throw "$Distro uses WSL 1, which can't run containers. Run 'wsl --set-version $Distro 2', then run this installer again."
}

$linuxDir = (Invoke-Wsl -Command @("wslpath", "-a", $here) | Out-String).Trim()

Write-Host "Checking that systemd is on in $Distro..."
Invoke-Wsl -Root -AllowFail -Command @("bash", "$linuxDir/vm-install.sh", "enable-systemd") | Out-Null
if ($LASTEXITCODE -eq 3) {
    Write-Host "Restarting $Distro to turn on systemd..."
    wsl.exe --terminate $Distro | Out-Null
    Start-Sleep -Seconds 3
}

Write-Host "Installing kedge inside $Distro..."
$user = (Invoke-Wsl -Command @("whoami") | Out-String).Trim()
Invoke-Wsl -Root -Command @("env", "KEDGE_USER=$user", "bash", "$linuxDir/vm-install.sh")

# Windows side: command, launcher, Start menu shortcut.
$dest = Join-Path $env:LOCALAPPDATA "Programs\kedge"
New-Item -ItemType Directory -Force -Path $dest | Out-Null
foreach ($f in @("kedge.cmd", "open-kedge.ps1", "kedge.ico", "uninstall-windows.ps1", "kedge-diagnose.ps1", "kedge-keepalive.ps1")) {
    Copy-Item -Force (Join-Path $here $f) $dest
}
# The native desktop app, when this package includes it (KedgeSetup.exe built by CI).
$desktop = Join-Path $here "kedge-desktop.exe"
$hasDesktop = Test-Path $desktop
if ($hasDesktop) { Copy-Item -Force $desktop $dest }
Set-Content -Path (Join-Path $dest "kedge-distro.txt") -Value $Distro -NoNewline

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (($userPath -split ";") -notcontains $dest) {
    [Environment]::SetEnvironmentVariable("Path", ($userPath.TrimEnd(";") + ";" + $dest), "User")
}

$shell = New-Object -ComObject WScript.Shell
$lnk = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath("Programs")) "Kedge.lnk"))
if ($hasDesktop) {
    $lnk.TargetPath = "$dest\kedge-desktop.exe"
} else {
    $lnk.TargetPath = "powershell.exe"
    $lnk.Arguments = "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$dest\open-kedge.ps1`""
}
$lnk.IconLocation = "$dest\kedge.ico"
$lnk.Description = "Run and manage containers"
$lnk.Save()

# WSL stops a distro once no session is attached, which would stop every
# container. Like Docker Desktop, keep it running from sign-in. To opt out,
# delete "Kedge (keep running)" from shell:startup; `kedge vm stop` stops it.
$startup = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath("Startup")) "Kedge (keep running).lnk"))
$startup.TargetPath = "powershell.exe"
$startup.Arguments = "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$dest\kedge-keepalive.ps1`""
$startup.WindowStyle = 7
$startup.IconLocation = "$dest\kedge.ico"
$startup.Description = "Keeps kedge's WSL distro and containers running"
$startup.Save()
& (Join-Path $dest "kedge-keepalive.ps1") -Ensure

Write-Host ""
Write-Host "kedge is installed."
Write-Host "  - Open 'Kedge' from the Start menu to see the dashboard."
Write-Host "  - In a new terminal: kedge run --rm alpine echo hello"
