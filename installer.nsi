!include "MUI2.nsh"

Name "API Roller"
OutFile "dist\API-Roller-Setup-0.1.0.exe"
Unicode True
InstallDir "$PROGRAMFILES64\APIRoller"
InstallDirRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "InstallLocation"
RequestExecutionLevel admin

!define MUI_ABORTWARNING
!define MUI_ICON "assets\icon.ico"
!define MUI_UNICON "assets\icon.ico"
!define MUI_WELCOMEPAGE_TITLE "Welcome to API Roller Setup"
!define MUI_WELCOMEPAGE_TEXT "This wizard will install API Roller on your computer.$\r$\n$\r$\nAPI Roller creates a single local OpenAI-compatible endpoint that shares requests across all of your API keys in round-robin order.$\r$\n$\r$\nClick Next to continue."
!define MUI_FINISHPAGE_TITLE "API Roller Installed"
!define MUI_FINISHPAGE_TEXT "API Roller has been installed on your computer.$\r$\n$\r$\nLaunch it from the Desktop or Start Menu shortcut, or click Finish below to start it now."
!define MUI_FINISHPAGE_RUN "$INSTDIR\api_roller.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch API Roller now"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_WELCOME
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "English"

VIProductVersion "0.1.0.0"
VIAddVersionKey "ProductName" "API Roller"
VIAddVersionKey "CompanyName" "API Roller"
VIAddVersionKey "FileDescription" "API Roller Installer"
VIAddVersionKey "FileVersion" "0.1.0.0"
VIAddVersionKey "LegalCopyright" "Copyright (c) Navmansh_sen23"

Section "Install"
  SetOutPath "$INSTDIR"
  ; Stop running app if open so overwrite succeeds
  nsExec::ExecToLog 'taskkill /IM api_roller.exe /F'
  Sleep 500
  File /oname=api_roller.exe "target\release\api_roller.exe"
  File /oname=icon.ico "assets\icon.ico"

  CreateDirectory "$SMPROGRAMS\APIRoller"
  CreateShortcut "$SMPROGRAMS\APIRoller\API Roller.lnk" "$INSTDIR\api_roller.exe" "" "$INSTDIR\icon.ico" 0
  CreateShortcut "$SMPROGRAMS\APIRoller\Uninstall API Roller.lnk" "$INSTDIR\uninstall.exe"
  CreateShortcut "$DESKTOP\API Roller.lnk" "$INSTDIR\api_roller.exe" "" "$INSTDIR\icon.ico" 0

  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "DisplayName" "API Roller"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "DisplayIcon" "$INSTDIR\icon.ico"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "DisplayVersion" "0.1.0"
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller" "NoRepair" 1

  WriteUninstaller "$INSTDIR\uninstall.exe"
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /IM api_roller.exe /F'
  Sleep 400
  Delete "$DESKTOP\API Roller.lnk"
  Delete "$SMPROGRAMS\APIRoller\API Roller.lnk"
  Delete "$SMPROGRAMS\APIRoller\Uninstall API Roller.lnk"
  RMDir "$SMPROGRAMS\APIRoller"
  Delete "$INSTDIR\api_roller.exe"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$INSTDIR\icon.ico"
  RMDir "$INSTDIR"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\APIRoller"
SectionEnd
