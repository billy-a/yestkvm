; Installer for one user, without administrator rights. It copies the exe and adds a Start menu entry.
; There is no service. "Start with Windows" is an option in the app. Needs Inno Setup 6.7:
;   iscc /DVersion=1.1.0 packaging\inno\yestkvm.iss

#ifndef Version
  #error Pass the version with /DVersion=1.1.0
#endif
#ifndef BinDir
  #define BinDir "..\..\target\release"
#endif
#ifndef OutDir
  #define OutDir "..\..\dist"
#endif
; A copy for trying the installer next to a real installation: iscc /DTest ...
#ifdef Test
  #define Name "Yest KVM Test"
  #define Id "yestkvm-test"
  #define Folder "yestkvm-test"
  #define MsiCode "{8B7F4A21-3C90-4E52-91D6-7F2A8C4E1B99}"
#else
  #define Name "Yest KVM"
  #define Id "{{44ED82D9-961A-4EF1-AD76-C2F6F73B12C5}"
  #define Folder "yestkvm"
  ; Yest KVM 1.0 came as an MSI.
  #define MsiCode "{8B7F4A21-3C90-4E52-91D6-7F2A8C4E1B03}"
#endif
#define Numbers Pos("-", Version) > 0 ? Copy(Version, 1, Pos("-", Version) - 1) : Version
#define Site "https://github.com/billy-a/yestkvm"

[Setup]
AppId={#Id}
AppName={#Name}
AppVersion={#Version}
AppVerName={#Name} {#Version}
AppPublisher=Yest KVM contributors
AppPublisherURL={#Site}
AppSupportURL={#Site}/issues
AppUpdatesURL={#Site}/releases
VersionInfoVersion={#Numbers}
VersionInfoDescription={#Name} Setup
PrivilegesRequired=lowest
DefaultDirName={userpf}\{#Folder}
DisableWelcomePage=no
DisableProgramGroupPage=yes
DisableReadyPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
SetupMutex={#Folder}-setup
CloseApplications=yes
RestartApplications=no
UninstallDisplayName={#Name}
UninstallDisplayIcon={app}\yestkvm.exe
OutputDir={#OutDir}
OutputBaseFilename=yestkvm-{#Version}-windows-x86_64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern dynamic
WizardImageFile=wizard.png
WizardImageFileDynamicDark=wizard.png
WizardSmallImageFile=wizard-small.png
WizardSmallImageFileDynamicDark=wizard-small.png
SetupIconFile=..\..\crates\kvm-ui\assets\yest-kvm.ico

[Messages]
WelcomeLabel1=Install [name]
WelcomeLabel2=This puts [name/ver] on this PC, for your account only. No administrator rights are needed.%n%nInstall it on every PC you want to use with one mouse and keyboard.
WizardSelectDir=Folder
SelectDirDesc=Where should [name] go?
SelectDirLabel3=The folder below is fine for most people.
SelectDirBrowseLabel=Click Next to use it, or Browse to pick another one.
WizardSelectTasks=Shortcut
SelectTasksDesc=[name] always gets an entry in the Start menu.
SelectTasksLabel2=Click Install when you are ready.
FinishedHeadingLabel=[name] is installed
FinishedLabel=You find it in the Start menu.%n%nDo the same on the other PC, then connect the two in the [name] window.
FinishedLabelNoIcons=Do the same on the other PC, then connect the two in the [name] window.

[Tasks]
Name: desktopicon; Description: "Add a shortcut to the desktop"; Flags: unchecked

[Files]
Source: "{#BinDir}\yestkvm.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\PRIVACY.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\{#Name}"; Filename: "{app}\yestkvm.exe"; Comment: "One mouse and keyboard for the PCs on your desk"
Name: "{userdesktop}\{#Name}"; Filename: "{app}\yestkvm.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\yestkvm.exe"; Description: "Open {#Name}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\yestkvm.exe"; Parameters: "--updated"; Flags: nowait; Check: IsUpdate
; WinGet installs without any window. Open it again next to the clock if it was open.
Filename: "{app}\yestkvm.exe"; Parameters: "--tray"; Flags: nowait skipifnotsilent; Check: WasOpen and not IsUpdate

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\yestkvm\updates"

[Code]
const
  { Both are made by the running app, see running.rs. }
  RunningMutex = '{#Folder}-running';
  QuitEvent = '{#Folder}-quit';
  { Any version has this one, also 1.0, which can't be asked to quit. }
  Pipe = '\\.\pipe\{#Folder}-daemon';
  StillOpen = 'Yest KVM is still open. Quit it from its icon next to the clock, then try again.';
  ERROR_FILE_NOT_FOUND = 2;
  EVENT_MODIFY_STATE = 2;
  MsiUpgradeCode = '{#MsiCode}';

var
  Finished, AskedToQuit: Boolean;

function OpenEvent(Access: DWORD; Inherit: BOOL; Name: String): THandle;
  external 'OpenEventW@kernel32.dll stdcall';
function SetEvent(Event: THandle): BOOL;
  external 'SetEvent@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';
function WaitNamedPipe(Name: String; Milliseconds: DWORD): BOOL;
  external 'WaitNamedPipeW@kernel32.dll stdcall';
function MsiEnumRelatedProducts(UpgradeCode: String; Reserved, Index: DWORD; Product: String): UINT;
  external 'MsiEnumRelatedProductsW@msi.dll stdcall setuponly';

{ Started by the app itself, which quits right after and wants to be opened again. }
function IsUpdate: Boolean;
begin
  Result := ExpandConstant('{param:update|0}') = '1';
end;

function WasOpen: Boolean;
begin
  Result := AskedToQuit;
end;

{ Whether Yest KVM is closed, after asking it to quit if it is open. }
function QuitApp: Boolean;
var
  Event: THandle;
  Tries: Integer;
begin
  for Tries := 1 to 100 do begin
    if not CheckForMutexes(RunningMutex) then begin
      Result := True;
      exit;
    end;
    Event := OpenEvent(EVENT_MODIFY_STATE, False, QuitEvent);
    if Event <> 0 then begin
      AskedToQuit := True;
      SetEvent(Event);
      CloseHandle(Event);
    end;
    Sleep(200);
  end;
  Result := False;
end;

function PipeExists: Boolean;
begin
  Result := True;
  if not WaitNamedPipe(Pipe, 1) then
    Result := DLLGetLastError <> ERROR_FILE_NOT_FOUND;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  while not QuitApp or PipeExists do
    if WizardSilent or (MsgBox(StillOpen, mbInformation, MB_RETRYCANCEL) <> IDRETRY) then begin
      Result := StillOpen;
      exit;
    end;
end;

procedure CurPageChanged(Page: Integer);
begin
  { The last page before it starts. }
  if Page = wpSelectTasks then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
end;

procedure RemoveMsi;
var
  Product: String;
  Code: Integer;
begin
  Product := StringOfChar(' ', 39);
  while MsiEnumRelatedProducts(MsiUpgradeCode, 0, 0, Product) = 0 do begin
    Product := Copy(Product, 1, 38);
    if not Exec('msiexec.exe', '/x ' + Product + ' /qn /norestart', '', SW_HIDE, ewWaitUntilTerminated, Code)
      or (Code <> 0) then begin
      Log(Format('Yest KVM 1.0 (%s) was not removed: %d', [Product, Code]));
      exit;
    end;
    Product := StringOfChar(' ', 39);
  end;
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if Step = ssInstall then
    RemoveMsi;
  if Step = ssPostInstall then
    Finished := True;
end;

{ An update that didn't work leaves the old version running, not nothing. }
procedure DeinitializeSetup;
var
  Code: Integer;
  App: String;
begin
  if IsUpdate and not Finished then begin
    App := ExpandConstant('{param:app|}');
    if FileExists(App) then
      Exec(App, '--settings', '', SW_SHOWNORMAL, ewNoWait, Code);
  end;
end;

{ Turned on in the app, see startup.rs. }
procedure RemoveFromStartup;
var
  Command: String;
begin
  if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Yest KVM', Command)
    and (Pos(Lowercase(ExpandConstant('"{app}\yestkvm.exe"')), Lowercase(Command)) = 1) then begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Yest KVM');
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run', 'Yest KVM');
  end;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step = usUninstall then
    RemoveFromStartup;
end;

function InitializeUninstall: Boolean;
begin
  Result := QuitApp;
  if not Result then
    SuppressibleMsgBox(StillOpen, mbError, MB_OK, IDOK);
end;
