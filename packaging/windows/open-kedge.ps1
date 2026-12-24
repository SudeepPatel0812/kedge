# Opens the kedge dashboard in its own window (the Start menu shortcut runs this).
# Keep the WSL distro (and the containers in it) running once this exits.
& (Join-Path $PSScriptRoot "kedge-keepalive.ps1") -Ensure
# The native desktop app, when installed (KedgeSetup.exe built by CI).
$desktop = Join-Path $PSScriptRoot "kedge-desktop.exe"
if ((Test-Path $desktop) -and -not ($args -contains "--browser")) { Start-Process $desktop; exit 0 }
$distro = (Get-Content (Join-Path $PSScriptRoot "kedge-distro.txt") -Raw).Trim()
$url = (& wsl.exe -d $distro -e kedge open --print-url 2>&1 | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or $url -notmatch '^http') {
    Add-Type -AssemblyName PresentationFramework
    [System.Windows.MessageBox]::Show("Kedge couldn't open its dashboard:`n`n$url", "Kedge") | Out-Null
    exit 1
}
# Edge ships with Windows; --app gives a standalone window like a desktop app.
$edge = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe",
          "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($edge) { Start-Process $edge @("--app=$url", "--window-size=800,600") } else { Start-Process $url }
