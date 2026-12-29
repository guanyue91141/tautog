; build.ps1 supplies the Cargo version, executable and multi-size icon.
#define AppName "无线终端"
#define AppExe "tautog-windows-amd64.exe"

[Setup]
AppId=Tautog.Desktop
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=guanyue91141
AppPublisherURL=https://github.com/guanyue91141/tautog
AppMutex=Local\Tautog.Desktop
SetupMutex=Local\Tautog.Setup
CloseApplications=no
RestartApplications=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DefaultDirName={localappdata}\Programs\Tautog
DisableDirPage=yes
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\{#AppExe}
VersionInfoVersion={#AppVersion}.0
VersionInfoProductName=无线终端 Tautog
VersionInfoDescription=无线终端安装程序
SetupIconFile={#IconPath}
WizardStyle=modern dynamic
WizardSmallImageFile=..\assets\tautog-icon-bridge.png
Compression=lzma2
SolidCompression=yes
OutputBaseFilename=tautog-windows-amd64-{#AppVersion}-setup

[Languages]
Name: "zhcn"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#ClientPath}"; DestDir: "{app}"; DestName: "{#AppExe}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"
Name: "{userdesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent
