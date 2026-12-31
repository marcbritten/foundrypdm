; Inno Setup installer for FoundryPDM Server (Windows x64)
; Build via: powershell -ExecutionPolicy Bypass -File packaging/windows/build-installer.ps1
#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif
#ifndef StageDir
  #define StageDir "..\..\dist\windows-stage"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

[Setup]
AppId={{8D6B5E2A-4D7E-4B18-9F86-3C0D9F5B22A1}
AppName=FoundryPDM
AppVersion={#MyAppVersion}
AppPublisher=FoundryPDM contributors
AppPublisherURL=https://github.com/ocpistol-bec/foundrypdm
DefaultDirName={autopf}\FoundryPDM
DefaultGroupName=FoundryPDM
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
OutputDir={#OutputDir}
OutputBaseFilename=foundrypdm-setup-{#MyAppVersion}-windows-x64
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
UninstallDisplayName=FoundryPDM Server

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\Open FoundryPDM Portal"; Filename: "http://127.0.0.1:8080/"
Name: "{group}\FoundryPDM Data Folder"; Filename: "{commonappdata}\FoundryPDM"
Name: "{group}\FoundryPDM Logs"; Filename: "{commonappdata}\FoundryPDM\logs"
Name: "{group}\Uninstall FoundryPDM"; Filename: "{uninstallexe}"

[Run]
Filename: "powershell.exe"; \
  Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\scripts\setup-foundrypdm.ps1"" -AppDir ""{app}"""; \
  StatusMsg: "Configuring FoundryPDM service and data folders..."; \
  Flags: runhidden waituntilterminated

[UninstallRun]
Filename: "powershell.exe"; \
  Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\scripts\uninstall-service.ps1"""; \
  Flags: runhidden waituntilterminated; RunOnceId: "StopFoundryPDM"

[Code]
// Existing configuration, secrets, vault blobs, and backups live under %ProgramData%\FoundryPDM
// and are intentionally left untouched on both upgrades and uninstalls.
