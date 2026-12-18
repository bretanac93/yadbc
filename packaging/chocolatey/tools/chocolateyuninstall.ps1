$programs = [Environment]::GetFolderPath('CommonPrograms')
Remove-Item "$programs\yadbc.lnk" -Force -ErrorAction SilentlyContinue
