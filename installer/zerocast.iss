#define MyAppName "ZeroCast"
#define MyAppVersion "0.6.1"
#define MyAppPublisher "ZeroCast"
#define MyAppExeName "zerocast.exe"

[Setup]
AppId={{8E9A2F63-3D4A-4B61-9B9A-6E1F40B2D901}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=commandline
OutputDir=..\dist
OutputBaseFilename=ZeroCast-Setup-{#MyAppVersion}-x64
SetupIconFile=..\assets\zerocast.ico
WizardImageFile=..\assets\installer-wizard.bmp
WizardSmallImageFile=..\assets\installer-small.bmp
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon} (ZeroCast)"; GroupDescription: "{cm:AdditionalIcons}"
Name: "install_obs"; Description: "Install OBS Studio 64-bit Source Plugin (zerocast-obs.dll)"; GroupDescription: "Plugins & Network:"
Name: "firewall_rules"; Description: "Add Windows Firewall rules (UDP 27800, 27801, 5353)"; GroupDescription: "Plugins & Network:"
Name: "autostart_daemon"; Description: "Start ZeroCast Server Daemon automatically at Windows logon"; GroupDescription: "Background Service:"; Flags: unchecked

[InstallDelete]
Type: files; Name: "{commonappdata}\obs-studio\plugins\zerocast-obs\bin\64bit\zerocast_obs.dll"

[Files]
Source: "..\target\release\zerocast.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\zerocast-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\zerocast_obs.dll"; DestDir: "{app}\obs-plugin"; DestName: "zerocast-obs.dll"; Flags: ignoreversion
Source: "..\crates\zerocast-obs\data\locale\en-US.ini"; DestDir: "{app}\obs-plugin\data\locale"; Flags: ignoreversion
Source: "..\target\release\zerocast_obs.dll"; DestDir: "{commonappdata}\obs-studio\plugins\zerocast-obs\bin\64bit"; DestName: "zerocast-obs.dll"; Tasks: install_obs; Flags: ignoreversion
Source: "..\crates\zerocast-obs\data\locale\en-US.ini"; DestDir: "{commonappdata}\obs-studio\plugins\zerocast-obs\data\locale"; Tasks: install_obs; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\scripts\install-obs-plugin.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\ZeroCast Server Daemon"; Filename: "{app}\zerocast-daemon.exe"; Parameters: "--user-daemon"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "ZeroCastDaemon"; Flags: deletevalue uninsdeletevalue

[Run]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""ZeroCast QUIC/UDP"""; Tasks: firewall_rules; Flags: runhidden waituntilterminated
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""ZeroCast QUIC/UDP"" dir=in action=allow protocol=UDP localport=27800-27801"; Tasks: firewall_rules; Flags: runhidden waituntilterminated
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""ZeroCast mDNS"""; Tasks: firewall_rules; Flags: runhidden waituntilterminated
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""ZeroCast mDNS"" dir=in action=allow protocol=UDP localport=5353"; Tasks: firewall_rules; Flags: runhidden waituntilterminated
Filename: "{sys}\schtasks.exe"; Parameters: "/Create /TN ""ZeroCastServerAutoStart"" /SC ONLOGON /TR ""\""{app}\zerocast-daemon.exe\"" --user-daemon"" /RL LIMITED /F"; Tasks: autostart_daemon; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\zerocast-daemon.exe"; Parameters: "--uninstall-service"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallZeroCastService"
Filename: "{sys}\schtasks.exe"; Parameters: "/Delete /TN ""ZeroCastServerAutoStart"" /F"; Flags: runhidden waituntilterminated; RunOnceId: "DelZeroCastAutoStartTask"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM zerocast.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillZeroCastApp"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM zerocast-daemon.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillZeroCastDaemon"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""ZeroCast QUIC/UDP"""; Flags: runhidden waituntilterminated; RunOnceId: "DelZeroCastFwUdp"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""ZeroCast mDNS"""; Flags: runhidden waituntilterminated; RunOnceId: "DelZeroCastFwMdns"
