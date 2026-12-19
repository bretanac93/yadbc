; The Windows installer: iscc /DVersion=1.0.0 /DSource=<folder with the exes> yadbc.iss
; It installs for the current user, no admin prompt, unless they choose all users.

#ifndef Version
  #error Pass the version: /DVersion=1.2.3
#endif
#ifndef Source
  #define Source "..\..\target\release"
#endif

[Setup]
; The AppId ties upgrades and the uninstaller together: never change it.
AppId={{A0BA3264-BA7F-47A6-AE96-2BFEDC4C773C}
AppName=yadbc
AppVersion={#Version}
AppPublisher=Cesar Bretana
AppPublisherURL=https://cesarbretana.com/yadbc/
AppSupportURL=https://github.com/bretanac93/yadbc/issues
DefaultDirName={autopf}\yadbc
DefaultGroupName=yadbc
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\..\LICENSE
SetupIconFile=yadbc.ico
UninstallDisplayIcon={app}\yadbc.exe
OutputDir=..\..
OutputBaseFilename=yadbc-windows-x86_64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; Upgrading over a running yadbc would leave the old exe in place.
CloseApplications=yes

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#Source}\yadbc.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Source}\yadbc-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\NOTICE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\crates\app\assets\icons\LICENSE-LUCIDE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\yadbc"; Filename: "{app}\yadbc.exe"
Name: "{autodesktop}\yadbc"; Filename: "{app}\yadbc.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\yadbc.exe"; Description: "{cm:LaunchProgram,yadbc}"; Flags: nowait postinstall skipifsilent
; The app updates itself by running this silently with /RELAUNCH=1: start the new version.
Filename: "{app}\yadbc.exe"; Flags: nowait skipifnotsilent; Check: Relaunch

[Code]
function Relaunch: Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH|0}') = '1';
end;
