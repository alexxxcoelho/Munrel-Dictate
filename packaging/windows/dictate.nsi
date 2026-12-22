; SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
;
; NSIS installer for Munrel Dictate (Windows).
;
; Built by scripts/package-windows.ps1, which stages the files and passes:
;   /DVERSION=<x.y.z>  /DSTAGE_DIR=<staged tree>  /DOUTFILE=<setup.exe path>
;
; Per-user install: no administrator prompt, no UAC, files under %LOCALAPPDATA%.
; Silent self-update: `/S /R` (silent, then start the app again).
; The uninstaller removes the program and asks before deleting user data.

Unicode true
SetCompressor /SOLID lzma
SetCompressorDictSize 32

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

!ifndef VERSION
    !define VERSION "0.0.0"
!endif
!ifndef STAGE_DIR
    !error "STAGE_DIR must be defined (pass /DSTAGE_DIR=...)"
!endif
!ifndef OUTFILE
    !define OUTFILE "Munrel-Dictate-${VERSION}-setup.exe"
!endif

!define APP_NAME "Munrel Dictate"
!define APP_ID "ch.munrel.dictate"
!define PUBLISHER "Munrel"
!define HOMEPAGE "https://munrel.com"
!define EXE "munrel-dictate.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "Software\Munrel\Dictate" "InstallDir"

; Per-user install: never elevate.
RequestExecutionLevel user

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "CompanyName" "${PUBLISHER}"
VIAddVersionKey "FileDescription" "${APP_NAME} installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "Copyright (C) 2026 Munrel. AGPL-3.0-only."

!define MUI_ABORTWARNING
; Pass /DICON_FILE=<path to .ico> from the packaging script. The .ico is
; committed (packaging/windows/installer.ico, generated from
; assets/munrel-dictate.icns). Without it the installer uses the NSIS default.
!ifdef ICON_FILE
    !define MUI_ICON "${ICON_FILE}"
    !define MUI_UNICON "${ICON_FILE}"
!endif

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${STAGE_DIR}\licenses\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "French"

; ---------------------------------------------------------------------------
; Sections
; ---------------------------------------------------------------------------
Section "Munrel Dictate (required)" SecMain
    SectionIn RO
    SetOutPath "$INSTDIR"
    SetOverwrite on

    File "${STAGE_DIR}\${EXE}"
    ; Swaps the app for a downloaded update (runs this installer with /S /R).
    File "${STAGE_DIR}\munrel-update-helper.exe"

    ; The Silero voice-activity detector (speech models are installed from
    ; the catalogue at first launch).
    SetOutPath "$INSTDIR\models"
    File /r "${STAGE_DIR}\models\*.*"

    ; Licence texts, including the generated third-party notices.
    SetOutPath "$INSTDIR\licenses"
    File /r "${STAGE_DIR}\licenses\*.*"

    SetOutPath "$INSTDIR"
    File "${STAGE_DIR}\THIRD_PARTY_LICENSES.txt"

    ; Registry: Add/Remove Programs entries, per user.
    WriteRegStr HKCU "Software\Munrel\Dictate" "InstallDir" "$INSTDIR"
    WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
    WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${PUBLISHER}"
    WriteRegStr HKCU "${UNINST_KEY}" "URLInfoAbout" "${HOMEPAGE}"
    WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE}"
    WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
    WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
    WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1

    ; Register custom URL protocol (munrel-dictate://) for account return
    ; links and OAuth PKCE callbacks.
    WriteRegStr HKCU "Software\Classes\munrel-dictate" "" "URL:Munrel Dictate Protocol"
    WriteRegStr HKCU "Software\Classes\munrel-dictate" "URL Protocol" ""
    WriteRegStr HKCU "Software\Classes\munrel-dictate\DefaultIcon" "" "$INSTDIR\${EXE},0"
    WriteRegStr HKCU "Software\Classes\munrel-dictate\shell\open\command" "" '"$INSTDIR\${EXE}" "%1"'

    ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
    IntFmt $0 "0x%08X" $0
    WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"

    WriteUninstaller "$INSTDIR\uninstall.exe"
SectionEnd

Section "Scribe runtime (local text cleanup)" SecScribe
    ; Always installed (read-only section): Scribe's cleanup runs on it, and a
    ; release always stages it (package-windows.ps1 fails without it).
    SectionIn RO
    SetOutPath "$INSTDIR\scribe-runtime"
    File /nonfatal /r "${STAGE_DIR}\scribe-runtime\*.*"
SectionEnd

Section "Start Menu shortcut" SecShortcut
    CreateDirectory "$SMPROGRAMS\${APP_NAME}"
    CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0
    CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe"
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
    !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} "The application (speech models are installed at first launch)."
    !insertmacro MUI_DESCRIPTION_TEXT ${SecScribe} "Local runtime (llama.cpp) used by Scribe to clean up dictated text."
    !insertmacro MUI_DESCRIPTION_TEXT ${SecShortcut} "Add Munrel Dictate to the Start Menu."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; ---------------------------------------------------------------------------
; Uninstall
; ---------------------------------------------------------------------------
Section "Uninstall"
    Delete "$INSTDIR\${EXE}"
    Delete "$INSTDIR\munrel-update-helper.exe"
    Delete "$INSTDIR\uninstall.exe"

    RMDir /r "$INSTDIR\models"
    RMDir /r "$INSTDIR\licenses"
    RMDir /r "$INSTDIR\scribe-runtime"
    RMDir "$INSTDIR"

    Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
    Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
    RMDir "$SMPROGRAMS\${APP_NAME}"

    DeleteRegKey HKCU "${UNINST_KEY}"
    DeleteRegKey HKCU "Software\Classes\munrel-dictate"
    DeleteRegKey HKCU "Software\Munrel\Dictate"
    DeleteRegKey /ifempty HKCU "Software\Munrel"

    ; User data is NOT deleted silently: history is the user's.
    MessageBox MB_YESNO|MB_ICONQUESTION \
        "Also delete your Munrel Dictate settings and dictation history?$\r$\n$\r$\nThis removes $PROFILE\.munrel-dictate and cannot be undone." \
        /SD IDNO IDNO keep_data
        RMDir /r "$PROFILE\.munrel-dictate"
    keep_data:
SectionEnd

; ---------------------------------------------------------------------------
Function .onInit
    ; Refuse a second instance while an install is running.
    !insertmacro MUI_LANGDLL_DISPLAY
    ; Self-update: the app quits right after starting this installer; give it
    ; time to exit before its executable is overwritten.
    ${GetParameters} $0
    ClearErrors
    ${GetOptions} $0 "/R" $1
    ${IfNot} ${Errors}
        Sleep 3000
    ${EndIf}
FunctionEnd

; Self-update (the app runs this installer with `/S /R`): once installed,
; start the app again. A manual install never relaunches by itself.
Function .onInstSuccess
    ${GetParameters} $0
    ClearErrors
    ${GetOptions} $0 "/R" $1
    ${IfNot} ${Errors}
        Exec '"$INSTDIR\${EXE}"'
    ${EndIf}
FunctionEnd

Function un.onInit
    !insertmacro MUI_UNGETLANGUAGE
FunctionEnd
