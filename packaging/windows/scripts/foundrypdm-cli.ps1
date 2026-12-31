# Run pdm-cli.exe with FoundryPDM Server's configured environment on Windows.
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$CliArgs
)

$ErrorActionPreference = "Stop"
$AppDir = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$DataDir = if ($env:PDM_DATA_DIR) { $env:PDM_DATA_DIR } else { Join-Path $env:ProgramData "FoundryPDM" }
$ConfigDir = Join-Path $DataDir "config"

function Import-EnvFile([string]$Path) {
    if (-not (Test-Path $Path)) { return }
    foreach ($line in Get-Content $Path) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith("#")) { continue }
        $idx = $trimmed.IndexOf("=")
        if ($idx -gt 0) {
            [Environment]::SetEnvironmentVariable($trimmed.Substring(0, $idx).Trim(), $trimmed.Substring($idx + 1).Trim(), "Process")
        }
    }
}

Import-EnvFile (Join-Path $ConfigDir "pdm.env")
Import-EnvFile (Join-Path $ConfigDir "server.env")

& (Join-Path $AppDir "pdm-cli.exe") @CliArgs
exit $LASTEXITCODE
