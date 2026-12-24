; The installer, compiled by scripts\package.ps1, which passes Version, Source and Output.
; Updates (src\update.rs) download it too and only take the program out of it (/UNPACK=).

; Updates change the version of this entry, so src\update.rs contains the same ID.
#define Id "B4B0D0C6-52D3-4E5B-9A7E-6F1C2D83A915"

[Setup]
AppId={{{#Id}}
AppName=interlace
AppVersion={#Version}
AppVerName=interlace {#Version}
AppPublisher=Vicente Danzmann
AppPublisherURL=https://github.com/iVcente/interlace
DefaultDirName={localappdata}\interlace\app
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
UninstallDisplayIcon={app}\interlace.exe
UninstallDisplayName=interlace
; Every installed window holds this mutex, so setup asks to close them first.
AppMutex=interlace-window
CloseApplications=no
WizardStyle=modern
SetupIconFile={#SourcePath}\..\assets\icon.ico
Compression=lzma2/max
SolidCompression=yes
OutputDir={#Output}
OutputBaseFilename=interlace-{#Version}-setup

[Messages]
ConfirmUninstall=Do you want to remove %1?%n%nThis deletes the program and its settings. Your media files are not touched.

[Files]
Source: "{#Source}\interlace.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Source}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Source}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\interlace"; Filename: "{app}\interlace.exe"

[Run]
Filename: "{app}\interlace.exe"; Description: "Open interlace"; Flags: nowait postinstall skipifsilent

; Everything is listed by name, so a wrong folder can never take other files with it.
[UninstallDelete]
Type: filesandordirs; Name: "{app}\previous"
Type: filesandordirs; Name: "{app}\download"
Type: files; Name: "{app}\opened"
Type: files; Name: "{app}\update.lock"
Type: files; Name: "{app}\interlace.exe"
Type: dirifempty; Name: "{app}"
Type: dirifempty; Name: "{app}\.."
Type: files; Name: "{userappdata}\interlace\data\app.ron"
Type: dirifempty; Name: "{userappdata}\interlace\data"
Type: dirifempty; Name: "{userappdata}\interlace"

[Code]
{ With /UNPACK=<folder>, only puts the program there and installs nothing. The running }
{ interlace replaces itself, because it can bring the old version back. }
function InitializeSetup(): Boolean;
var
  Folder: String;
begin
  Folder := ExpandConstant('{param:UNPACK}');
  Result := Folder = '';
  if not Result then
  begin
    ExtractTemporaryFile('interlace.exe');
    if not CopyFile(ExpandConstant('{tmp}\interlace.exe'), AddBackslash(Folder) + 'interlace.exe', False) then
      Log('Could not copy the program to ' + Folder + '.');
  end;
end;
