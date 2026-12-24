kedge for macOS
================

kedge runs Linux containers, so on a Mac it lives in a small Linux VM, the
same approach Docker Desktop uses. The VM uses Lima and Apple's
Virtualization framework. Apple Silicon and Intel Macs are both supported;
on Apple Silicon kedge is compiled inside the VM the first time.

Install
  Kedge.app (from the .dmg): drag it to Applications and open it; the
  first time it runs this setup in Terminal. Or run it yourself:
  ./install-macos.sh            (installs Lima with Homebrew if needed)

Use
  - Open "Kedge" from Spotlight or ~/Applications for the dashboard.
  - In a terminal: kedge run --rm -p 8080:80 nginx:alpine
                   kedge compose up -f docker-compose.yml
  - Your home folder is shared with the VM at the same path, so
    -v ~/site:/usr/share/nginx/html works. Published ports appear on
    localhost on your Mac.
  - kedge vm stop / kedge vm start to free or reclaim the VM's memory.

Remove
  ./uninstall-macos.sh          (then drag Kedge.app to the Trash)
