; The installer registers and starts the service for the user who runs it,
; and the uninstaller removes that registration. Before files change, the
; installed program stops its own service, so the installer does not find
; it running.
;
; The user can also register the service for viewers without a KVM, and remove
; the one for a KVM. The installer can run the uninstaller of the version before,
; which removes both registrations. So it remembers them first, and registers the
; same services again at the end.

; Opening the app registers the service for a KVM, even if the user removed it.
!define MUI_FINISHPAGE_RUN_NOTCHECKED

; Whether to register the service for a KVM: 1 or 0.
Var KvmService
; What to register the one for viewers without a KVM with again, or empty.
Var DirectService

; An installer without pages, which removes nothing, does not call this itself.
!define MUI_CUSTOMFUNCTION_GUIINIT RememberServices
Function RememberServices
  ; With its path: Windows would look beside this installer first.
  nsExec::ExecToStack `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$ErrorActionPreference = 'Stop'; $$user = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value; $$scheduler = New-Object -ComObject Schedule.Service; $$scheduler.Connect(); function Get-Arguments($$name) { try { $$scheduler.GetFolder('\').GetTask($$name + ' ' + $$user).Definition.Actions.Item(1).Arguments } catch [IO.FileNotFoundException] { } }; $$kvm = [int][bool](Get-Arguments 'IP-KVM OS Services'); $$direct = (Get-Arguments 'IP-KVM OS Services Direct') -replace '^--run', '--install-service'; [Console]::Write([string]$$kvm + $$direct)"`
  Pop $0
  Pop $DirectService
  ; Without an answer, an update could lose the registration.
  ${If} $0 != 0
    MessageBox MB_ICONSTOP "Windows does not say which services are registered. Nothing was changed. Start this setup again." /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
  StrCpy $KvmService $DirectService 1
  StrCpy $DirectService $DirectService "" 1
  ; A first installation registers it.
  ${IfNot} ${FileExists} "$INSTDIR\uninstall.exe"
    StrCpy $KvmService 1
  ${EndIf}
FunctionEnd

!macro NSIS_HOOK_PREINSTALL
  ${If} ${Silent}
    Call RememberServices
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ; Both stay registered, so an installation that fails after this loses none.
    nsExec::Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --stop'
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
  ${If} $KvmService == 1
    nsExec::ExecToLog '"$INSTDIR\${MAINBINARYNAME}.exe" --install-service'
    Pop $0
    ${If} $0 != 0
      DetailPrint "The service did not start. Open IP-KVM OS Services from the Start menu to try again."
    ${EndIf}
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
