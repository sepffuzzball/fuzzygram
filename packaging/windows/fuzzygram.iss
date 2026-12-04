; fuzzygram.iss - Inno Setup installer for Fuzzygram (Windows x64).
;
; Driven by command-line /D defines (see the CI workflow / README):
;   /DAppVersion=X.Y.Z
;   /DStageDir=C:\path\to\stage
;   /DOutputDir=C:\path\to\dist
;
; The stage dir is produced by packaging/scripts/stage-windows.sh and holds:
;   fuzzygram.exe, tdjson.dll, ntgcalls.dll, ffmpeg.exe, ffprobe.exe,
;   fuzzygram.ico, licenses/ (LICENSE-MIT, LICENSE-APACHE, ...).
;
; Single install scope (PrivilegesRequired=admin), no override, so an upgrade
; never creates a second install.
;
; NOTE: the app stores user data in %APPDATA%\Fuzzygram. The default Inno
; uninstall only removes {app}; we deliberately add no [UninstallDelete] rule
; for the user data dir so uninstalling the program preserves the user's
; session and settings.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef StageDir
  #define StageDir "stage"
#endif
#ifndef OutputDir
  #define OutputDir "dist"
#endif

[Setup]
; Single fixed AppId. The GUID is generated once and hard-coded; the double
; opening brace escapes the literal '{' so Inno emits AppId={7592F60F-...}.
AppId={{7592F60F-BB07-4E6A-BBB5-CA95988EFA22}
AppName=Fuzzygram
AppVersion={#AppVersion}
AppPublisher=Fuzzygram contributors
AppPublisherURL=https://github.com/sepffuzzball/fuzzygram
DefaultDirName={autopf}\Fuzzygram
DefaultGroupName=Fuzzygram
; One install scope - no override, so upgrades never create a second install.
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile={#StageDir}\fuzzygram.ico
UninstallDisplayIcon={app}\fuzzygram.ico
OutputBaseFilename=fuzzygram-{#AppVersion}-windows-x64-setup
OutputDir={#OutputDir}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
LicenseFile={#StageDir}\licenses\LICENSE-MIT

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
; Desktop shortcut is opt-in (unchecked by default); the Start-menu entry is
; always created.
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; Everything in the stage dir is installed into {app}, recursively.
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: recursesubdirs ignoreversion

[Icons]
Name: "{group}\Fuzzygram"; Filename: "{app}\fuzzygram.exe"; IconFilename: "{app}\fuzzygram.ico"
Name: "{autodesktop}\Fuzzygram"; Filename: "{app}\fuzzygram.exe"; IconFilename: "{app}\fuzzygram.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\fuzzygram.exe"; Description: "{cm:LaunchProgram,Fuzzygram}"; Flags: nowait postinstall skipifsilent

; No [UninstallDelete] entry for %APPDATA%\Fuzzygram: uninstalling keeps the
; user's data dir.
