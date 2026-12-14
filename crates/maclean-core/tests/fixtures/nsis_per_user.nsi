; SCRIPT ONLY / NOT EXECUTED by this iteration's test.
; Future work must build this with makensis, run the generated installer /S,
; prove production enumeration and selective uninstall, and record real SHA.
Unicode true
ManifestDPIAware true
Name "__TOKEN__ NSIS Product"
OutFile "__ROOT__\..\__TOKEN___nsis_setup.exe"
InstallDir "__ROOT__"
RequestExecutionLevel user
SetRegView 64

!define UNINSTALL_KEY "HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis"

Section "Install"
  SetOutPath "$INSTDIR"
  File "__PAYLOAD__"
  WriteRegStr HKCU "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis" "DisplayName" "__TOKEN__ NSIS Product"
  WriteRegStr HKCU "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis" "DisplayVersion" "1.0.0.100"
  WriteRegStr HKCU "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis" "Publisher" "__TOKEN__ Publisher"
  WriteRegStr HKCU "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteUninstaller "$INSTDIR\uninstall.exe"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\installed.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\__TOKEN___nsis"
SectionEnd
