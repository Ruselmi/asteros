; AsterOS-Setup.exe all-in-one: SATU installer Windows berisi semua.
; Isi: AsterOS.exe (host Tauri + backend Rust + shell tertanam) +
; asteros-payload.zip (linux-minimal, Tinydroid 0.11.1 Apache,
; alpine-android ramping Droiduin, ArtCraft office; sudah terkompresi,
; mode store) yang diekstrak saat install ke $INSTDIR\payload.
; Per-pengguna tanpa admin. Data pengguna %LOCALAPPDATA%\AsterOS
; tidak dihapus saat uninstall.
; makensis /DSRC_EXE=... /DPAYLOAD_ZIP=... /DOUT_FILE=... asteros-allinone.nsi
Unicode True
!ifndef SRC_EXE
  !define SRC_EXE "AsterOS-Portable.exe"
!endif
!ifndef PAYLOAD_ZIP
  !define PAYLOAD_ZIP "asteros-payload.zip"
!endif
!ifndef NODE_EXE
  !define NODE_EXE "node.exe"
!endif
!ifndef NODE_LICENSE
  !define NODE_LICENSE "LICENSE-node.txt"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "AsterOS-Setup.exe"
!endif
!ifndef VERSION
  !define VERSION "0.1.3"
!endif

Name "AsterOS"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\AsterOS"
RequestExecutionLevel user
; Payload sudah terkompresi: jangan kompres ulang (cepat + ukuran jujur).
SetCompressor /SOLID lzma
SetCompressorDictSize 64
BrandingText "AsterOS ${VERSION} all-in-one"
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

Section "AsterOS all-in-one" SecMain
  SetShellVarContext current
  SetOutPath "$INSTDIR"
  File "/oname=AsterOS.exe" "${SRC_EXE}"
  ; Node.js resmi terbundel: terminal Linux asli jalan tanpa
  ; pengguna install Node manual (bug v0.1.2 di laptop asli).
  CreateDirectory "$INSTDIR\node"
  SetOutPath "$INSTDIR\node"
  File "/oname=node.exe" "${NODE_EXE}"
  File "/oname=LICENSE-node.txt" "${NODE_LICENSE}"
  SetOutPath "$INSTDIR"
  SetCompress off
  File "/oname=asteros-payload.zip" "${PAYLOAD_ZIP}"
  SetCompress auto
  FileOpen $0 "$INSTDIR\asteros-installed.txt" w
  FileWrite $0 "Terpasang via AsterOS-Setup.exe ${VERSION} all-in-one. Data: %LOCALAPPDATA%\AsterOS$\r$\n"
  FileClose $0
  ; Ekstrak payload saat install (zip store -> folder payload).
  DetailPrint "Mengekstrak payload lengkap AsterOS..."
  CreateDirectory "$INSTDIR\payload"
  nsExec::ExecToLog '"$SYSDIR\tar.exe" -xf "$INSTDIR\asteros-payload.zip" -C "$INSTDIR\payload"'
  Pop $1
  DetailPrint "Ekstrak payload selesai (kode $1)"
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
  RMDir /r "$INSTDIR\payload"
  RMDir /r "$INSTDIR\node"
  Delete "$INSTDIR\asteros-payload.zip"
  Delete "$INSTDIR\AsterOS.exe"
  Delete "$INSTDIR\asteros-installed.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AsterOS"
  ; Data di %LOCALAPPDATA%\AsterOS sengaja dipertahankan.
SectionEnd
