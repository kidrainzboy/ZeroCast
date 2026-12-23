#define MyAppName "ZeroCast"
#define MyAppVersion "0.6.2"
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
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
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
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\zerocast-daemon.exe"; Parameters: "--uninstall-service"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallZeroCastService"
Filename: "{sys}\schtasks.exe"; Parameters: "/Delete /TN ""ZeroCastServerAutoStart"" /F"; Flags: runhidden waituntilterminated; RunOnceId: "DelZeroCastAutoStartTask"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM zerocast.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillZeroCastApp"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM zerocast-daemon.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillZeroCastDaemon"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""ZeroCast QUIC/UDP"""; Flags: runhidden waituntilterminated; RunOnceId: "DelZeroCastFwUdp"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""ZeroCast mDNS"""; Flags: runhidden waituntilterminated; RunOnceId: "DelZeroCastFwMdns"

[Code]
function EscapeXml(const Input: String): String;
begin
  Result := Input;
  StringChangeEx(Result, '&', '&amp;', True);
  StringChangeEx(Result, '<', '&lt;', True);
  StringChangeEx(Result, '>', '&gt;', True);
  StringChangeEx(Result, '"', '&quot;', True);
  StringChangeEx(Result, '''', '&apos;', True);
end;

procedure WriteUtf16LeBomFile(const Path: String; const Text: String);
var
  Bytes: AnsiString;
  I, Code: Integer;
begin
  SetLength(Bytes, 2 + Length(Text) * 2);
  Bytes[1] := Chr($FF);
  Bytes[2] := Chr($FE);
  for I := 1 to Length(Text) do
  begin
    Code := Ord(Text[I]);
    Bytes[1 + I * 2] := Chr(Code and $FF);
    Bytes[2 + I * 2] := Chr((Code shr 8) and $FF);
  end;
  SaveStringToFile(Path, Bytes, False);
end;

function BuildAutostartTaskXml(const DaemonExe: String): String;
var
  EscapedExe: String;
begin
  EscapedExe := EscapeXml(DaemonExe);
  Result :=
    '<?xml version="1.0" encoding="UTF-16"?>' + #13#10 +
    '<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">' + #13#10 +
    '  <RegistrationInfo>' + #13#10 +
    '    <Description>Start ZeroCast Server daemon automatically at Windows logon.</Description>' + #13#10 +
    '  </RegistrationInfo>' + #13#10 +
    '  <Triggers>' + #13#10 +
    '    <LogonTrigger>' + #13#10 +
    '      <Enabled>true</Enabled>' + #13#10 +
    '    </LogonTrigger>' + #13#10 +
    '  </Triggers>' + #13#10 +
    '  <Principals>' + #13#10 +
    '    <Principal id="Author">' + #13#10 +
    '      <LogonType>InteractiveToken</LogonType>' + #13#10 +
    '      <RunLevel>LeastPrivilege</RunLevel>' + #13#10 +
    '    </Principal>' + #13#10 +
    '  </Principals>' + #13#10 +
    '  <Settings>' + #13#10 +
    '    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>' + #13#10 +
    '    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>' + #13#10 +
    '    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>' + #13#10 +
    '    <AllowHardTerminate>true</AllowHardTerminate>' + #13#10 +
    '    <StartWhenAvailable>true</StartWhenAvailable>' + #13#10 +
    '    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>' + #13#10 +
    '    <AllowStartOnDemand>true</AllowStartOnDemand>' + #13#10 +
    '    <Enabled>true</Enabled>' + #13#10 +
    '    <Hidden>false</Hidden>' + #13#10 +
    '    <RunOnlyIfIdle>false</RunOnlyIfIdle>' + #13#10 +
    '    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>' + #13#10 +
    '    <Priority>7</Priority>' + #13#10 +
    '  </Settings>' + #13#10 +
    '  <Actions Context="Author">' + #13#10 +
    '    <Exec>' + #13#10 +
    '      <Command>' + EscapedExe + '</Command>' + #13#10 +
    '      <Arguments>--user-daemon</Arguments>' + #13#10 +
    '    </Exec>' + #13#10 +
    '  </Actions>' + #13#10 +
    '</Task>' + #13#10;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  XmlPath: String;
  XmlContent: String;
  ResultCode: Integer;
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('autostart_daemon') then
  begin
    XmlPath := ExpandConstant('{tmp}\zerocast-autostart.xml');
    XmlContent := BuildAutostartTaskXml(ExpandConstant('{app}\zerocast-daemon.exe'));
    WriteUtf16LeBomFile(XmlPath, XmlContent);
    Exec(
      ExpandConstant('{sys}\schtasks.exe'),
      '/Create /TN "ZeroCastServerAutoStart" /XML "' + XmlPath + '" /F',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    );
    DeleteFile(XmlPath);
  end;
end;
