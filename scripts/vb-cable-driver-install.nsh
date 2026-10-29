!define MUI_FINISHPAGE_TEXT_REBOOT "驱动已安装。请重启 Windows 后再启动星译，以便驱动生效。"
!define MUI_FINISHPAGE_TEXT_REBOOTNOW "立即重启"
!define MUI_FINISHPAGE_TEXT_REBOOTLATER "稍后重启"

Var XingyiVbCableUninstallNeedsReboot

!macro NSIS_HOOK_PREINSTALL
  DetailPrint "正在准备安装驱动..."
  InitPluginsDir

  File "/oname=$PLUGINSDIR\VB-CABLE.zip" "$%XINGYI_VBCABLE_ZIP%"
  File "/oname=$PLUGINSDIR\install-vb-cable-drivers.ps1" "$%XINGYI_VBCABLE_INSTALL_SCRIPT%"

  ${If} ${RunningX64}
    StrCpy $R0 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
    ${IfNot} ${FileExists} "$R0"
      StrCpy $R0 "$WINDIR\System32\WindowsPowerShell\v1.0\powershell.exe"
    ${EndIf}
  ${Else}
    StrCpy $R0 "$WINDIR\System32\WindowsPowerShell\v1.0\powershell.exe"
  ${EndIf}

  DetailPrint "正在安装缺失的驱动..."
  nsExec::ExecToLog '"$R0" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\install-vb-cable-drivers.ps1"'
  Pop $R1

  ${If} $R1 == "3010"
    DetailPrint "驱动安装后需要重启。"
    SetRebootFlag true
  ${ElseIf} $R1 != "0"
    MessageBox MB_ICONSTOP "驱动安装失败，应用文件尚未复制。错误码：$R1"
    Abort
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  DetailPrint "正在准备卸载驱动..."
  StrCpy $XingyiVbCableUninstallNeedsReboot 0
  InitPluginsDir

  File "/oname=$PLUGINSDIR\uninstall-vb-cable-drivers.ps1" "$%XINGYI_VBCABLE_UNINSTALL_SCRIPT%"

  ${If} ${RunningX64}
    StrCpy $R0 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
    ${IfNot} ${FileExists} "$R0"
      StrCpy $R0 "$WINDIR\System32\WindowsPowerShell\v1.0\powershell.exe"
    ${EndIf}
  ${Else}
    StrCpy $R0 "$WINDIR\System32\WindowsPowerShell\v1.0\powershell.exe"
  ${EndIf}

  DetailPrint "正在卸载驱动..."
  nsExec::ExecToLog '"$R0" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\uninstall-vb-cable-drivers.ps1"'
  Pop $R1

  ${If} $R1 == "3010"
    DetailPrint "驱动卸载后需要重启。"
    StrCpy $XingyiVbCableUninstallNeedsReboot 1
  ${ElseIf} $R1 != "0"
    MessageBox MB_ICONSTOP "驱动卸载失败。错误码：$R1"
    Abort
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $XingyiVbCableUninstallNeedsReboot == 1
    MessageBox MB_ICONINFORMATION "驱动已卸载。请手动重启 Windows 使更改生效。"
  ${EndIf}
!macroend
