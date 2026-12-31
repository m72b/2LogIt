; Additions to Tauri's Windows installer (tauri.release.conf.json, installerHooks):
; the background engine is stopped cleanly before its file is replaced or
; removed, and started again after an update; uninstalling cleans up what the
; app registered and keeps the history unless the person chooses otherwise.
; tools/release/test-install.ps1 tests this on GitHub.

!define TWO_ENGINE "2logit-engine.exe"
!define TWO_RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define TWO_HOSTS "NativeMessagingHosts\app.twologit.browser"
; Tells the uninstaller of the old version that a new one follows.
!define TWO_UPGRADE_ENV "TWOLOGIT_SETUP_UPGRADE"
; Exit codes of `--setup-stop` (crates/engine/src/setup.rs)
!define TWO_NOT_RUNNING 0
!define TWO_STOPPED 10
!define TWO_STOP_FAILED "2LogIt is still recording in the background and could not be stopped. Right-click its icon next to the clock, choose Stop tracking, then try again."

Var TwoRemembered
Var TwoOldEngine  ; the engine installed before
Var TwoOldVersion
Var TwoOldRun     ; its sign-in start entry
Var TwoWasRunning ; 1: start the engine again afterwards
Var TwoResult

; Runs before the page that may uninstall the old version.
!define MUI_CUSTOMFUNCTION_GUIINIT TwoRemember

; Stops the engine at the given paths with the helper in $PLUGINSDIR.
; Sets $TwoResult; aborts if the engine keeps running.
!macro TwoStopEngine paths
  !define TwoId ${__LINE__}
  DetailPrint "Waiting for 2LogIt to save and stop..."
  two_stop_${TwoId}:
    ClearErrors
    ExecWait '"$PLUGINSDIR\2logit-setup.exe" --setup-stop ${paths}' $TwoResult
    ${If} ${Errors}
      StrCpy $TwoResult 1
    ${EndIf}
    ${If} $TwoResult <> ${TWO_NOT_RUNNING}
    ${AndIf} $TwoResult <> ${TWO_STOPPED}
      ${If} ${Silent}
        !insertmacro WriteErrorToConsole "${TWO_STOP_FAILED}$\n"
        Abort
      ${EndIf}
      ${If} $PassiveMode <> 1
        MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${TWO_STOP_FAILED}" IDRETRY two_stop_${TwoId}
      ${EndIf}
      Abort "${TWO_STOP_FAILED}"
    ${EndIf}
  !undef TwoId
!macroend

; Removes a browser's registration of our helper, if it is ours.
!macro TwoForgetBrowser browser manifest
  ReadRegStr $TwoResult HKCU "Software\${browser}\${TWO_HOSTS}" ""
  ${If} $TwoResult == "$LOCALAPPDATA\2LogIt\browser\${manifest}"
    DeleteRegKey HKCU "Software\${browser}\${TWO_HOSTS}"
  ${EndIf}
!macroend

; Tauri's place for changing the last page; also where functions can be added.
!macro NSIS_HOOK_PREFINISHPAGE
  Function TwoRemember
    ${If} $TwoRemembered == 1
      Return
    ${EndIf}
    StrCpy $TwoRemembered 1
    StrCpy $TwoOldEngine "$INSTDIR\${TWO_ENGINE}"
    ReadRegStr $TwoOldRun HKCU "${TWO_RUN_KEY}" "${PRODUCTNAME}"
    ; A running program cannot be opened for writing. Nothing is written.
    ${If} ${FileExists} "$TwoOldEngine"
      ClearErrors
      FileOpen $TwoResult "$TwoOldEngine" a
      ${If} ${Errors}
        StrCpy $TwoWasRunning 1
      ${Else}
        FileClose $TwoResult
      ${EndIf}
    ${EndIf}
    ReadRegStr $TwoOldVersion SHCTX "${UNINSTKEY}" "DisplayVersion"
    ; With the same version, choosing "Uninstall" on the page means just that.
    ; Without pages (/P) Tauri uninstalls the same version and installs it again.
    ${If} $TwoOldVersion != ""
      ${If} $TwoOldVersion != "${VERSION}"
      ${OrIf} $PassiveMode = 1
        System::Call 'kernel32::SetEnvironmentVariableW(w "${TWO_UPGRADE_ENV}", w "1")'
      ${EndIf}
    ${EndIf}
    ClearErrors
  FunctionEnd

  ; The engine was stopped but the installation did not finish: record on.
  Function .onInstFailed
    ; A second engine ends at once, so this is safe if it was never stopped.
    ${If} $TwoWasRunning = 1
      ${If} ${FileExists} "$INSTDIR\${TWO_ENGINE}"
        nsis_tauri_utils::RunAsUser "$INSTDIR\${TWO_ENGINE}" ""
      ${ElseIf} ${FileExists} "$TwoOldEngine"
        nsis_tauri_utils::RunAsUser "$TwoOldEngine" ""
      ${EndIf}
    ${EndIf}
  FunctionEnd
!macroend

!macro NSIS_HOOK_PREINSTALL
  Call TwoRemember ; silent installations show no page
  ; Only for the uninstaller, which has run by now; not for what is started later.
  System::Call 'kernel32::SetEnvironmentVariableW(w "${TWO_UPGRADE_ENV}", p 0)'
  ; First, so that saying no to closing the window leaves the engine alone.
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  InitPluginsDir
  File "/oname=$PLUGINSDIR\2logit-setup.exe" "${TAURIDIR}\..\..\target\release-input\2logit-engine-x86_64-pc-windows-msvc.exe"
  !insertmacro TwoStopEngine '"$TwoOldEngine" "$INSTDIR\${TWO_ENGINE}"'
  ${If} $TwoResult = ${TWO_STOPPED}
    StrCpy $TwoWasRunning 1
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Uninstalling the old version first may have removed the sign-in start, and
  ; the folder may have changed.
  ${If} $TwoOldRun == '"$TwoOldEngine" --autostart'
    WriteRegStr HKCU "${TWO_RUN_KEY}" "${PRODUCTNAME}" '"$INSTDIR\${TWO_ENGINE}" --autostart'
  ${EndIf}
  ${If} $TwoWasRunning = 1
    nsis_tauri_utils::RunAsUser "$INSTDIR\${TWO_ENGINE}" ""
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ; Part of an update: keep the settings, unless the data is to be deleted.
  ReadEnvStr $TwoResult "${TWO_UPGRADE_ENV}"
  ${If} $TwoResult == 1
  ${AndIf} $DeleteAppDataCheckboxState <> 1
    StrCpy $UpdateMode 1
  ${EndIf}
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
  ${AndIf} $PassiveMode <> 1
  ${AndIfNot} ${Silent}
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "Delete your whole 2LogIt history and settings as well? This cannot be undone.$\n$\nChoose No to uninstall 2LogIt and keep them." IDYES two_delete
    StrCpy $DeleteAppDataCheckboxState 0
    two_delete:
  ${EndIf}
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  ${If} ${FileExists} "$INSTDIR\${TWO_ENGINE}"
    ; A copy, because the program cannot delete itself.
    InitPluginsDir
    CopyFiles /SILENT "$INSTDIR\${TWO_ENGINE}" "$PLUGINSDIR\2logit-setup.exe"
    !insertmacro TwoStopEngine '"$INSTDIR\${TWO_ENGINE}"'
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
  ${AndIf} $LOCALAPPDATA != ""
  ${AndIf} $APPDATA != ""
    ; Notifications, the 2logit: link, and the dashboard's own few settings
    DeleteRegKey HKCU "Software\Classes\AppUserModelId\2LogIt"
    DeleteRegKey HKCU "Software\Classes\2logit"
    DeleteRegValue HKCU "Software\2LogIt" "AutostartInitialized"
    DeleteRegValue HKCU "Software\2LogIt" "UpdateCheckDaily"
    DeleteRegValue HKCU "Software\2LogIt" "UpdateLastCheck"
    DeleteRegKey /ifempty HKCU "Software\2LogIt"
    !insertmacro TwoForgetBrowser "Google\Chrome" "native-chrome.json"
    !insertmacro TwoForgetBrowser "Microsoft\Edge" "native-chrome.json"
    !insertmacro TwoForgetBrowser "BraveSoftware\Brave-Browser" "native-chrome.json"
    !insertmacro TwoForgetBrowser "Mozilla" "native-firefox.json"
    ; The browser helper and extension: programs, no history
    RMDir /r "$LOCALAPPDATA\2LogIt\browser"
    ; Saved covers and program icons: they can be fetched again
    RMDir /r "$LOCALAPPDATA\2LogIt\pictures"
    ${If} $DeleteAppDataCheckboxState = 1
      RMDir /r "$LOCALAPPDATA\2LogIt"
      RMDir /r "$APPDATA\2LogIt"
    ${EndIf}
    RMDir "$LOCALAPPDATA\2LogIt"
  ${EndIf}
!macroend
