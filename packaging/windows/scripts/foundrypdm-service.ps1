# Foreground runner invoked by the "FoundryPDM Server" Windows Scheduled Task.
param(
    [string]$AppDir = "C:\Program Files\FoundryPDM",
    [string]$DataDir = $(Join-Path $env:ProgramData "FoundryPDM")
)

$ErrorActionPreference = "Stop"

$ConfigDir = Join-Path $DataDir "config"
$LogDir = Join-Path $DataDir "logs"
New-Item -ItemType Directory -Force -Path $LogDir | Out-Null

function Import-EnvFile([string]$Path) {
    if (-not (Test-Path $Path)) { return }
    foreach ($line in Get-Content $Path) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith("#")) { continue }
        $idx = $trimmed.IndexOf("=")
        if ($idx -gt 0) {
            $k = $trimmed.Substring(0, $idx).Trim()
            $v = $trimmed.Substring($idx + 1).Trim()
            [Environment]::SetEnvironmentVariable($k, $v, "Process")
        }
    }
}

Import-EnvFile (Join-Path $ConfigDir "pdm.env")
Import-EnvFile (Join-Path $ConfigDir "server.env")

$Listen = if ($env:PDM_LISTEN) { $env:PDM_LISTEN } else { "127.0.0.1:8080" }
$ServerExe = Join-Path $AppDir "pdm-server.exe"
$LogFile = Join-Path $LogDir "server.log"

Set-Location $DataDir
& $ServerExe --listen $Listen *>> $LogFile
exit $LASTEXITCODE
