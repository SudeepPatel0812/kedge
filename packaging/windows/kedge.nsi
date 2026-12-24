; Windows installer for kedge (KedgeSetup.exe).
;
; Build on any OS with NSIS 3:
;   makensis -DVERSION=0.1.0 -DPAYLOAD=<dir with the windows files> -DOUTFILE=<path> kedge.nsi
; scripts/package.sh does this for you.
;
; The installer is per-user (no administrator prompt). It unpacks the payload
; to a temporary folder and runs install-windows.ps1, which sets kedge up
; inside WSL2 and adds the `kedge` command and the Start menu shortcut.

Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef PAYLOAD
  !error "Pass -DPAYLOAD=<folder with the Windows files>"
!endif
!ifndef OUTFILE
  !define OUTFILE "KedgeSetup.exe"
!endif

!define APPDIR "$LOCALAPPDATA\Programs\kedge"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\kedge"

Name "Kedge"
OutFile "${OUTFILE}"
RequestExecutionLevel user
InstallDir "${APPDIR}"
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUninstDetails show
BrandingText "kedge ${VERSION}"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Kedge"
VIAddVersionKey "FileDescription" "Kedge installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "The kedge contributors. MIT OR Apache-2.0"

!define MUI_ICON "${PAYLOAD}\kedge.ico"
!define MUI_UNICON "${PAYLOAD}\kedge.ico"
!define MUI_ABORTWARNING
!define MUI_WELCOMEPAGE_TEXT "This installs kedge, a lightweight container runtime.$\r$\n$\r$\nContainers need a Linux kernel, so kedge runs inside WSL2. If WSL or a Linux distro isn't set up yet, the installer tells you what to do and you can run it again afterwards.$\r$\n$\r$\nNo administrator rights are needed unless WSL itself has to be installed."
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "Open the Kedge dashboard"
!define MUI_FINISHPAGE_RUN_FUNCTION OpenDashboard

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${PAYLOAD}\LICENSE.txt"
Page custom DistroPage DistroPageLeave
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Var Distro
Var DistroField

; Lets people pick the WSL distro (Ubuntu by default).
!include "nsDialogs.nsh"
Function DistroPage
  !insertmacro MUI_HEADER_TEXT "WSL distro" "Choose which Linux distro runs kedge."
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateLabel} 0 0 100% 36u "kedge is installed into this WSL distro (your default distro is filled in). See your distros with: wsl -l -v. If the one named here isn't installed yet, setup installs it and asks you to run setup again when it's ready."
  Pop $0
  ${NSD_CreateLabel} 0 44u 60u 12u "Distro name:"
  Pop $0
  ${NSD_CreateText} 64u 42u 120u 14u "$Distro"
  Pop $DistroField
  nsDialogs::Show
FunctionEnd

Function DistroPageLeave
  ${NSD_GetText} $DistroField $Distro
  ${If} $Distro == ""
    MessageBox MB_ICONEXCLAMATION "Enter a distro name, for example Ubuntu."
    Abort
  ${EndIf}
FunctionEnd

; Default to the user's default WSL distro (if it isn't Docker Desktop's),
; so an existing Ubuntu-22.04 or Debian is used instead of installing another.
Function .onInit
  StrCpy $Distro "Ubuntu"
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Lxss" "DefaultDistribution"
  ${If} $0 != ""
    ReadRegStr $1 HKCU "Software\Microsoft\Windows\CurrentVersion\Lxss\$0" "DistributionName"
    StrCpy $2 $1 14
    ${If} $1 != ""
    ${AndIf} $2 != "docker-desktop"
      StrCpy $Distro $1
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "kedge" SecMain
  SectionIn RO
  ; Unpack to a temporary folder: install-windows.ps1 copies what Windows
  ; needs into ${APPDIR} itself.
  InitPluginsDir
  SetOutPath "$PLUGINSDIR\payload"
  File /r "${PAYLOAD}\*.*"

  DetailPrint "Running the kedge installer for WSL distro $Distro..."
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$PLUGINSDIR\payload\install-windows.ps1" -Distro "$Distro"'
  Pop $0
  ${If} $0 != 0
    DetailPrint "The installer stopped with code $0."
    MessageBox MB_ICONEXCLAMATION "kedge isn't installed yet.$\r$\n$\r$\nThe details list says why. Usually WSL or the $Distro distro still needs setting up; when that's done, run KedgeSetup.exe again."
    SetOutPath "$TEMP"
    Abort
  ${EndIf}

  ; Uninstaller, and an entry in Settings > Apps.
  SetOutPath "${APPDIR}"
  WriteUninstaller "${APPDIR}\Uninstall kedge.exe"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "Kedge"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "The kedge contributors"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" "${APPDIR}\kedge.ico"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "${APPDIR}"
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" '"${APPDIR}\Uninstall kedge.exe"'
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1
  SetOutPath "$TEMP"
SectionEnd

Function OpenDashboard
  ${If} ${FileExists} "${APPDIR}\kedge-desktop.exe"
    Exec '"${APPDIR}\kedge-desktop.exe"'
    Return
  ${EndIf}
  Exec 'powershell.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "${APPDIR}\open-kedge.ps1"'
FunctionEnd

Section "Uninstall"
  ; The uninstaller runs from a temporary copy, so it can remove ${APPDIR}.
  ${If} ${FileExists} "${APPDIR}\uninstall-windows.ps1"
    nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "${APPDIR}\uninstall-windows.ps1"'
    Pop $0
  ${EndIf}
  Delete "${APPDIR}\Uninstall kedge.exe"
  RMDir /r "${APPDIR}"
  DeleteRegKey HKCU "${UNINSTKEY}"
SectionEnd
