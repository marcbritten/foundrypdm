# Back up FoundryPDM Server on Windows.
# Uses the same layout as deploy/backup.sh (db/pdm-<UTC>.dump, blobs/, last-success).
param(
    [string]$DataDir = $(Join-Path $env:ProgramData "FoundryPDM"),
    [string]$BackupDir = ""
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
    $roots = @("C:\Program Files\PostgreSQL\17\bin", "C:\Program Files\PostgreSQL\16\bin")
    foreach ($r in $roots) {
        $p = Join-Path $r "$Name.exe"
        if (Test-Path $p) { return $p }
    }
    throw "PostgreSQL tool $Name.exe not found on PATH or under C:\Program Files\PostgreSQL"
}

$cfg = Read-EnvMap $EnvFile
if (-not $BackupDir) {
    $BackupDir = if ($cfg["PDM_BACKUP_DIR"]) { $cfg["PDM_BACKUP_DIR"] } else { Join-Path $DataDir "backups" }
}
$KeepDays = if ($cfg["PDM_BACKUP_KEEP_DAYS"]) { [int]$cfg["PDM_BACKUP_KEEP_DAYS"] } else { 14 }
$KeepMin  = if ($cfg["PDM_BACKUP_KEEP_MIN"]) { [int]$cfg["PDM_BACKUP_KEEP_MIN"] } else { 3 }
$DbUrl = $cfg["PDM_DATABASE_URL"]
if (-not $DbUrl) { throw "PDM_DATABASE_URL is not set in $EnvFile" }

$PgDump    = Find-PgTool "pg_dump"
$PgRestore = Find-PgTool "pg_restore"
$Psql      = Find-PgTool "psql"

$DbBackups = Join-Path $BackupDir "db"
$BlobBackups = Join-Path $BackupDir "blobs"
New-Item -ItemType Directory -Force -Path $DbBackups, $BlobBackups | Out-Null

$Stamp = (Get-Date).ToUniversalTime().ToString("yyyyMMddTHHmmssZ")
$Step = "start"
$Part = ""

try {
    $Step = "database dump"
    $Part = Join-Path $DbBackups ".pdm-$Stamp.dump.part"
    & $PgDump $DbUrl -Fc -f $Part
    if ($LASTEXITCODE -ne 0) { throw "pg_dump failed" }

    $Step = "checking dump"
    & $PgRestore --list $Part | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "pg_restore --list failed" }

    $Dump = Join-Path $DbBackups "pdm-$Stamp.dump"
    Move-Item -Force $Part $Dump
    $Part = ""

    $Step = "listing database blobs"
    $DbRefs = @(& $Psql $DbUrl -X -tAc "SELECT DISTINCT sha256 FROM file_blobs" | ForEach-Object { $_.Trim() } | Where-Object { $_ })

    $Step = "copying and verifying new blobs"
    $VaultFiles = @(Get-ChildItem -Path $VaultDir -File -Recurse | Where-Object { $_.Name -notlike "*#*" })
    $NewCount = 0
    foreach ($f in $VaultFiles) {
        $rel = $f.FullName.Substring($VaultDir.Length).TrimStart('\', '/')
        $dest = Join-Path $BlobBackups $rel
        if (-not (Test-Path $dest)) {
            $destDir = Split-Path -Parent $dest
            New-Item -ItemType Directory -Force -Path $destDir | Out-Null
            Copy-Item $f.FullName $dest
            if ($f.Name -match '^[0-9a-f]{64}$') {
                $actual = (Get-FileHash -Algorithm SHA256 $dest).Hash.ToLowerInvariant()
                if ($actual -ne $f.Name) {
                    $q = Join-Path $BackupDir "quarantine"
                    New-Item -ItemType Directory -Force -Path $q | Out-Null
                    Move-Item -Force $dest (Join-Path $q "$($f.Name).$Stamp")
                    throw "Blob $($f.Name) failed SHA-256 verification (got $actual)"
                }
            }
            $NewCount++
        }
    }

    $Step = "checking backup completeness"
    foreach ($sha in $DbRefs) {
        if (-not (Test-Path (Join-Path $BlobBackups $sha))) {
            throw "Backup incomplete: database references missing blob $sha"
        }
    }

    $Step = "pruning old dumps"
    $AllDumps = @(Get-ChildItem -Path $DbBackups -Filter "pdm-*.dump" | Sort-Object LastWriteTimeUtc -Descending)
    $Cutoff = (Get-Date).ToUniversalTime().AddDays(-$KeepDays)
    for ($i = $KeepMin; $i -lt $AllDumps.Count; $i++) {
        if ($AllDumps[$i].LastWriteTimeUtc -lt $Cutoff) {
            Remove-Item -Force $AllDumps[$i].FullName
        }
    }

    $KeptCount = @(Get-ChildItem -Path $DbBackups -Filter "pdm-*.dump").Count
    $Summary = @(
        "time: $((Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'))"
        "dump: $(Split-Path -Leaf $Dump) ($((Get-Item $Dump).Length) bytes)"
        "stored files: $($VaultFiles.Count) ($NewCount new), named by the database: $($DbRefs.Count)"
        "dumps kept: $KeptCount"
    )
    $Summary | Set-Content -Encoding UTF8 (Join-Path $BackupDir "last-success")
    $Summary | ForEach-Object { Write-Host $_ }
    Write-Host "The settings key is not in this backup. Keep a separate copy of $($cfg['PDM_SETTINGS_KEY_FILE'])."
} catch {
    if ($Part -and (Test-Path $Part)) { Remove-Item -Force $Part }
    "$((Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')) backup failed at: $Step" |
        Set-Content -Encoding UTF8 (Join-Path $BackupDir "last-failure")
    Write-Error "BACKUP FAILED at: $Step ($($_.Exception.Message))"
    exit 1
}
