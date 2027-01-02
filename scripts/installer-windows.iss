#ifndef MyAppVersion
  #define MyAppVersion "1.0.1"
#endif

[Setup]
AppId={{8D6B2A1E-7491-4B39-A9D2-5B17C9B4E001}
AppName=BioTorrent
AppVersion={#MyAppVersion}
AppPublisher=Mohamed Ahmed (hazalkoom)
AppPublisherURL=https://github.com/hazalkoom/biotorrent
MinVersion=10.0
DefaultDirName={autopf}\BioTorrent
DefaultGroupName=BioTorrent
AllowNoIcons=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=biotorrent-{#MyAppVersion}-windows-x86_64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "assoc"; Description: "Register .torrent files and magnet: links with BioTorrent"; GroupDescription: "File Associations"

[Files]
Source: "..\dist\biotorrent-{#MyAppVersion}-windows-x86_64\biotorrent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\biotorrent-{#MyAppVersion}-windows-x86_64\browser-extension-chromium\*"; DestDir: "{app}\browser-extension-chromium"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\dist\biotorrent-{#MyAppVersion}-windows-x86_64\browser-extension-firefox\*"; DestDir: "{app}\browser-extension-firefox"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\dist\biotorrent-{#MyAppVersion}-windows-x86_64\browser-extension-README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\BioTorrent"; Filename: "{app}\biotorrent.exe"; WorkingDir: "{app}"
Name: "{group}\Uninstall BioTorrent"; Filename: "{uninstallexe}"
Name: "{autodesktop}\BioTorrent"; Filename: "{app}\biotorrent.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Classes\.torrent"; ValueType: string; ValueName: ""; ValueData: "BioTorrent.TorrentFile"; Flags: uninsdeletevalue; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\BioTorrent.TorrentFile"; ValueType: string; ValueName: ""; ValueData: "BitTorrent Metadata File"; Flags: uninsdeletekey; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\BioTorrent.TorrentFile\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\biotorrent.exe"" ""%1"""; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\magnet"; ValueType: string; ValueName: ""; ValueData: "URL:Magnet Protocol"; Flags: uninsdeletekey; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\magnet"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: assoc
Root: HKA; Subkey: "Software\Classes\magnet\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\biotorrent.exe"" ""%1"""; Tasks: assoc

[Run]
Filename: "{app}\biotorrent.exe"; Parameters: "--install-browser-hosts"; Tasks: assoc; Flags: runhidden runasoriginaluser
Filename: "{app}\biotorrent.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,BioTorrent}"; Flags: nowait postinstall skipifsilent runasoriginaluser
