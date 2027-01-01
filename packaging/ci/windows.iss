[Setup]
AppId=Goshview
AppName=goshview
AppVersion={#Version}
DefaultDirName={localappdata}\Programs\goshview
PrivilegesRequired=lowest
ArchitecturesAllowed={#Platform}
ArchitecturesInstallIn64BitMode={#Platform}
OutputDir=..\..\dist
OutputBaseFilename=goshview-{#Version}-windows-{#Arch}-setup
SetupIconFile=..\icon\goshview.ico
UninstallDisplayIcon={app}\goshview.exe
Compression=lzma2
SolidCompression=yes
[Files]
Source: "..\..\target\release\goshview.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\goshview-host.exe"; DestDir: "{app}"; Flags: ignoreversion
[Icons]
Name: "{userprograms}\goshview"; Filename: "{app}\goshview.exe"
