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
#define ProductId "4E63AD2D-6F1C-48C0-A0A7-3E5BE70723E0"

[Setup]
; 升级和卸载通过 AppId 找到已安装的版本。
AppId={{{#ProductId}}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
VersionInfoVersion={#AppNumericVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoDescription={#AppName} 安装程序
DefaultDirName={autopf}\EasiCam
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableWelcomePage=yes
DisableReadyPage=yes
DisableDirPage=auto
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
WizardSizePercent=100,100
#if Ver >= EncodeVer(6,7,0)
WizardSmallImageFile=..\assets\icon\icon-64.png
#endif
Compression=lzma2/max
SolidCompression=yes
; 禁止 Restart Manager 在授课时自动关闭展台，静默安装也遵循同一规则。
CloseApplications=no
RestartApplications=no

[Languages]
Name: "chinesesimp"; MessagesFile: "ChineseSimplified.isl"

[Messages]
WizardSelectDir=安装 {#AppName}
SelectDirDesc=展示实物、批注课件，随时切回希沃白板。
SelectDirLabel3=安装位置
SelectDirBrowseLabel=点击「浏览」可更改安装位置。
WizardSelectTasks=安装选项
SelectTasksDesc=选择需要的快捷方式和启动选项。
SelectTasksLabel2=请确认以下选项。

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
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{{#ProductId}}_is1';

var
  PreviousDir: String;
  DesktopChoice, StartupChoice, WhiteboardChoice: TNewCheckBox;
  FirstInstall, SimpleInstall: Boolean;

function AddChoice(const Text: String; Y: Integer): TNewCheckBox;
begin
  Result := TNewCheckBox.Create(WizardForm);
  Result.Parent := WizardForm.SelectDirPage;
  Result.SetBounds(0, Y, WizardForm.DirEdit.Width + WizardForm.DirBrowseButton.Width,
    ScaleY(21));
  Result.Caption := Text;
end;

procedure InitializeWizard;
var
  Y, I: Integer;
  Note: TNewStaticText;
begin
  RegQueryStringValue(HKA, UninstallKey, 'InstallLocation', PreviousDir);
  FirstInstall := PreviousDir = '';
  SimpleInstall := FirstInstall and not WizardSilent;
  // 显式部署参数交由原生任务页处理，保留命令行和应答文件的选择。
  for I := 1 to ParamCount do
    if (Pos('/TASKS=', Uppercase(ParamStr(I))) = 1) or
       (Pos('/MERGETASKS=', Uppercase(ParamStr(I))) = 1) or
       (Pos('/LOADINF=', Uppercase(ParamStr(I))) = 1) then
      SimpleInstall := False;
  if not SimpleInstall then Exit;

  // 沿用 Inno 的目录控件和校验；命令行部署仍使用 [Tasks]。
  if IsAdminInstallMode then
    WizardForm.SelectDirLabel.Caption := '安装位置（所有用户）'
  else
    WizardForm.SelectDirLabel.Caption := '安装位置（仅当前用户）';
  WizardForm.SelectDirBrowseLabel.Visible := False;
  WizardForm.DirEdit.Top := WizardForm.SelectDirBrowseLabel.Top;
  WizardForm.DirBrowseButton.Top := WizardForm.DirEdit.Top - ScaleY(1);
  Y := WizardForm.DirEdit.Top + WizardForm.DirEdit.Height + ScaleY(22);
  DesktopChoice := AddChoice('创建桌面快捷方式', Y);
  DesktopChoice.Checked := True;
  StartupChoice := AddChoice('登录 Windows 时在后台启动，方便快速打开展台', Y + ScaleY(30));
  if IsAdminInstallMode then
  begin
    WhiteboardChoice := AddChoice('从希沃白板 5 的「展台」打开 EasiCam', Y + ScaleY(60));
    Note := TNewStaticText.Create(WizardForm);
    Note.Parent := WizardForm.SelectDirPage;
    Note.AutoSize := False;
    Note.WordWrap := True;
    Note.SetBounds(ScaleX(17), Y + ScaleY(82), WizardForm.SelectDirPage.Width - ScaleX(20), ScaleY(34));
    Note.Font.Color := clGrayText;
    Note.Caption := '保留原版展台。卸载 EasiCam 时会恢复原来的白板入口。';
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if SimpleInstall and (CurPageID = wpSelectDir) then
  begin
    WizardForm.NextButton.Caption := '立即安装(&I)';
    WizardForm.ActiveControl := WizardForm.NextButton;
  end
  else if (not FirstInstall) and (CurPageID = wpSelectTasks) then
  begin
    WizardForm.PageNameLabel.Caption := '更新 {#AppName}';
    WizardForm.PageDescriptionLabel.Caption := '保留已有设置和课堂资料。';
    WizardForm.SelectTasksLabel.Caption := '请先保存课堂内容并关闭展台窗口。空闲的后台进程将自动退出。';
    WizardForm.NextButton.Caption := '立即更新(&I)';
  end;
end;

function Choice(const Name: String; Box: TNewCheckBox): String;
begin
  if Box.Checked then Result := Name else Result := '!' + Name;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
var
  Choices: String;
begin
  Result := SimpleInstall and (PageID = wpSelectTasks);
  if not Result then Exit;
  // Inno 在离开目录页后才初始化任务列表。
  Choices := Choice('desktopicon', DesktopChoice) + ',' + Choice('autostart', StartupChoice);
  if IsAdminInstallMode then
    Choices := Choices + ',' + Choice('whiteboard', WhiteboardChoice);
  WizardSelectTasks(Choices);
end;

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

// 只尝试以写权限打开已有文件，不截断、不修改。其他登录会话也可能占用程序。
function CanReplace(const Exe: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := not FileExists(Exe);
  if Result then Exit;
  try
    Stream := TFileStream.Create(Exe, fmOpenWrite or fmShareDenyNone);
    Stream.Free;
    Result := True;
  except
    Log('程序文件暂不可替换：' + GetExceptionMessage);
  end;
end;

function CheckClassroom: String;
var
  Exe, Target: String;
  Code: Integer;
begin
  Result := '';
  Target := ExpandConstant('{app}\{#AppExe}');
  if PreviousDir <> '' then
  begin
    Exe := AddBackslash(PreviousDir) + '{#AppExe}';
    if not CanReplace(Exe) then
    begin
      // 仅调用同一安装范围已登记的程序，绝不对旧版降级使用 quit。
      if not ExecAsOriginalUser(Exe, 'prepare-upgrade', '', SW_HIDE, ewWaitUntilTerminated, Code) then
        Result := '暂时无法检查展台状态。请保存课堂内容并从展台菜单退出，再重试。'
      else if Code = 10 then
        Result := '展台正在使用中。请先保存批注，等拍摄或导入完成后关闭展台窗口，再重试。'
      else if Code = 2 then
        Result := '旧版展台仍在运行。请保存课堂内容，在展台左下角菜单中点击「退出」，再重试。'
      else if (Code <> 0) or not CanReplace(Exe) then
        Result := '展台尚未退出或文件仍被占用。请确认其他登录用户也已结束授课，再重试。';
    end;
  end;
  if (Result = '') and not CanReplace(Target) then
    Result := '安装目录中的展台程序正在使用或无法写入。请退出展台或检查目录权限后重试。';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  repeat
    Result := CheckClassroom;
    if Result = '' then Exit;
    Log('暂停安装：' + Result);
    if WizardSilent then Exit;
  until MsgBox(Result + #13#10#13#10 + '现在取消安装也不会影响当前课堂。',
    mbInformation, MB_RETRYCANCEL) <> IDRETRY;
end;
