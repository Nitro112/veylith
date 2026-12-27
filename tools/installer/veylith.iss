; Veylith host installer (Inno Setup 6, https://jrsoftware.org/isinfo.php). Built by tools\release.ps1:
;   ISCC /DAppVersion=<v> /DSrc=<folder with veylith-host.exe, test-pattern.exe, veylith-setup.exe> tools\installer\veylith.iss
; Per-user install, no administrator rights (same folder as the old veylith-setup installer, which it replaces).
; Drivers are not bundled: the options page offers the official installers only when the host's driver check
; ("veylith-host drivers": bit 1 Parsec VDD missing, 2 ViGEmBus missing, 4 Parsec VDD outdated) asks for them,
; and veylith-drivers.exe (= veylith-setup.exe --install-drivers) downloads, verifies (SHA-256) and runs them.
; User data in %LOCALAPPDATA%\Veylith (pairings, settings, library) is never touched, not by the uninstaller either.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef Src
  #define Src "..\..\target\dist\release"
#endif

[Setup]
AppId={{E7D70FBC-86A5-43B5-8D9D-BDE7795D6099}
AppName=Veylith
AppVersion={#AppVersion}
AppVerName=Veylith {#AppVersion}
AppPublisher=The Veylith authors
AppPublisherURL=https://github.com/Nitro112/veylith
AppSupportURL=https://github.com/Nitro112/veylith/issues
DefaultDirName={userpf}\Veylith
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=Veylith-Setup-{#AppVersion}
SetupIconFile=..\..\assets\logo\veylith.ico
WizardSmallImageFile=wizard-small.bmp,wizard-small-2x.bmp
UninstallDisplayIcon={app}\veylith-host.exe
UninstallDisplayName=Veylith
LicenseFile=license.txt
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; The running host is asked to quit by [Code] (its tray window is message-only, Restart Manager not needed).
CloseApplications=no
UsePreviousTasks=yes
VersionInfoVersion={#AppVersion}

[Messages]
FinishedLabel=Veylith is installed.%n%nThe first time it starts, Windows Firewall asks about veylith-host: allow it on private networks so your TV can find this PC.

[Tasks]
Name: "autostart"; Description: "Start Veylith when I sign in to Windows (recommended: your TV can always find this PC)"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked
Name: "parsec"; Description: "Install the virtual display driver, Parsec VDD (needed to stream games)"; GroupDescription: "Drivers (each asks for administrator permission):"; Check: DriverBit(1)
Name: "parsecupdate"; Description: "Update the virtual display driver (Parsec VDD) to v0.45"; GroupDescription: "Drivers (each asks for administrator permission):"; Check: DriverBit(4)
Name: "vigem"; Description: "Install the controller driver, ViGEmBus (needed for gamepads)"; GroupDescription: "Drivers (each asks for administrator permission):"; Check: DriverBit(2)

[Files]
Source: "{#Src}\veylith-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\test-pattern.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\veylith-setup.exe"; DestDir: "{app}"; DestName: "veylith-drivers.exe"; Flags: ignoreversion
Source: "..\..\LICENSE-MIT"; DestDir: "{app}"; DestName: "LICENSE-MIT.txt"
Source: "..\..\LICENSE-APACHE"; DestDir: "{app}"; DestName: "LICENSE-APACHE.txt"
Source: "..\..\THIRD-PARTY-NOTICES.md"; DestDir: "{app}"; DestName: "THIRD-PARTY-NOTICES.txt"
; For the driver check before installing (extracted to a temporary folder only).
Source: "{#Src}\veylith-host.exe"; Flags: dontcopy

[Icons]
Name: "{userprograms}\Veylith"; Filename: "{app}\veylith-host.exe"; Parameters: "serve --tray"; WorkingDir: "{app}"
Name: "{userdesktop}\Veylith"; Filename: "{app}\veylith-host.exe"; Parameters: "serve --tray"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\veylith-host.exe"; Parameters: "autostart on"; Tasks: autostart; Flags: runhidden
Filename: "{app}\veylith-host.exe"; Parameters: "serve --tray"; WorkingDir: "{app}"; Description: "Launch Veylith"; Flags: postinstall nowait skipifsilent

[Code]
const
  HWND_MESSAGE = -3;
  WM_COMMAND = $0111;
  TRAY_ID_QUIT = 1;  { host/src/tray.rs }
  OLD_UNINSTALL_KEY = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Veylith';
  RUN_KEY = 'Software\Microsoft\Windows\CurrentVersion\Run';

var
  DriverBits: Integer;

function FindWindowExW(hWndParent, hWndChildAfter: Longint; lpszClass: String; lpszWindow: Longint): Longint;
  external 'FindWindowExW@user32.dll stdcall';

{ True if "start at sign-in" (HKCU Run, value Veylith) starts the host of this installation (not another copy). }
function AutostartPointsHere(): Boolean;
var
  V: String;
begin
  Result := RegQueryStringValue(HKCU, RUN_KEY, 'Veylith', V) and (Pos(Lowercase(ExpandConstant('{app}')), Lowercase(V)) > 0);
end;

procedure AutostartOffIfHere();
var
  Code: Integer;
begin
  if AutostartPointsHere() then
    Exec(ExpandConstant('{app}\veylith-host.exe'), 'autostart off', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

{ Asks a running tray host to quit (it ends any game it streams) and waits up to 10 s. }
procedure StopRunningHost();
var
  Wnd, I: Longint;
begin
#ifdef TestNoStop
  Exit;  { test builds: leave the developer's running host alone }
#endif
  Wnd := FindWindowExW(HWND_MESSAGE, 0, 'VeylithTray', 0);
  if Wnd = 0 then Exit;
  PostMessage(Wnd, WM_COMMAND, TRAY_ID_QUIT, 0);
  for I := 1 to 100 do
  begin
    Sleep(100);
    if FindWindowExW(HWND_MESSAGE, 0, 'VeylithTray', 0) = 0 then Exit;
  end;
end;

function DriverBit(Bit: Integer): Boolean;
begin
  Result := (DriverBits and Bit) <> 0;
end;

procedure InitializeWizard();
var
  Code: Integer;
begin
  { The host's own driver check, run from a temporary copy before anything is installed. }
  DriverBits := 0;
  ExtractTemporaryFile('veylith-host.exe');
  if Exec(ExpandConstant('{tmp}\veylith-host.exe'), 'drivers', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    DriverBits := Code;
  { A missing driver cannot also be outdated. }
  if (DriverBits and 1) <> 0 then DriverBits := DriverBits and not 4;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningHost();
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Mask, Code: Integer;
begin
  if CurStep <> ssPostInstall then Exit;
  { Replace the old veylith-setup installer's entry and its uninstaller. }
  RegDeleteKeyIncludingSubkeys(HKCU, OLD_UNINSTALL_KEY);
  DeleteFile(ExpandConstant('{app}\veylith-setup.exe'));
  if not WizardIsTaskSelected('autostart') then AutostartOffIfHere();
  Mask := 0;
  if WizardIsTaskSelected('parsec') then Mask := Mask or 1;
  if WizardIsTaskSelected('parsecupdate') then Mask := Mask or 4;
  if WizardIsTaskSelected('vigem') then Mask := Mask or 2;
  if Mask <> 0 then
  begin
    WizardForm.StatusLabel.Caption := 'Installing drivers (each asks for administrator permission)...';
    if Exec(ExpandConstant('{app}\veylith-drivers.exe'), '--install-drivers ' + IntToStr(Mask), '', SW_SHOW, ewWaitUntilTerminated, Code) and (Code <> 0) then
      MsgBox('Some drivers are still missing. A restart of Windows may be needed, or run setup again.', mbInformation, MB_OK);
  end;
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningHost();
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then AutostartOffIfHere();
end;
