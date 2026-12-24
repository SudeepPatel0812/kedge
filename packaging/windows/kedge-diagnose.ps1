<#
Collects what's needed to debug the kedge dashboard on Windows (WSL2).
Run:  powershell -ExecutionPolicy Bypass -File .\kedge-diagnose.ps1
It writes kedge-report.txt to your Desktop and copies it to the clipboard.
Your access token is not included in the report.
#>
param([string]$Distro = "")
$ErrorActionPreference = "Continue"
if (-not $Distro) {
    $f = Join-Path $env:LOCALAPPDATA "Programs\kedge\kedge-distro.txt"
    $Distro = if (Test-Path $f) { (Get-Content $f -Raw).Trim() } else { "Ubuntu" }
}
$report = New-Object System.Collections.Generic.List[string]
function Add([string]$title, $body) {
    $report.Add("")
    $report.Add("===== $title =====")
    $report.Add((($body | Out-String) -replace "`0", "").TrimEnd())
}

Add "distro" $Distro
Add "wsl --version" (wsl.exe --version)
Add "wsl -l -v" (wsl.exe -l -v)

# The address and token, the same way the Start menu entry gets them.
$printed = (& wsl.exe -d $Distro -e kedge open --print-url 2>&1 | Out-String) -replace "`0", ""
$m = [regex]::Match($printed, '(http://[^/\s]+)/#token=([0-9a-f]+)')
if (-not $m.Success) {
    Add "kedge open --print-url (failed)" $printed
} else {
    $base = $m.Groups[1].Value
    $tok = $m.Groups[2].Value
    Add "dashboard address" $base
    $body = Join-Path $env:TEMP "kedge-diag-body.json"
    [IO.File]::WriteAllText($body, '{"image":"kedge-diagnose-no-such-image"}')

    Add "Windows: GET /api/state" (curl.exe -s -o NUL -w "HTTP %{http_code} in %{time_total}s" -m 20 -H "X-Kedge-Token: $tok" "$base/api/state" 2>&1)
    Add "Windows: POST /api/images/remove" (curl.exe -s -i -m 30 -H "X-Kedge-Token: $tok" -H "Content-Type: application/json" --data-binary "@$body" "$base/api/images/remove" 2>&1)
    Add "Windows: GET /api/state again" (curl.exe -s -o NUL -w "HTTP %{http_code} in %{time_total}s" -m 20 -H "X-Kedge-Token: $tok" "$base/api/state" 2>&1)
}

# The same request from inside WSL, plus the dashboard service's state.
$sh = @'
set +e
echo "--- kernel / wsl.conf"; uname -r; cat /etc/wsl.conf 2>/dev/null
echo "--- networking mode"; (wslinfo --networking-mode 2>/dev/null || echo unknown)
echo "--- kedge"; ls -la /usr/bin/kedge; dpkg -s kedge 2>/dev/null | grep -i '^version'
echo "--- PID 1"; ps -o pid,comm -p 1
echo "--- ui process before"; pgrep -af "kedge ui" || echo none
T=$(cat /run/kedge/ui-token 2>/dev/null)
echo "--- WSL: POST /api/images/remove"
curl -s -i -m 30 -H "X-Kedge-Token: $T" -H "Content-Type: application/json" \
  -d '{"image":"kedge-diagnose-no-such-image"}' http://127.0.0.1:7777/api/images/remove; echo
echo "--- ui process after"; pgrep -af "kedge ui" || echo none
echo "--- service"
systemctl show kedge-ui.service -p ActiveState,SubState,Result,ExecMainPID,ExecMainCode,ExecMainStatus,NRestarts --no-pager
systemctl status kedge-ui.socket --no-pager -n 0 2>&1 | head -5
echo "--- journal"
journalctl -u kedge-ui.service -u kedge-ui.socket -n 60 --no-pager -o short-precise
echo "--- kernel log (kills, segfaults)"
dmesg 2>/dev/null | grep -iE "kedge|killed process|segfault|oom" | tail -20
'@
$shPath = Join-Path $env:TEMP "kedge-diag.sh"
[IO.File]::WriteAllText($shPath, $sh.Replace("`r`n", "`n"))
$linuxPath = ((& wsl.exe -d $Distro -e wslpath -a $shPath) | Out-String).Trim()
Add "inside WSL ($Distro)" (& wsl.exe -d $Distro -u root -e bash $linuxPath 2>&1)

$text = ($report -join "`r`n")
if ($tok) { $text = $text.Replace($tok, "<token>") }
$out = Join-Path ([Environment]::GetFolderPath("Desktop")) "kedge-report.txt"
Set-Content -Path $out -Value $text -Encoding UTF8
try { Set-Clipboard -Value $text } catch {}
Write-Host $text
Write-Host ""
Write-Host "Saved to $out and copied to the clipboard."
