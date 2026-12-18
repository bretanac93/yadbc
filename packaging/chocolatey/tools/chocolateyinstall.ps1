$ErrorActionPreference = 'Stop'
$tools = Split-Path -Parent $MyInvocation.MyCommand.Definition

$programs = [Environment]::GetFolderPath('CommonPrograms')
Install-ChocolateyShortcut -ShortcutFilePath "$programs\yadbc.lnk" `
  -TargetPath "$tools\yadbc.exe" -IconLocation "$tools\yadbc.ico"
