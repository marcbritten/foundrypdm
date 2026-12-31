# Stop and unregister the "FoundryPDM Server" Windows Scheduled Task.
# Preserves %ProgramData%\FoundryPDM\ unless -PurgeData is passed explicitly.
param(
    [string]$DataDir = $(Join-Path $env:ProgramData "FoundryPDM"),
    [switch]$PurgeData
)

$ErrorActionPreference = "Stop"
$TaskName = "FoundryPDM Server"

if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
    Write-Host "Removed scheduled task '$TaskName'."
}

if ($PurgeData -and (Test-Path $DataDir)) {
    Remove-Item -Recurse -Force $DataDir
    Write-Host "Removed data directory $DataDir."
} else {
    Write-Host "Preserved configuration, secrets, vault blobs, logs, and backups in $DataDir."
}
