; Inno Setup script for Tabula (Windows x86_64)
; Build via scripts/package-windows.ps1 or:
;   iscc /DMyAppVersion=0.1.0 packaging/windows/tabula.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif

[Setup]
AppId={{8F9B3C2E-4A71-4D8C-9E2B-7B1E4C5A6D90}
AppName=Tabula
AppVersion={#MyAppVersion}
AppPublisher=Tabula Developers
AppPublisherURL=https://github.com/tyha2404/tabula
AppSupportURL=https://github.com/tyha2404/tabula/issues
DefaultDirName={autopf}\Tabula
DefaultGroupName=Tabula
AllowNoIcons=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=tabula-{#MyAppVersion}-windows-x86_64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add Tabula to PATH"; GroupDescription: "Additional tasks:"

[Files]
Source: "..\..\target\release\tabula.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Tabula"; Filename: "{app}\tabula.exe"
Name: "{group}\{cm:UninstallProgram,Tabula}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Tabula"; Filename: "{app}\tabula.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}"; Tasks: addtopath; Check: NeedsAddPath(ExpandConstant('{app}'))

[Run]
Filename: "{app}\tabula.exe"; Description: "{cm:LaunchProgram,Tabula}"; Flags: nowait postinstall skipifsilent

[Code]
function NeedsAddPath(Param: string): boolean;
var
  OrigPath: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, 'Environment', 'Path', OrigPath) then
  begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + Uppercase(Param) + ';', ';' + Uppercase(OrigPath) + ';') = 0;
end;
