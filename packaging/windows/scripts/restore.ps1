# Restore FoundryPDM Server on Windows from a backup made by backup.ps1 (or backup.sh).
param(
    [Parameter(Mandatory = $true)]
    [string]$BackupDir,
    [string]$DumpFile = "",
    [string]$DataDir = $(Join-Path $env:ProgramData "FoundryPDM"),
    [string]$AdminDatabaseUrl = "",
    [switch]$Replace,
    [switch]$SkipBadFiles
)

$ErrorActionPreference = "Stop"

$ConfigDir = Join-Path $DataDir "config"
$VaultDir  = Join-Path $DataDir "vault\blobs"
$EnvFile   = Join-Path $ConfigDir "foundrypdm.env"
if (-not (Test-Path $EnvFile)) { throw "Missing $EnvFile" }

function Read-EnvMap([string]$Path) {
    $map = @{}
    foreach ($line in Get-Content $Path) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith("#")) { continue }
        $idx = $trimmed.IndexOf("=")
        if ($idx -gt 0) { $map[$trimmed.Substring(0, $idx).Trim()] = $trimmed.Substring($idx + 1).Trim() }
    }
    return $map
}

function Find-PgTool([string]$Name) {
    $cmd = Get-Command "$Name.exe" -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($r in @("C:\Program Files\PostgreSQL\17\bin", "C:\Program Files\PostgreSQL\16\bin")) {
        $p = Join-Path $r "$Name.exe"
        if (Test-Path $p) { return $p }
    }
    throw "PostgreSQL tool $Name.exe not found"
}

$cfg = Read-EnvMap $EnvFile
$DbUrl = $cfg["PDM_DATABASE_URL"]
if (-not $DbUrl) { throw "PDM_DATABASE_URL is not set in $EnvFile" }
if (-not $AdminDatabaseUrl) {
    $AdminDatabaseUrl = $DbUrl -replace '/[^/?]+(\?.*)?$', '/postgres$1'
}

$DbBackups = Join-Path $BackupDir "db"
$BlobBackups = Join-Path $BackupDir "blobs"
if (-not $DumpFile) {
    $Latest = Get-ChildItem -Path $DbBackups -Filter "pdm-*.dump" | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
    if (-not $Latest) { throw "No dump found in $DbBackups" }
    $DumpFile = $Latest.FullName
}
if (-not (Test-Path $DumpFile)) { throw "Missing dump file: $DumpFile" }
if (-not (Test-Path $BlobBackups)) { throw "Missing blobs directory: $BlobBackups" }

$PgDump    = Find-PgTool "pg_dump"
$PgRestore = Find-PgTool "pg_restore"
$Psql      = Find-PgTool "psql"

Write-Host "Checking dump: $DumpFile"
& $PgRestore --list $DumpFile | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Dump validation failed" }

$BadFiles = New-Object System.Collections.Generic.HashSet[string]
$BlobFiles = @(Get-ChildItem -Path $BlobBackups -File | Where-Object { $_.Name -match '^[0-9a-f]{64}$' })
foreach ($f in $BlobFiles) {
    $actual = (Get-FileHash -Algorithm SHA256 $f.FullName).Hash.ToLowerInvariant()
    if ($actual -ne $f.Name) {
        [void]$BadFiles.Add($f.Name)
    }
}
Write-Host "Checked $($BlobFiles.Count) stored files against their names."

if ($BadFiles.Count -gt 0) {
    Write-Warning "$($BadFiles.Count) stored file(s) failed SHA-256 verification."
    if (-not $SkipBadFiles) {
        throw "Nothing was changed. Replace corrupt files or pass -SkipBadFiles."
    }
}

$users = (& $Psql $DbUrl -X -tAc "SELECT count(*) FROM users" 2>$null | Out-String).Trim()
$files = (& $Psql $DbUrl -X -tAc "SELECT count(*) FROM file_blobs" 2>$null | Out-String).Trim()
if ($users -ne "0" -or $files -ne "0") {
    if (-not $Replace) {
        if (-not ($users -match '^\d+$') -or -not ($files -match '^\d+$')) {
            throw "Cannot tell whether this server holds data (tables unreadable). Pass -Replace to restore over it."
        }
        throw "Server holds data (users=$users, file_blobs=$files). Pass -Replace to overwrite."
    }
    $Stamp = (Get-Date).ToUniversalTime().ToString("yyyyMMddTHHmmssZ")
    $Safety = Join-Path $DbBackups "pre-restore-$Stamp.dump"
    & $PgDump $DbUrl -Fc -f $Safety
    if ($LASTEXITCODE -ne 0) { throw "Pre-restore safety dump failed" }
    Write-Host "Saved existing database to $Safety"
}

$TaskName = "FoundryPDM Server"
$Task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($Task) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
}

& $Psql $AdminDatabaseUrl -X -q -v ON_ERROR_STOP=1 -c "DROP DATABASE IF EXISTS pdm WITH (FORCE)" -c "CREATE DATABASE pdm OWNER pdm TEMPLATE template0 ENCODING 'UTF8'"
if ($LASTEXITCODE -ne 0) { throw "Failed to recreate database pdm" }

& $PgRestore -d $DbUrl --no-owner --exit-on-error --single-transaction $DumpFile
if ($LASTEXITCODE -ne 0) { throw "pg_restore failed" }

New-Item -ItemType Directory -Force -Path $VaultDir | Out-Null
foreach ($f in Get-ChildItem -Path $BlobBackups -File -Recurse) {
    if ($BadFiles.Contains($f.Name)) { continue }
    $rel = $f.FullName.Substring($BlobBackups.Length).TrimStart('\', '/')
    $dest = Join-Path $VaultDir $rel
    if (-not (Test-Path $dest)) {
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
        Copy-Item $f.FullName $dest
    }
}

if ($Task) {
    Start-ScheduledTask -TaskName $TaskName
}
Write-Host "Restore completed."
