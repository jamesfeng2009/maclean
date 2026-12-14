; SCRIPT ONLY / NOT EXECUTED by this iteration's test.
; A future real Inno matrix must compile with ISCC, install silently, verify
; production enumeration and selective uninstall, and emit its own SHA/evidence.
[Setup]
AppId=__TOKEN___inno
AppName=__TOKEN__ Inno Product
AppVersion=1.0.0.100
AppPublisher=__TOKEN__ Publisher
DefaultDirName=__ROOT__
DefaultGroupName=__TOKEN__ Inno
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
OutputDir=__ROOT__\..
OutputBaseFilename=__TOKEN___inno_setup
Compression=none
Uninstallable=yes
CreateUninstallRegKey=yes

[Files]
Source: "__PAYLOAD__"; DestDir: "{app}"; DestName: "installed.txt"; Flags: external
