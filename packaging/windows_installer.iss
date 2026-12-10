; Built only from a fresh, verified portable-release payload.
#ifndef PayloadDir
  #error PayloadDir must point to the verified staged archive
#endif
#ifndef AppRelease
  #error AppRelease must match the desktop version
#endif

[Setup]
AppId=CodexFreePlus.Desktop
AppName=Codex Free Plus
AppVersion={#AppRelease}
DefaultDirName={localappdata}\Programs\Codex Free Plus
DefaultGroupName=Codex Free Plus
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
DisableProgramGroupPage=yes
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
OutputBaseFilename=codex-free-plus-windows-x86_64-setup
UninstallDisplayIcon={app}\codex-free.exe
LicenseFile={#PayloadDir}\LICENSE
CloseApplications=no
RestartApplications=no
; No service, auto-start, shell permission, PATH or browser registration changes.

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[InstallDelete]
; Retire only the exact obsolete assistant binaries when upgrading.
Type: files; Name: "{app}\\codex-free-desktop-assist.exe"
Type: files; Name: "{app}\\codex-free-wgc-preview.exe"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Icons]
Name: "{autoprograms}\Codex Free Plus"; Filename: "{app}\launch_control_panel.cmd"; WorkingDir: "{app}"
Name: "{autodesktop}\Codex Free Plus"; Filename: "{app}\launch_control_panel.cmd"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\launch_control_panel.cmd"; Description: "Open Codex Free Plus"; WorkingDir: "{app}"; Flags: shellexec postinstall skipifsilent unchecked nowait
