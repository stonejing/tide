; Tide desktop installer (NSIS). Build with build.ps1 next to this file,
; which passes VERSION, SOURCE (the release exe) and OUTFILE.
;
; Installs for the current user only (no administrator prompt) into
; %LOCALAPPDATA%\Programs\Tide, like OneDrive and VS Code's user setup.

Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !error "pass /DVERSION=x.y.z"
!endif
!ifndef SOURCE
  !error "pass /DSOURCE=path\to\tide-desktop.exe"
!endif
!ifndef OUTFILE
  !define OUTFILE "Tide-Setup-${VERSION}.exe"
!endif

!define EXE "tide-desktop.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Tide"
; Where Tide was last installed; kept when it is uninstalled.
!define APP_KEY "Software\Tide"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
; The app's id (nsh.json): the name of its "start at login" value.
!define APP_ID "com.stonejing.tide"

Name "Tide 同步盘"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\Tide"
InstallDirRegKey HKCU "${UNINST_KEY}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma
BrandingText "Tide ${VERSION}"

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=2052 "ProductName" "Tide"
VIAddVersionKey /LANG=2052 "FileDescription" "Tide 同步盘安装程序"
VIAddVersionKey /LANG=2052 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=2052 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=2052 "LegalCopyright" "stonejing"

!define MUI_ICON "..\assets\tide.ico"
!define MUI_UNICON "..\assets\tide.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "启动 Tide"

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"

; Installs where Tide was before: the uninstall entry has the place
; (InstallDirRegKey), APP_KEY after an uninstall. /D= on the command line wins.
Function .onInit
  ${If} $INSTDIR == "$LOCALAPPDATA\Programs\Tide"
    ReadRegStr $0 HKCU "${APP_KEY}" "InstallDir"
    ${If} $0 != ""
      StrCpy $INSTDIR $0
    ${EndIf}
  ${EndIf}
FunctionEnd

; A running Tide holds its exe open; it starts again from the finish page.
; Ending it takes a moment (it lets go of its sync roots), so wait until
; the old exe can really be deleted: written over while still held, it
; would silently stay the old version.
!macro StopTide
  nsExec::Exec 'taskkill /im ${EXE} /f'
  Pop $0
!macroend
!macro RemoveExe
  StrCpy $1 0
  ${Do}
    ClearErrors
    Delete "$INSTDIR\${EXE}"
    ${IfNot} ${FileExists} "$INSTDIR\${EXE}"
      ${Break}
    ${EndIf}
    IntOp $1 $1 + 1
    ${If} $1 > 40
      MessageBox MB_ICONSTOP "Tide 还在运行，无法替换 $INSTDIR\${EXE}。请从托盘退出 Tide 后再试。" /SD IDOK
      Abort
    ${EndIf}
    Sleep 250
  ${Loop}
!macroend

Section "Tide"
  !insertmacro StopTide
  !insertmacro RemoveExe
  SetOutPath "$INSTDIR"
  File "/oname=${EXE}" "${SOURCE}"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateShortcut "$SMPROGRAMS\Tide.lnk" "$INSTDIR\${EXE}"
  CreateShortcut "$DESKTOP\Tide.lnk" "$INSTDIR\${EXE}"

  WriteRegStr HKCU "${APP_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "Tide 同步盘"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "stonejing"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ; In KB, for Settings → Apps.
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" 26300
SectionEnd

Section "Uninstall"
  !insertmacro StopTide
  ; Versions before 0.3.1 did not keep the place.
  WriteRegStr HKCU "${APP_KEY}" "InstallDir" "$INSTDIR"
  ; Unregister the sync roots: Windows removes the placeholders, downloaded
  ; files stay. Settings in %APPDATA%\tide stay for a reinstall.
  ExecWait '"$INSTDIR\${EXE}" --uninstall'
  DeleteRegValue HKCU "${RUN_KEY}" "${APP_ID}"

  !insertmacro RemoveExe
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Tide.lnk"
  Delete "$DESKTOP\Tide.lnk"
  DeleteRegKey HKCU "${UNINST_KEY}"
SectionEnd
