; AsterOS-Setup.exe — installer non-portable (per-pengguna, tanpa admin).
; Memasang EXE AsterOS yang sama dengan versi portable (backend+shell
; tertanam) ke %LOCALAPPDATA%\Programs\AsterOS, shortcut Start Menu +
; Desktop, uninstaller. Data pengguna di %LOCALAPPDATA%\AsterOS dan
; TIDAK dihapus saat uninstall.
; Dibangun workflow: makensis /DSRC_EXE=... /DOUT_FILE=... asteros.nsi
Unicode True
!ifndef SRC_EXE
  !define SRC_EXE "AsterOS-Portable.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "AsterOS-Setup.exe"
!endif
!ifndef VERSION
  !define VERSION "0.1.1"
!endif

Name "AsterOS"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\AsterOS"
RequestExecutionLevel user
SetCompressor /SOLID lzma
BrandingText "AsterOS ${VERSION}"
!ifdef ICON_FILE
  !define MUI_ICON "${ICON_FILE}"
  !define MUI_UNICON "${ICON_FILE}"
!endif
!include "MUI2.nsh"
!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\AsterOS.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Jalankan AsterOS sekarang"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "Indonesian"
!insertmacro MUI_LANGUAGE "English"

Section "AsterOS" SecMain
  SetShellVarContext current
  SetOutPath "$INSTDIR"
  File "/oname=AsterOS.exe" "${SRC_EXE}"
  ; Penanda: host menyimpan data di %LOCALAPPDATA%\AsterOS (bukan samping EXE)
  FileOpen $0 "$INSTDIR\asteros-installed.txt" w
  FileWrite $0 "Terpasang via AsterOS-Setup.exe ${VERSION}. Data: %LOCALAPPDATA%\AsterOS$\r$\n"
  FileClose $0
  CreateShortcut "$DESKTOP\AsterOS.lnk" "$INSTDIR\AsterOS.exe" "" "$INSTDIR\AsterOS.exe" 0
  CreateDirectory "$SMPROGRAMS\AsterOS"
  CreateShortcut "$SMPROGRAMS\AsterOS\AsterOS.lnk" "$INSTDIR\AsterOS.exe" "" "$INSTDIR\AsterOS.exe" 0
  CreateShortcut "$SMPROGRAMS\AsterOS\Copot AsterOS.lnk" "$INSTDIR\Uninstall.exe"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "DisplayName" "AsterOS"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "Publisher" "AsterOS"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "DisplayIcon" "$INSTDIR\AsterOS.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  Delete "$DESKTOP\AsterOS.lnk"
  Delete "$SMPROGRAMS\AsterOS\AsterOS.lnk"
  Delete "$SMPROGRAMS\AsterOS\Copot AsterOS.lnk"
  RMDir "$SMPROGRAMS\AsterOS"
  Delete "$INSTDIR\AsterOS.exe"
  Delete "$INSTDIR\asteros-installed.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS"
  ; Data di %LOCALAPPDATA%\AsterOS sengaja dipertahankan.
SectionEnd
