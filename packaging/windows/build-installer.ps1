# Stage Windows binaries, portal assets, and scripts, then compile the Inno Setup installer.
param(
    [string]$Version = "",
    [string]$BinDir = "",
    [string]$PortalDir = "",
    [string]$OutDir = "",
    [switch]$SkipCompile
)

$ErrorActionPreference = "Stop"

$Here = Split-Path -Parent $MyInvocation.MyCommand.Path
$Repo = Resolve-Path (Join-Path $Here "..\..")
$Deploy = Join-Path $Repo "deploy"

if (-not $Version) {
    $CargoToml = Get-Content (Join-Path $Repo "Cargo.toml") -Raw
    if ($CargoToml -match '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "Could not determine workspace version from Cargo.toml"
    }
}
if (-not $BinDir) { $BinDir = Join-Path $Repo "target\release" }
if (-not $PortalDir) { $PortalDir = Join-Path $Repo "crates\pdm-api\static" }
if (-not $OutDir) { $OutDir = Join-Path $Repo "dist" }

$ServerExe = Join-Path $BinDir "pdm-server.exe"
$CliExe = Join-Path $BinDir "pdm-cli.exe"
if (-not (Test-Path $ServerExe)) { throw "Missing $ServerExe" }
if (-not (Test-Path $CliExe)) { throw "Missing $CliExe" }
if (-not (Test-Path $PortalDir)) { throw "Missing $PortalDir" }

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$Stage = Join-Path $OutDir "windows-stage"
if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force -Path $Stage, "$Stage\portal", "$Stage\scripts", "$Stage\config" | Out-Null

Copy-Item $ServerExe "$Stage\pdm-server.exe"
Copy-Item $CliExe "$Stage\pdm-cli.exe"
foreach ($Opt in @("sparrow.exe", "solidcraft-cli.exe")) {
    $OptPath = Join-Path $BinDir $Opt
    if (Test-Path $OptPath) { Copy-Item $OptPath "$Stage\$Opt" }
}
Copy-Item (Join-Path $PortalDir "*") "$Stage\portal\" -Recurse
Copy-Item (Join-Path $Here "scripts\*.ps1") "$Stage\scripts\"
Copy-Item (Join-Path $Deploy "pdm.env.example") "$Stage\config\pdm.env.example"

Write-Host "Staged Windows package files in $Stage"

if ($SkipCompile) {
    exit 0
}

$Iscc = (Get-Command iscc.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source)
if (-not $Iscc) {
    $Candidates = @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    )
    $Iscc = $Candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
}
if (-not $Iscc) {
    throw "Inno Setup compiler (ISCC.exe) not found. Install Inno Setup 6 or run with -SkipCompile."
}

& $Iscc "/DMyAppVersion=$Version" "/DStageDir=$Stage" "/DOutputDir=$OutDir" (Join-Path $Here "foundrypdm.iss")
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with exit code $LASTEXITCODE" }

$Installer = Join-Path $OutDir "foundrypdm-setup-$Version-windows-x64.exe"
$Hash = (Get-FileHash -Algorithm SHA256 $Installer).Hash.ToLowerInvariant()
"$Hash  $(Split-Path -Leaf $Installer)" | Set-Content -Encoding ASCII "$Installer.sha256"
Write-Host "Built: $Installer"
Write-Host "SHA-256: $Installer.sha256"
