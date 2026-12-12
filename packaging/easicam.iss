; 由 scripts/release.ps1 传入 Cargo.toml 版本和 Cargo 生成的 EXE。
; 卸载时保留用户目录内的设置、日志和照片。

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef AppNumericVersion
  #define AppNumericVersion AppVersion
#endif
#ifndef AppSource
  #error 请通过 scripts/release.ps1 构建安装包
#endif
#define AppName "EasiCam 展台"
#define AppExe "easicam.exe"

[Setup]
; 升级和卸载通过 AppId 找到已安装的版本。
AppId={{4E63AD2D-6F1C-48C0-A0A7-3E5BE70723E0}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
VersionInfoVersion={#AppNumericVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoDescription={#AppName} 安装程序
DefaultDirName={autopf}\EasiCam
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; 默认给所有用户安装，/CURRENTUSER 可免管理员权限给当前用户安装。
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

Name: "whiteboard"; Description: "让希沃白板 5 的「展台」打开 EasiCam（影响所有用户）"; GroupDescription: "白板联动："; Flags: unchecked; Check: IsAdminInstallMode

[Files]
Source: "{#AppSource}"; DestDir: "{app}"; Flags: ignoreversion uninsrestartdelete

[InstallDelete]
Type: files; Name: "{autodesktop}\{#AppName}.lnk"; Tasks: not desktopicon

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; HKA 根据安装范围写入 HKLM 或 HKCU。
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "EasiCam"; ValueData: """{app}\{#AppExe}"" resident"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "EasiCam"; Flags: deletevalue; Tasks: not autostart

[Run]
; 以登录用户身份启动。
Filename: "{app}\{#AppExe}"; Description: "启动 {#AppName}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "quit"; Flags: runhidden waituntilterminated skipifdoesntexist; RunOnceId: "QuitResident"

[Code]
const
  // 白板 5.2.4.12240 是 32 位程序，只读取机器级 ExePath。
  CameraKey = 'Software\Seewo\EasiCamera';
  BackupKey = 'Software\EasiCam\Whiteboard';

function LinkWhiteboard: Boolean;
var
  Target, Previous, Owner: String;
begin
  Result := False;
  Target := ExpandConstant('{app}\{#AppExe}');
  if not FileExists(Target) then Exit;
  Previous := '';
  if RegValueExists(HKLM32, CameraKey, 'ExePath') then
  begin
    if not RegQueryStringValue(HKLM32, CameraKey, 'ExePath', Previous) then Exit;
    if CompareText(Previous, Target) = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;

  // 原版重新安装后，下一次主动接管以最新的路径为准。升级移目录时保留最初备份。
  if not RegQueryStringValue(HKLM64, BackupKey, 'Owner', Owner) or
     (CompareText(Owner, Previous) <> 0) then
    if not RegWriteStringValue(HKLM64, BackupKey, 'Previous', Previous) then Exit;
  if not RegWriteStringValue(HKLM64, BackupKey, 'Owner', Target) then Exit;
  Result := RegWriteStringValue(HKLM32, CameraKey, 'ExePath', Target);
end;

function UnlinkWhiteboard: Boolean;
var
  Owner, Current, Previous: String;
begin
  Result := True;
  if not RegQueryStringValue(HKLM64, BackupKey, 'Owner', Owner) then Exit;
  if CompareText(Owner, ExpandConstant('{app}\{#AppExe}')) <> 0 then Exit;

  // 只撤销本安装程序写入且仍指向本程序的关联。
  if RegQueryStringValue(HKLM32, CameraKey, 'ExePath', Current) and
     (CompareText(Current, Owner) = 0) then
  begin
    Result := False;
    if not RegQueryStringValue(HKLM64, BackupKey, 'Previous', Previous) then Exit;
    if Previous <> '' then
      Result := RegWriteStringValue(HKLM32, CameraKey, 'ExePath', Previous)
    else
    begin
      Result := RegDeleteValue(HKLM32, CameraKey, 'ExePath');
      RegDeleteKeyIfEmpty(HKLM32, CameraKey);
    end;
  end;
  if Result then
  begin
    RegDeleteValue(HKLM64, BackupKey, 'Owner');
    RegDeleteValue(HKLM64, BackupKey, 'Previous');
    RegDeleteKeyIfEmpty(HKLM64, BackupKey);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Done: Boolean;
begin
  if (CurStep <> ssPostInstall) or not IsAdminInstallMode then Exit;
  if WizardIsTaskSelected('whiteboard') then
    Done := LinkWhiteboard
  else
    Done := UnlinkWhiteboard;
  if not Done then
    SuppressibleMsgBox('无法更新希沃白板的展台入口，请检查系统注册表权限。', mbError, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if (CurUninstallStep <> usUninstall) or not IsAdminInstallMode then Exit;
  if not UnlinkWhiteboard then
    SuppressibleMsgBox('无法恢复原展台入口，请检查系统注册表权限。', mbError, MB_OK, IDOK);
end;

function InitializeSetup: Boolean;
var
  MessageText: String;
begin
  // 程序直接导入系统的 Media Foundation DLL，安装时检查对应的系统目录。
  Result := FileExists(ExpandConstant('{sys}\mfplat.dll')) and
    FileExists(ExpandConstant('{sys}\mfreadwrite.dll')) and
    FileExists(ExpandConstant('{sys}\mf.dll'));
  if not Result then
  begin
    MessageText := '缺少 Windows Media Foundation。Windows N 版请在“设置”的“可选功能”中安装 Media Feature Pack，重启 Windows 后重新运行安装程序。其他版本请联系系统管理员恢复 Windows 媒体组件。';
    Log(MessageText);
    SuppressibleMsgBox(MessageText, mbCriticalError, MB_OK, IDOK);
  end;
end;

// 退出命令须由已安装的 EXE 发送，旧版未等待结束时由 Restart Manager 处理占用。
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Exe: String;
  Code: Integer;
begin
  Result := '';
  Exe := ExpandConstant('{app}\{#AppExe}');
  if not FileExists(Exe) then
    Exit;

  if not ExecAsOriginalUser(Exe, 'quit', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Log(Format('无法启动已安装的退出客户端（%d）。', [Code]))
  else if Code <> 0 then
    Log(Format('常驻进程退出客户端返回 %d。', [Code]));
end;
