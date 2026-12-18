; Billable for Windows: the installer (Inno Setup 6).
;
; Built by .github/workflows/windows.yml:
;   iscc /DAppVersion=2.12.0 /DSourceExe=..\target\x86_64-pc-windows-msvc\release\billable.exe windows\billable.iss
;
; Installs for the current user only (no admin prompt) into
; %LOCALAPPDATA%\Programs\Billable. Billable's data lives apart from the
; program, in %APPDATA%\Billable, so installing over an older version or
; uninstalling never touches it.
;
; The in-app updater runs this quietly:
;   setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /RELAUNCH=1

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceExe
  #define SourceExe "..\target\x86_64-pc-windows-msvc\release\billable.exe"
#endif

[Setup]
AppId={{2C9C17CA-F00B-4DA0-9CD9-ECEC52E21E0B}
AppName=Billable
AppVersion={#AppVersion}
AppVerName=Billable {#AppVersion}
AppPublisher=Billable
AppPublisherURL=https://bulled.ca/billable
AppSupportURL=https://github.com/bulledh-beep/Billable
AppUpdatesURL=https://github.com/bulledh-beep/Billable/releases/latest
DefaultDirName={localappdata}\Programs\Billable
DisableDirPage=yes
DefaultGroupName=Billable
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
OutputDir=..\release
OutputBaseFilename=Billable-{#AppVersion}-windows-x64-setup
SetupIconFile=billable.ico
UninstallDisplayIcon={app}\billable.exe
UninstallDisplayName=Billable
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
CloseApplications=yes
RestartApplications=no
ChangesAssociations=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "billable.exe"; Flags: ignoreversion
Source: "..\app\assets\fonts\Nunito-OFL.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Billable"; Filename: "{app}\billable.exe"
Name: "{autodesktop}\Billable"; Filename: "{app}\billable.exe"; Tasks: desktopicon

[Registry]
; billable:// links (sign-ins finishing in the browser come back this way)
Root: HKCU; Subkey: "Software\Classes\billable"; ValueType: string; ValueName: ""; ValueData: "URL:Billable"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\billable"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\billable\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\billable.exe,0"
Root: HKCU; Subkey: "Software\Classes\billable\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\billable.exe"" ""%1"""
; "Open at login", if it was on, goes with the program
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "Billable"; Flags: uninsdeletevalue dontcreatekey

[Run]
; After a normal install: offer to open Billable.
Filename: "{app}\billable.exe"; Description: "{cm:LaunchProgram,Billable}"; Flags: nowait postinstall skipifsilent
; After a quiet update from inside Billable: open the new version.
Filename: "{app}\billable.exe"; Flags: nowait; Check: Relaunch

[Code]
function Relaunch: Boolean;
begin
  Result := WizardSilent and (ExpandConstant('{param:RELAUNCH|0}') = '1');
end;
