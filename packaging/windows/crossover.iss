; Crossover — Windows installer (Inno Setup 6)
;
; Installs the daemon (crossover.exe) and the UI (crossover-ui.exe) into
; %ProgramFiles%\Crossover, creates a Start Menu shortcut that targets
; crossover-ui.exe DIRECTLY (never a console wrapper), adds the inbound
; TCP 4242 firewall rule via firewall\crossover-firewall.ps1, and shows
; the GPLv3 license text on a wizard page.
;
; Policy: NOTHING autostarts. No Run key, no Startup folder, no scheduled
; task, no service — the only [Run]/[UninstallRun] entries are the
; firewall rule add/remove and an optional post-install launch.

#define AppName "Crossover"
#define RepoRoot "..\.."
; override on the command line with /DAppVersion=x.y.z to match Cargo.toml
#ifndef AppVersion
  #define AppVersion "1.0.0"
#endif

[Setup]
AppId={{7E1A3C90-6B2D-4F5A-9E44-C8A51B7F0D31}}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Crossover (fork of Lan Mouse)
AppPublisherURL=https://github.com/Complicatons/crossover-releases
AppReadmeFile={app}\README.md
; fixed version resources on the setup exe
VersionInfoVersion={#AppVersion}
VersionInfoCopyright=GPL-3.0-or-later
; the repo LICENSE is GPLv3 — displayed on the wizard license page
LicenseFile={#RepoRoot}\LICENSE
SetupIconFile=crossover.ico
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\crossover-ui.exe
DefaultDirName={autopf}\Crossover
OutputBaseFilename=Crossover-Setup-{#AppVersion}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; x64 installer on x64 (64-bit Program Files dir), 32-bit stub is not built
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; admin so %ProgramFiles% and the firewall rule are writable
PrivilegesRequired=admin
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; offer to close a running Crossover before replacing its files
CloseApplications=yes
; per-machine app, no per-user registry settings of our own
AllowNoIcons=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &desktop icon"; \
    GroupDescription: "Additional icons:"; Flags: unchecked

[Files]
Source: "{#RepoRoot}\target\release\crossover.exe"; DestDir: "{app}"; \
    Flags: ignoreversion; DestName: "crossover.exe"
Source: "{#RepoRoot}\target\release\crossover-ui.exe"; DestDir: "{app}"; \
    Flags: ignoreversion; DestName: "crossover-ui.exe"
Source: "{#RepoRoot}\firewall\crossover-firewall.ps1"; DestDir: "{app}\firewall"; \
    Flags: ignoreversion
Source: "{#RepoRoot}\firewall\crossover.xml"; DestDir: "{app}\firewall"; \
    Flags: ignoreversion
Source: "{#RepoRoot}\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; \
    Flags: ignoreversion
Source: "{#RepoRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; Start Menu shortcut targets the UI exe directly — NOT a cmd/PowerShell
; wrapper (a console wrapper would die with its console and kill the
; spawned daemon). The UI spawns and stops the daemon itself.
Name: "{group}\{#AppName}"; Filename: "{app}\crossover-ui.exe"; \
    WorkingDir: "{app}"; IconFilename: "{app}\crossover-ui.exe"
Name: "{group}\Crossover License"; Filename: "{app}\LICENSE.txt"
Name: "{userdesktop}\{#AppName}"; Filename: "{app}\crossover-ui.exe"; \
    WorkingDir: "{app}"; IconFilename: "{app}\crossover-ui.exe"; Tasks: desktopicon

[InstallDelete]
; Replace the shortcut created by the preview's Public Desktop task.
Type: files; Name: "{commondesktop}\{#AppName}.lnk"; Tasks: desktopicon

[Run]
; firewall: inbound TCP 4242 allowed for the installed daemon binary.
; The installer is elevated, so the child inherits admin rights.
; Idempotent: the script replaces any existing "Crossover" rule.
Filename: "powershell.exe"; \
    Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\firewall\crossover-firewall.ps1"""; \
    Flags: runhidden
; optional post-install launch, checkbox off by default
Filename: "{app}\crossover-ui.exe"; \
    Description: "{cm:LaunchProgram,{#AppName}}"; \
    Flags: nowait postinstall skipifsilent unchecked

[UninstallRun]
; remove the firewall rule on uninstall
Filename: "netsh.exe"; \
    Parameters: "advfirewall firewall delete rule name=""Crossover"""; \
    Flags: runhidden; RunOnceId: "DelFirewallRule"

[UninstallDelete]
; User data in %LOCALAPPDATA%\lan-mouse is intentionally kept.
