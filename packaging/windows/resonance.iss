; Branded Inno Setup 6 installer for Resonance (Windows x86_64)
; Supports both desktop deployment modes:
;   - /DMode=all-in-one  (default: resonance.exe + resonance-cli.exe)
;   - /DMode=gui         (remote desktop client: resonance.exe only, local DAC support)
;
; Build example (from repo root):
;   iscc /DMode=all-in-one /DAppVersion=0.1.0 /DAppNumericVersion=0.1.0.0 ^
;        /DBinDir=..\..\target\x86_64-pc-windows-msvc\release ^
;        /DOutputDir=..\..\release-out ^
;        /DOutputBaseFilename=resonance-v0.1.0-windows-x86_64-setup ^
;        packaging\windows\resonance.iss

#ifndef Mode
  #define Mode "all-in-one"
#endif
#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef AppNumericVersion
  #define AppNumericVersion "0.1.0.0"
#endif
#ifndef BinDir
  #define BinDir "..\..\target\x86_64-pc-windows-msvc\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\release-out"
#endif

#if Mode == "gui"
  #define AppIdGuid "{{C94A91E2-8B17-4D0A-A394-1F4D872C6E21}"
  #define AppName "Resonance Remote Client"
  #define InstallDirName "Resonance Remote Client"
  #define ShortcutName "Resonance Remote Client"
  #define ShortcutComment "Audiophile remote desktop client for Resonance Server"
  #ifndef OutputBaseFilename
    #define OutputBaseFilename "resonance-gui-v" + AppVersion + "-windows-x86_64-setup"
  #endif
#else
  #define AppIdGuid "{{7E8B63E4-69C4-4F6B-9B78-5C5A34C64E10}"
  #define AppName "Resonance"
  #define InstallDirName "Resonance"
  #define ShortcutName "Resonance"
  #define ShortcutComment "Audiophile bit-perfect music player, streamer-aware server, and library manager"
  #ifndef OutputBaseFilename
    #define OutputBaseFilename "resonance-v" + AppVersion + "-windows-x86_64-setup"
  #endif
#endif

#define AppPublisher "Matej Ľach & contributors"
#define AppURL "https://resonance-player.org"
#define AppRepoURL "https://github.com/MatejLach/resonance"

[Setup]
AppId={#AppIdGuid}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppRepoURL}/issues
AppUpdatesURL={#AppRepoURL}/releases
AppCopyright=Copyright (C) {#AppPublisher} — GNU AGPL-3.0-or-later
VersionInfoVersion={#AppNumericVersion}
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#AppVersion}
VersionInfoCompany={#AppPublisher}
VersionInfoDescription={#ShortcutComment}
DefaultDirName={autopf}\{#InstallDirName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableWelcomePage=no
LicenseFile=..\..\LICENSE
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
SetupIconFile=resonance.ico
UninstallDisplayIcon={app}\resonance.exe
UninstallDisplayName={#AppName}
WizardStyle=modern
WizardImageFile=wizard-sidebar-100.bmp,wizard-sidebar-150.bmp,wizard-sidebar-200.bmp
WizardSmallImageFile=wizard-small-100.bmp,wizard-small-150.bmp,wizard-small-200.bmp
WizardImageStretch=yes
WizardResizable=no
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
CloseApplications=yes
RestartApplications=no
ChangesEnvironment=yes
Compression=lzma2/max
SolidCompression=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
#if Mode == "all-in-one"
Name: "addtopath"; Description: "Add Resonance to PATH (enables resonance and resonance-cli in terminals)"; GroupDescription: "System integration:"
#else
Name: "addtopath"; Description: "Add Resonance Remote Client to PATH"; GroupDescription: "System integration:"; Flags: unchecked
#endif

[Files]
Source: "{#BinDir}\resonance.exe"; DestDir: "{app}"; Flags: ignoreversion
#if Mode == "all-in-one"
Source: "{#BinDir}\resonance-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
#endif
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#ShortcutName}"; Filename: "{app}\resonance.exe"; WorkingDir: "{app}"; IconFilename: "{app}\resonance.exe"; Comment: "{#ShortcutComment}"
Name: "{autodesktop}\{#ShortcutName}"; Filename: "{app}\resonance.exe"; WorkingDir: "{app}"; IconFilename: "{app}\resonance.exe"; Comment: "{#ShortcutComment}"; Tasks: desktopicon

[Run]
Filename: "{app}\resonance.exe"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure GetPathRegLocation(var RootKey: Integer; var SubKey: string);
begin
  if IsAdminInstallMode then
  begin
    RootKey := HKEY_LOCAL_MACHINE;
    SubKey := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  end
  else
  begin
    RootKey := HKEY_CURRENT_USER;
    SubKey := 'Environment';
  end;
end;

function NormalizeDir(const S: string): string;
begin
  Result := Lowercase(RemoveBackslashUnlessRoot(Trim(S)));
end;

procedure AddDirToPath(const DirPath: string);
var
  RootKey: Integer;
  SubKey, CurrentPath, NormalizedTarget, Entry, Remaining, NewPath: string;
  SepPos: Integer;
  AlreadyPresent: Boolean;
begin
  GetPathRegLocation(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', CurrentPath) then
    CurrentPath := '';

  NormalizedTarget := NormalizeDir(DirPath);
  Remaining := CurrentPath;
  AlreadyPresent := False;

  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    if NormalizeDir(Entry) = NormalizedTarget then
    begin
      AlreadyPresent := True;
      Break;
    end;
  end;

  if not AlreadyPresent then
  begin
    NewPath := Trim(CurrentPath);
    if (NewPath <> '') and (NewPath[Length(NewPath)] <> ';') then
      NewPath := NewPath + ';';
    NewPath := NewPath + RemoveBackslashUnlessRoot(DirPath);
    RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPath);
  end;
end;

procedure RemoveDirFromPath(const DirPath: string);
var
  RootKey: Integer;
  SubKey, CurrentPath, NormalizedTarget, Entry, Remaining, NewPath: string;
  SepPos: Integer;
  Changed: Boolean;
begin
  GetPathRegLocation(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', CurrentPath) then
    Exit;

  NormalizedTarget := NormalizeDir(DirPath);
  Remaining := CurrentPath;
  NewPath := '';
  Changed := False;

  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    if Trim(Entry) = '' then
      Continue;

    if NormalizeDir(Entry) = NormalizedTarget then
    begin
      Changed := True;
      Continue;
    end;

    if NewPath <> '' then
      NewPath := NewPath + ';';
    NewPath := NewPath + Entry;
  end;

  if Changed then
    RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPath);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddDirToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveDirFromPath(ExpandConstant('{app}'));
end;
