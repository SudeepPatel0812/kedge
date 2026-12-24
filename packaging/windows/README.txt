kedge for Windows
==================

kedge runs Linux containers, so on Windows it lives inside WSL2, the same
approach Docker Desktop uses.

Install
  1. If you don't have WSL yet: open PowerShell as administrator, run
     `wsl --install`, restart, and finish creating your Ubuntu user.
  2. Run KedgeSetup.exe, or, in this folder:
       powershell -ExecutionPolicy Bypass -File .\install-windows.ps1

Use
  - Start menu > Kedge opens the dashboard in its own window.
  - In a new terminal: kedge run --rm alpine echo hello
                       kedge compose up -f docker-compose.yml
  - Paths: commands run in your current folder, so relative paths like
    -v .\data:/data work. Absolute paths use WSL form: /mnt/c/Users/...

Keeping it running
  WSL stops a distro about 15 seconds after its last window closes, which
  would stop your containers. A hidden helper keeps it running, started at
  sign-in ("Kedge (keep running)" in shell:startup) and whenever you use
  kedge. "kedge vm stop" stops the distro and frees its memory;
  "kedge vm start" starts it again.

Troubleshooting
  powershell -ExecutionPolicy Bypass -File "%LOCALAPPDATA%\Programs\kedge\kedge-diagnose.ps1"
  writes kedge-report.txt to your Desktop.

Remove
  Settings > Apps > Kedge > Uninstall (if you used KedgeSetup.exe), or
  powershell -ExecutionPolicy Bypass -File "%LOCALAPPDATA%\Programs\kedge\uninstall-windows.ps1"
