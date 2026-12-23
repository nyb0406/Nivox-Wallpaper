#define AppName "Nivox Wallpaper"
#define AppVersion "0.1.10"
#define AppPublisher "Nayab"
#define AppURL "https://github.com/nyb0406/Nivox-Wallpaper"

#ifndef ReleaseDir
  #define ReleaseDir "..\target\release"
#endif

[Setup]
AppId={{A6C91D42-7E3B-4F88-9C15-2B7D4E60F813}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
PrivilegesRequired=lowest
DirExistsWarning=no
AllowNoIcons=yes
WizardStyle=modern
SetupIconFile=..\assets\brand\nivox_app.ico
UninstallDisplayIcon={app}\nivox-studio.exe
UninstallDisplayName={#AppName}
OutputDir=..\dist
OutputBaseFilename=Nivox-Wallpaper-Setup
Compression=lzma2/max
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
VersionInfoCompany={#AppPublisher}
VersionInfoDescription={#AppName} Setup
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#AppVersion}
VersionInfoVersion={#AppVersion}.0
VersionInfoCopyright=Copyright (c) 2026 Nayab

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Dirs]
Name: "{app}\wallpapers"; Flags: uninsneveruninstall

[Files]
Source: "{#ReleaseDir}\nivox-studio.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ReleaseDir}\nivox-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "README.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\default-wallpapers\sleepy-cat\*"; DestDir: "{app}\wallpapers\sleepy-cat"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\nivox-studio.exe"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\nivox-studio.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\nivox-studio.exe"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\nivox-studio.exe"; Flags: nowait; Check: RelaunchRequested

[Code]
function RelaunchRequested(): Boolean;
begin
  Result := WizardSilent() and (ExpandConstant('{param:RELAUNCHSTUDIO|0}') = '1');
end;

// Terminate only Nivox Wallpaper's own binaries (and WebView2/media child processes
// via /T) during install, upgrade, or uninstall so locked files release cleanly.
procedure StopRunningNivox();
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM nivox-studio.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM nivox-daemon.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(300);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningNivox();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningNivox();
  Result := True;
end;

procedure CleanStartupRegistration();
var
  ResultCode: Integer;
begin
  RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Nivox Wallpaper');
  RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Nivox');
  Exec(ExpandConstant('{sys}\schtasks.exe'), '/Delete /TN "\Nivox Wallpaper" /F', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    CleanStartupRegistration();
  end;
end;
