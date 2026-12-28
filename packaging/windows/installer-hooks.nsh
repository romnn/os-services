; The installer registers and starts the service for the user who runs it,
; and the uninstaller removes that registration. Before files change, the
; installed program stops its own service, so the installer does not find
; it running.
;
; The user registers the service for viewers without a KVM. The installer can
; run the uninstaller of the version before, which removes that registration
; too. So it remembers it first, and registers the service again at the end.

; What to register that service with again, or empty.
Var DirectService

; An installer without pages, which removes nothing, does not call this itself.
!define MUI_CUSTOMFUNCTION_GUIINIT RememberDirectService
Function RememberDirectService
  ; With its path: Windows would look beside this installer first.
  nsExec::ExecToStack `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$ErrorActionPreference = 'Stop'; $$name = 'IP-KVM OS Services Direct ' + [Security.Principal.WindowsIdentity]::GetCurrent().User.Value; $$scheduler = New-Object -ComObject Schedule.Service; $$scheduler.Connect(); $$arguments = ''; try { $$arguments = $$scheduler.GetFolder('\').GetTask($$name).Definition.Actions.Item(1).Arguments } catch [IO.FileNotFoundException] { }; [Console]::Write(($$arguments -replace '^--run', '--install-service'))"`
  Pop $0
  Pop $DirectService
  ; Without an answer, an update could lose the registration.
  ${If} $0 != 0
    MessageBox MB_ICONSTOP "Windows does not say whether the service for viewers without a KVM is registered. Nothing was changed. Start this setup again." /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
FunctionEnd

!macro NSIS_HOOK_PREINSTALL
  ${If} ${Silent}
    Call RememberDirectService
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    nsExec::Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --uninstall-service'
    Pop $0
    nsExec::Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --stop --serve'
    Pop $0
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Whom Windows names as the publisher in its settings. The publisher in
  ; tauri.conf.json stays JetKVM: the setup keeps the program's folder under that
  ; name, and has to find the one of JetKVM's own setup to uninstall it first.
  WriteRegStr SHCTX "${UNINSTKEY}" "Publisher" "romnn"
  nsExec::ExecToLog '"$INSTDIR\${MAINBINARYNAME}.exe" --install-service'
  Pop $0
  ${If} $0 != 0
    DetailPrint "The service did not start. Open IP-KVM OS Services from the Start menu to try again."
  ${EndIf}
  ${If} $DirectService != ""
    nsExec::ExecToLog '"$INSTDIR\${MAINBINARYNAME}.exe" $DirectService'
    Pop $0
    ${If} $0 != 0
      DetailPrint "The service for viewers without a KVM did not start. Register it again with $DirectService."
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::ExecToLog '"$INSTDIR\${MAINBINARYNAME}.exe" --uninstall-service --serve'
  Pop $0
  ${If} $0 != 0
    DetailPrint "The service for viewers without a KVM was not removed. Delete the IP-KVM OS Services Direct task in Task Scheduler."
  ${EndIf}
  nsExec::ExecToLog '"$INSTDIR\${MAINBINARYNAME}.exe" --uninstall-service'
  Pop $0
  ${If} $0 != 0
    DetailPrint "The service registration was not removed. Delete the IP-KVM OS Services task in Task Scheduler."
  ${EndIf}
!macroend
