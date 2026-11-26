; EasiCam installer (Inno Setup 6). Built only when releasing, by
; scripts/release.ps1, which passes the version from Cargo.toml:
;   ISCC /DAppVersion=0.1.0 packaging\easicam.iss
; The program itself is one exe; settings, logs and photos live in the user's
; folders (see README) and are kept on uninstall.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#define AppName "EasiCam 展台"
#define AppExe "easicam.exe"

[Setup]
; Never change AppId: upgrades and the uninstaller find the installed copy by it.
AppId={{4E63AD2D-6F1C-48C0-A0A7-3E5BE70723E0}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
VersionInfoVersion={#AppVersion}
VersionInfoDescription={#AppName} 安装程序
DefaultDirName={autopf}\EasiCam
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; All users, under Program Files, like the original application. /CURRENTUSER
; on the command line installs for the current user only, without admin.
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=commandline
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\dist
OutputBaseFilename=EasiCam-Setup-{#AppVersion}
SetupIconFile=..\assets\icon\easicam.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; 先请求常驻进程正常退出，其余占用交给 Restart Manager。
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "chinesesimp"; MessagesFile: "ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "快捷方式："
Name: "autostart"; Description: "登录 Windows 时在后台启动（打开展台更快）"; GroupDescription: "启动："; Flags: unchecked

[Files]
Source: "..\target\release\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; Each user starts their own resident process at sign-in (HKA: HKLM when
; installed for all users, HKCU for the current user).
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "EasiCam"; ValueData: """{app}\{#AppExe}"" resident"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
; As the signed-in user, not elevated like the installer.
Filename: "{app}\{#AppExe}"; Description: "启动 {#AppName}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "quit"; Flags: runhidden waituntilterminated; RunOnceId: "QuitResident"

[Code]
// 用新版客户端等待常驻进程结束，兼顾只发送退出命令的旧版本。
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Exe, QuitClient: String;
  Code: Integer;
begin
  Result := '';
  Exe := ExpandConstant('{app}\{#AppExe}');
  if not FileExists(Exe) then
    Exit;

  ExtractTemporaryFile('{#AppExe}');
  QuitClient := ExpandConstant('{tmp}\{#AppExe}');
  if not ExecAsOriginalUser(QuitClient, 'quit', '', SW_HIDE, ewWaitUntilTerminated, Code) then
  begin
    Log(Format('无法启动新版退出客户端，尝试已安装的客户端（%d）。', [Code]));
    if not ExecAsOriginalUser(Exe, 'quit', '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Log(Format('无法启动已安装的退出客户端（%d）。', [Code]));
  end;
  if Code <> 0 then
    Log(Format('常驻进程退出客户端返回 %d。', [Code]));
end;
