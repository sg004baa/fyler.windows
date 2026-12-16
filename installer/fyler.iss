#ifndef AppVersion
  #error AppVersion must be provided with /DAppVersion=x.y.z
#endif

#ifndef StageDir
  #error StageDir must be provided with /DStageDir=path
#endif

[Setup]
AppId={{93358674-85C3-456A-81DC-DB8BB2EE9A09}
AppName=fyler
AppVersion={#AppVersion}
AppVerName=fyler
AppPublisher=sg004baa
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DefaultDirName={localappdata}\Programs\fyler
DefaultGroupName=fyler
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
UninstallDisplayIcon={app}\fyler.exe
CloseApplications=yes
Compression=lzma2
SolidCompression=yes
OutputDir=..\dist
OutputBaseFilename=fyler-v{#AppVersion}-windows-x64-setup
WizardStyle=modern
ChangesAssociations=yes
; Keep existing registration when upgrading, but never reselect the opt-in task.
UsePreviousTasks=no

[Tasks]
Name: "contextmenu"; Description: "Add 'Open in fyler' to context menu"; GroupDescription: "Add:"; Flags: unchecked

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\fyler"; Filename: "{app}\fyler.exe"; WorkingDir: "{app}"; IconFilename: "{app}\fyler.exe"

[Code]
var
  PreviousIntegrationExe: String;

function InitializeSetup: Boolean;
begin
  PreviousIntegrationExe := GetPreviousData('FylerIntegrationExe', '');
  Result := True;
end;

procedure RegisterPreviousData(PreviousDataKey: Integer);
begin
  SetPreviousData(PreviousDataKey, 'FylerIntegrationExe', ExpandConstant('{app}\fyler.exe'));
end;

// The executable owns the recovery record and restores individual values.
procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
begin
  if (CurStep = ssPostInstall) and (PreviousIntegrationExe <> '') and
      (CompareText(PreviousIntegrationExe, ExpandConstant('{app}\fyler.exe')) <> 0) then
  begin
    if not Exec(ExpandConstant('{app}\fyler.exe'),
        '--retarget-registrations-from "' + PreviousIntegrationExe + '"',
        '', SW_HIDE, ewWaitUntilTerminated, ResultCode) or (ResultCode <> 0) then
    begin
      Log('fyler: previous integrations were not fully moved; recovery has been preserved');
      if not WizardSilent then
        MsgBox('An existing integration could not be moved. Its recovery information has been kept. See Local AppData\fyler\explorer-integration.', mbError, MB_OK);
      Exit;
    end;
  end;
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('contextmenu') then
  begin
    if not Exec(ExpandConstant('{app}\fyler.exe'), '--register-explorer',
        '', SW_HIDE, ewWaitUntilTerminated, ResultCode) or (ResultCode <> 0) then
    begin
      Log('fyler: could not register Explorer integration; see explorer-integration\last-error.txt');
      if not WizardSilent then
        MsgBox('Explorer integration could not be enabled. See Local AppData\fyler\explorer-integration.', mbError, MB_OK);
    end;
  end;
end;

function RestoreExplorerRegistration: Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(ExpandConstant('{app}\fyler.exe'), '--restore-explorer-for-uninstall',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
  if not Result then
  begin
    Log('fyler: Explorer restoration needs attention; keeping the executable and recovery record');
    if not UninstallSilent then
      MsgBox('Explorer integration could not be checked or restored. fyler and its recovery record have been kept. See Local AppData\fyler\explorer-integration.', mbError, MB_OK);
  end;
end;

// D-08: removing the app never opts into deleting the profile. This applies
// equally to interactive, silent and legacy /KEEPDATA uninstalls. Only the
// Explorer registration owner may retire its own record after restoration.
function InitializeUninstall: Boolean;
begin
  Result := RestoreExplorerRegistration;
end;
