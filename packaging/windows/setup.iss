#define SetupKey "Software\ReConsole\Installer"
#define LauncherHash GetSHA256OfFile(SourceDir + "\luncher.exe")
#if FileExists(AddBackslash(CompilerPath) + "Languages\ChineseSimplified.isl")
  #define Chinese
#endif

[Setup]
AppId=ReConsole
AppName=ReConsole
AppVersion={#Version}
SetupIconFile=..\..\assets\reconsole.ico
UninstallDisplayIcon={app}\reconsole.exe
DefaultDirName={localappdata}\Programs\ReConsole
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
MinVersion=10.0
#if Arch == "x64"
ArchitecturesAllowed=x64os
#elif Arch == "arm64"
ArchitecturesAllowed=arm64
#else
  #error Unsupported architecture
#endif
ArchitecturesInstallIn64BitMode=win64
OutputBaseFilename=reconsole-setup-{#Arch}
WizardStyle=modern
SetupMutex=ReConsole.Setup
ChangesEnvironment=yes
; Restart Manager must never close a session host or client, even in silent mode.
CloseApplications=no
CloseApplicationsFilterExcludes=*.exe
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
#ifdef Chinese
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
#endif

[CustomMessages]
AddPath=Add ReConsole to my PATH
AutoStart=Start the manager when I sign in
StartNow=Start the manager now
AllowSSH=Allow paired devices to connect over SSH
EmptyDir=Choose an empty folder. Setup cannot take over an existing deployment.
WrongDir=Upgrade ReConsole in its installed folder. Uninstall it first to change folders.
BadLauncher=Cannot verify the installed launcher. Restore it from the matching release and retry.
HostBusy=OpenConsole.exe is in use or cannot be updated. Finish your sessions before retrying. Detaching does not end a session.
ClientBusy=Close ReConsole clients and stop other instances using this installation, then retry.
LauncherError=ReConsole launcher %1 failed (code %2).
PathError=Could not safely update your PATH. Check the user environment settings and installation path.
SetupError=ReConsole configuration incomplete
#ifdef Chinese
chinesesimplified.AddPath=将 ReConsole 添加到当前用户的 PATH
chinesesimplified.AutoStart=当前用户登录时自动启动管理服务
chinesesimplified.StartNow=安装完成后立即启动管理服务
chinesesimplified.AllowSSH=允许已配对的设备通过 SSH 访问
chinesesimplified.EmptyDir=请选择空目录。安装程序不会接管现有部署。
chinesesimplified.WrongDir=请在原安装目录升级 ReConsole。如需更换目录，请先卸载。
chinesesimplified.BadLauncher=无法验证已安装的启动器。请从对应版本的发布包恢复该文件后重试。
chinesesimplified.HostBusy=OpenConsole.exe 正在使用中或无法更新。请在会话结束后重试。分离不会结束会话。
chinesesimplified.ClientBusy=请关闭 ReConsole 客户端，并停止使用此安装目录的其他服务实例后重试。
chinesesimplified.LauncherError=ReConsole 启动器 %1 失败（错误码 %2）。
chinesesimplified.PathError=无法安全更新当前用户的 PATH。请检查用户环境变量和安装路径。
chinesesimplified.SetupError=ReConsole 配置未完成
#endif

[Tasks]
Name: "addpath"; Description: "{cm:AddPath}"
Name: "autostart"; Description: "{cm:AutoStart}"
Name: "startnow"; Description: "{cm:StartNow}"
Name: "allowssh"; Description: "{cm:AllowSSH}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\reconsole.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\luncher.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\OpenConsole.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.zh-CN.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\assets\banner.png"; DestDir: "{app}\assets"; Flags: ignoreversion
Source: "{#SourceDir}\LICENSE-Microsoft-Terminal"; DestDir: "{app}"; Flags: ignoreversion

[Registry]
Root: HKCU; Subkey: "Software\ReConsole"; Flags: uninsdeletekeyifempty
Root: HKCU; Subkey: "{#SetupKey}"; ValueName: "Directory"; ValueType: string; ValueData: "{app}"; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKCU; Subkey: "{#SetupKey}"; ValueName: "LauncherHash"; ValueType: string; ValueData: "{#LauncherHash}"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "{#SetupKey}"; ValueName: "Configured"; ValueType: dword; ValueData: "0"; Flags: createvalueifdoesntexist uninsdeletevalue
Root: HKCU; Subkey: "{#SetupKey}"; ValueName: "PathOwnership"; ValueType: dword; ValueData: "0"; Flags: createvalueifdoesntexist uninsdeletevalue

[Code]
const
  InstallerKey = '{#SetupKey}';
  Launcher = 'luncher.exe';
  LegacyLogin = 'reconsole-login.exe';
  PathAppended = 1;
  PathCreated = 2;
  RegString = 1;
  RegExpandString = 2;
  { RRF_NOEXPAND requires a type mask. Accept only REG_SZ and REG_EXPAND_SZ. }
  UnexpandedString = $10000006;
  NotFound = 2;

var
  ConfigurationError: String;
  LegacyHash: String;
  LegacyDisabled: Boolean;

function RegGetValueType(Key: Integer; Subkey, Name: String; Flags: Cardinal;
  var ValueType: Cardinal; Data, Size: Integer): Integer;
  external 'RegGetValueW@advapi32.dll stdcall';

procedure UpdatePath(Add: Boolean);
var
  Ownership, ValueType: Cardinal;
  Path, Dir: String;
  Parts: TArrayOfString;
  Status, I, Offset: Integer;
  Written, Removed: Boolean;
begin
  if not RegQueryDWordValue(HKCU, InstallerKey, 'PathOwnership', Ownership) then
    RaiseException(CustomMessage('PathError'));
  if not Add and (Ownership = 0) then exit;

  { Read only the unexpanded user value, never the process's merged PATH. }
  Status := RegGetValueType(HKCU, 'Environment', 'Path', UnexpandedString, ValueType, 0, 0);
  if Status = NotFound then begin
    Path := '';
    ValueType := RegExpandString;
  end else if (Status <> 0) or not RegQueryStringValue(HKCU, 'Environment', 'Path', Path) then
    RaiseException(CustomMessage('PathError'));

  Dir := ExpandConstant('{app}');
  Parts := StringSplitEx(Path, [';'], '"', stAll);
  if Add then begin
    for I := 0 to GetArrayLength(Parts) - 1 do
      if SameText(RemoveBackslashUnlessRoot(RemoveQuotes(Trim(Parts[I]))), Dir) then exit;
    if Status = NotFound then Ownership := PathCreated else Ownership := PathAppended;
    if Path <> '' then Path := Path + ';';
    Path := Path + Dir;
  end else begin
    { Remove just one literal entry, leaving quotes, empty fields, and edits alone. }
    Removed := False;
    Offset := Length(Path) + 1;
    for I := GetArrayLength(Parts) - 1 downto 0 do begin
      Offset := Offset - Length(Parts[I]);
      if Parts[I] = Dir then begin
        if Offset = 1 then Delete(Path, 1, Length(Dir) + 1)
        else Delete(Path, Offset - 1, Length(Dir) + 1);
        Removed := True;
        break;
      end;
      Offset := Offset - 1;
    end;
    if not Removed then begin
      if not RegWriteDWordValue(HKCU, InstallerKey, 'PathOwnership', 0) then
        RaiseException(CustomMessage('PathError'));
      exit;
    end;
  end;

  if not Add and (Path = '') and (Ownership = PathCreated) then
    Written := RegDeleteValue(HKCU, 'Environment', 'Path')
  else if ValueType = RegString then
    Written := RegWriteStringValue(HKCU, 'Environment', 'Path', Path)
  else
    Written := RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Path);
  if not Add then Ownership := 0;
  if not Written or not RegWriteDWordValue(HKCU, InstallerKey, 'PathOwnership', Ownership) then
    RaiseException(CustomMessage('PathError'));
end;

procedure RunLauncher(const FileName, Arguments: String);
var
  ExitCode: Integer;
begin
  Log('Running ' + FileName + ' ' + Arguments);
  if not Exec(ExpandConstant('{app}\') + FileName, Arguments,
              ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ExitCode) then
    RaiseException(SysErrorMessage(ExitCode));
  if ExitCode <> 0 then
    RaiseException(FmtMessage(CustomMessage('LauncherError'), [Arguments, IntToStr(ExitCode)]));
end;

procedure VerifyLauncher(const FileName, ExpectedHash: String);
begin
  if not SameText(GetSHA256OfFile(ExpandConstant('{app}\') + FileName), ExpectedHash) then
    RaiseException(CustomMessage('BadLauncher'));
end;

{ Only the verified old helper knows which scheduled task belongs to this installation. }
function OldStartupDisabled: Boolean;
var
  Output: TExecOutput;
  Code: Integer;
begin
  if not ExecAndCaptureOutput(ExpandConstant('{app}\') + LegacyLogin, 'status',
      ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, Code, Output) then
    RaiseException(SysErrorMessage(Code));
  if (Code <> 0) or Output.Error or (GetArrayLength(Output.StdOut) <> 1) then
    RaiseException(CustomMessage('BadLauncher'));
  Result := Pos('"enabled":true', Output.StdOut[0]) = 0;
end;

procedure CheckIdle(const Name, MessageId: String);
var
  Image: TFileStream;
  FileName: String;
begin
  FileName := ExpandConstant('{app}\') + Name;
  if not FileExists(FileName) then exit;
  { OPEN_EXISTING, never create or truncate. Windows denies writes to mapped images. }
  try
    Image := TFileStream.Create(FileName, fmOpenWrite or fmShareExclusive);
    Image.Free;
  except
    Log(GetExceptionMessage);
    RaiseException(CustomMessage(MessageId));
  end;
end;

procedure PrepareExisting(Removing: Boolean);
var
  Directory, Hash: String;
  Configured: Cardinal;
begin
  if not RegQueryStringValue(HKCU, InstallerKey, 'Directory', Directory) or
     not SameText(Directory, ExpandConstant('{app}')) then
    RaiseException(CustomMessage('WrongDir'));
  if not RegQueryDWordValue(HKCU, InstallerKey, 'Configured', Configured) then
    RaiseException(CustomMessage('BadLauncher'));

  { Refuse a busy host before disturbing the manager, then check again after stop. }
  CheckIdle('OpenConsole.exe', 'HostBusy');
  LegacyHash := '';
  if RegQueryStringValue(HKCU, InstallerKey, 'LoginHash', LegacyHash) then begin
    VerifyLauncher(LegacyLogin, LegacyHash);
    if Configured <> 0 then begin
      LegacyDisabled := OldStartupDisabled;
      RunLauncher(LegacyLogin, 'stop');
    end;
    CheckIdle(LegacyLogin, 'ClientBusy');
  end;
  if Configured <> 0 then begin
    if RegQueryStringValue(HKCU, InstallerKey, 'LauncherHash', Hash) then begin
      VerifyLauncher(Launcher, Hash);
      RunLauncher(Launcher, 'stop');
    end else if LegacyHash = '' then
      RaiseException(CustomMessage('BadLauncher'));
    CheckIdle('OpenConsole.exe', 'HostBusy');
  end;
  CheckIdle('reconsole.exe', 'ClientBusy');
  CheckIdle(Launcher, 'ClientBusy');
  if Removing and (Configured <> 0) then begin
    RunLauncher(Launcher, 'uninstall');
    RunLauncher(Launcher, 'ssh-disable');
  end;
end;

procedure RequireEmptyDirectory;
var
  Entry: TFindRec;
begin
  if not DirExists(ExpandConstant('{app}')) then exit;
  if not FindFirst(ExpandConstant('{app}\*'), Entry) then
    RaiseException(CustomMessage('EmptyDir'));
  try
    repeat
      if (Entry.Name <> '.') and (Entry.Name <> '..') then
        RaiseException(CustomMessage('EmptyDir'));
    until not FindNext(Entry);
  finally
    FindClose(Entry);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  try
    if WizardIsTaskSelected('addpath') and (Pos(';', ExpandConstant('{app}')) <> 0) then
      RaiseException(CustomMessage('PathError'));
    if RegKeyExists(HKCU, InstallerKey) then PrepareExisting(False)
    else RequireEmptyDirectory;
  except
    Result := GetExceptionMessage;
    Log(Result);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Arguments: String;
begin
  if CurStep <> ssPostInstall then exit;
  try
    VerifyLauncher(Launcher, '{#LauncherHash}');
    Arguments := 'install';
    if WizardIsTaskSelected('allowssh') then Arguments := Arguments + ' --allow-ssh';
    if LegacyDisabled or not WizardIsTaskSelected('autostart') then Arguments := Arguments + ' --disabled';
    RunLauncher(Launcher, Arguments);
    if not RegWriteDWordValue(HKCU, InstallerKey, 'Configured', 1) then
      RaiseException(CustomMessage('SetupError'));
    if LegacyHash <> '' then begin
      VerifyLauncher(LegacyLogin, LegacyHash);
      RunLauncher(LegacyLogin, 'uninstall');
      if not DeleteFile(ExpandConstant('{app}\') + LegacyLogin) then
        RaiseException(CustomMessage('ClientBusy'));
      RegDeleteValue(HKCU, InstallerKey, 'LoginHash');
    end;
    UpdatePath(WizardIsTaskSelected('addpath'));
    if WizardIsTaskSelected('startnow') then RunLauncher(Launcher, 'start');
  except
    { Files and the uninstaller are committed at this point. Report partial failure. }
    ConfigurationError := GetExceptionMessage;
    Log(ConfigurationError);
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID = wpFinished) and (ConfigurationError <> '') then begin
    WizardForm.FinishedHeadingLabel.Caption := CustomMessage('SetupError');
    WizardForm.FinishedLabel.Caption := ConfigurationError;
    WizardForm.AdjustLabelHeight(WizardForm.FinishedLabel);
  end;
end;

function GetCustomSetupExitCode: Integer;
begin
  if ConfigurationError <> '' then Result := 10 else Result := 0;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Error: String;
begin
  if CurUninstallStep <> usUninstall then exit;
  try
    PrepareExisting(True);
    UpdatePath(False);
  except
    Error := GetExceptionMessage;
    Log(Error);
    if not UninstallSilent then MsgBox(Error, mbError, MB_OK);
    Abort;
  end;
end;
