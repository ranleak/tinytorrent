; TinyTorrent installer.
;
; Compiled on the build machine (Linux or Windows) by build.py:
;
;   makensis -DAPP_VERSION=1.0.0 -DSTAGE_DIR=<abs path> -DOUTFILE=<abs path> \
;            [-DICON_FILE=<abs path to .ico>] installer/tinytorrent.nsi
;
; Design notes
; ------------
; * Per-user install in %LOCALAPPDATA%\Programs: no UAC prompt, no admin
;   rights, and the "uninstall" entry lands in the per-user Programs list.
; * LZMA solid compression with the unicode stub: the payload is ~1000 small
;   files of Python, which solid LZMA squeezes hardest.
; * Only MUI2, nsDialogs and the built-in LZMA decoder are used, so the
;   installer needs no plugin DLLs beyond what makensis already bundles.

Unicode true
SetCompressor /SOLID lzma
SetCompressorDictSize 32
SetDatablockOptimize on

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.0.0"
!endif
!ifndef STAGE_DIR
  !error "STAGE_DIR must be defined (path to the staged application)"
!endif
!ifndef OUTFILE
  !define OUTFILE "TinyTorrent-Setup.exe"
!endif

!define APP_NAME        "TinyTorrent"
!define APP_PUBLISHER   "TinyTorrent"
!define APP_URL         "https://github.com/ranleak/tinytorrent"
!define APP_EXE         "tinytorrent.exe"
!define UNINST_KEY      "Software\Microsoft\Windows\CurrentVersion\Uninstall\TinyTorrent"
!define REG_APP_PATH    "Software\TinyTorrent"
!define SETTINGS_DIR    "$APPDATA\TinyTorrent"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "${REG_APP_PATH}" "InstallDir"
RequestExecutionLevel user
BrandingText "${APP_NAME} ${APP_VERSION}"
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName"     "${APP_NAME}"
VIAddVersionKey /LANG=1033 "ProductVersion"  "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "FileDescription" "${APP_NAME} installer"
VIAddVersionKey /LANG=1033 "FileVersion"     "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright"  "MIT licensed"
VIAddVersionKey /LANG=1033 "CompanyName"     "${APP_PUBLISHER}"

!ifdef ICON_FILE
  !if /FileExists "${ICON_FILE}"
    Icon "${ICON_FILE}"
    UninstallIcon "${ICON_FILE}"
  !endif
!endif

; ------------------------------------------------------------------ interface

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${APP_NAME}"
!define MUI_FINISHPAGE_LINK "Project page"
!define MUI_FINISHPAGE_LINK_LOCATION "${APP_URL}"
!define MUI_WELCOMEPAGE_TITLE "Install ${APP_NAME} ${APP_VERSION}"
!define MUI_WELCOMEPAGE_TEXT "TinyTorrent is a small, fast BitTorrent client: a Rust download engine driving a light Python interface, with its own private runtime so nothing has to be installed beforehand.$\r$\n$\r$\nIt installs for the current user only, so no administrator password is needed.$\r$\n$\r$\n$_CLICK"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "English"

; ------------------------------------------------------------------- sections

Section "!${APP_NAME} (required)" SEC_CORE
  SectionIn RO
  SetOutPath "$INSTDIR"
  SetOverwrite on

  ; The whole staged tree: launcher, engine DLL, app\ and the private python\.
  File /r "${STAGE_DIR}\*.*"

  WriteRegStr HKCU "${REG_APP_PATH}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${REG_APP_PATH}" "Version" "${APP_VERSION}"

  ; Programs and Features entry (per-user, so HKCU + no InstallLocation admin).
  WriteRegStr   HKCU "${UNINST_KEY}" "DisplayName"     "${APP_NAME}"
  WriteRegStr   HKCU "${UNINST_KEY}" "DisplayVersion"  "${APP_VERSION}"
  WriteRegStr   HKCU "${UNINST_KEY}" "DisplayIcon"     "$INSTDIR\${APP_EXE}"
  WriteRegStr   HKCU "${UNINST_KEY}" "Publisher"       "${APP_PUBLISHER}"
  WriteRegStr   HKCU "${UNINST_KEY}" "URLInfoAbout"    "${APP_URL}"
  WriteRegStr   HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr   HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr   HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Start Menu shortcut" SEC_STARTMENU
  CreateDirectory "$SMPROGRAMS"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortcut "$SMPROGRAMS\Uninstall ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe"
SectionEnd

Section "Desktop shortcut" SEC_DESKTOP
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

Section /o "Add a .torrent file association" SEC_ASSOC
  ; Opt-in only: associations are a user choice, never a side effect.
  WriteRegStr HKCU "Software\Classes\.torrent" "" "TinyTorrent.torrent"
  WriteRegStr HKCU "Software\Classes\TinyTorrent.torrent" "" "BitTorrent metadata file"
  WriteRegStr HKCU "Software\Classes\TinyTorrent.torrent\DefaultIcon" "" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "Software\Classes\TinyTorrent.torrent\shell\open\command" "" '"$INSTDIR\${APP_EXE}" "%1"'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_CORE} "The program itself: launcher, Rust engine, interface and a private Python runtime (~40 MB after install)."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_STARTMENU} "Add TinyTorrent to the Start Menu."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_DESKTOP} "Put a TinyTorrent shortcut on the desktop."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_ASSOC} "Open .torrent files with TinyTorrent. You can change this later in Windows Settings."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; --------------------------------------------------------------- uninstaller

Function un.onInit
  ; Offer to keep or remove settings; silent uninstalls keep them.
  ${IfNot} ${Silent}
    MessageBox MB_YESNO|MB_ICONQUESTION \
      "Also remove TinyTorrent's settings and resume data?$\r$\n$\r$\nThat folder is:$\r$\n${SETTINGS_DIR}$\r$\n$\r$\nYour downloaded files are never touched." \
      /SD IDNO IDYES keep_settings IDNO drop_settings
    keep_settings:
      StrCpy $0 "1"
      Goto done_settings
    drop_settings:
      StrCpy $0 "0"
    done_settings:
  ${Else}
    StrCpy $0 "1"
  ${EndIf}
FunctionEnd

Section "Uninstall"
  ; A running GUI holds the runtime open; close it first.
  nsExec::Exec 'taskkill /IM ${APP_EXE} /F'
  pop $1

  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\Uninstall ${APP_NAME}.lnk"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  ; Remove the association only if it still points at this installation.
  ReadRegStr $2 HKCU "Software\Classes\TinyTorrent.torrent\shell\open\command" ""
  ${If} $2 != ""
    DeleteRegKey HKCU "Software\Classes\TinyTorrent.torrent"
    DeleteRegValue HKCU "Software\Classes\.torrent" ""
    System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  ${EndIf}

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${REG_APP_PATH}"

  ; RMDir /r on the install dir handles the ~1000 runtime files; the uninstaller
  ; cannot delete itself, so it is removed by the copy in $TEMP.
  RMDir /r "$INSTDIR"

  ${If} $0 == "0"
    RMDir /r "${SETTINGS_DIR}"
  ${EndIf}
SectionEnd
