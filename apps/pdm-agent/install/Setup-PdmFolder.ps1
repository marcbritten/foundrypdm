<#
.SYNOPSIS
  Sets up the signed-in user's PDM folder: the folder itself, a "PDM" shortcut in Documents,
  and a Quick Access pin.

.DESCRIPTION
  Decided 2026-11-27: the PDM root must be easy to find. It lives in the user's own folder,
  outside Documents, because Documents is often synced by OneDrive and OneDrive would lock,
  upload and offload the files the PDM controls. The shortcut and the pin make it as easy to
  find as Documents.

  The agent runs this itself, once per root, at `pdm-agent sign-in` and when it starts with its
  tray icon (apps/pdm-agent/src/folder_setup.rs builds this file in). Run it by hand only to
  redo a removed shortcut or pin. It can be run again: anything already there is left as it is.
  The agent's settings use the same folder: local_root = "~/PDM".

.PARAMETER Root
  The PDM root. Default: <user folder>\PDM.

.PARAMETER Documents
  Where the shortcut goes. Default: the user's Documents folder (wherever OneDrive puts it).

.PARAMETER NoPin
  Leave Quick Access as it is.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File Setup-PdmFolder.ps1
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:USERPROFILE 'PDM'),
    [string]$Documents = [Environment]::GetFolderPath('MyDocuments'),
    [switch]$NoPin
)
$ErrorActionPreference = 'Stop'

if (-not [System.IO.Path]::IsPathRooted($Root)) { throw "Root must be a full path: $Root" }
$Root = [System.IO.Path]::GetFullPath($Root)

# 1. The folder.
if (Test-Path -LiteralPath $Root -PathType Leaf) { throw "$Root is a file, not a folder" }
if (-not (Test-Path -LiteralPath $Root)) {
    New-Item -ItemType Directory -Path $Root | Out-Null
    Write-Output "made $Root"
} else {
    Write-Output "already there: $Root"
}

# A PDM root inside a OneDrive folder defeats the point; say so.
foreach ($od in @($env:OneDrive, $env:OneDriveCommercial, $env:OneDriveConsumer) | Where-Object { $_ }) {
    if ($Root.StartsWith(([System.IO.Path]::GetFullPath($od)).TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
        Write-Warning "$Root is inside OneDrive ($od): OneDrive will sync and lock the PDM's files. Use a folder outside it."
    }
}

# 2. The shortcut in Documents (a small .lnk; OneDrive syncing it does no harm).
if (-not (Test-Path -LiteralPath $Documents -PathType Container)) { throw "no Documents folder at $Documents" }
$link = Join-Path $Documents 'PDM.lnk'
$shell = New-Object -ComObject WScript.Shell
$existing = if (Test-Path -LiteralPath $link) { $shell.CreateShortcut($link).TargetPath } else { $null }
if ($existing -and ($existing -ieq $Root)) {
    Write-Output "already there: $link"
} elseif ($existing) {
    Write-Warning "$link already points at $existing; left as it is"
} else {
    $s = $shell.CreateShortcut($link)
    $s.TargetPath = $Root
    $s.Description = 'The PDM folder: everything under it is under PDM control'
    $s.Save()
    Write-Output "made $link -> $Root"
}

# 3. Quick Access.
if (-not $NoPin) {
    $app = New-Object -ComObject Shell.Application
    $quick = $app.Namespace('shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}')
    $pinned = $quick -and ($quick.Items() | Where-Object { $_.Path -ieq $Root })
    if ($pinned) {
        Write-Output "already pinned to Quick Access: $Root"
    } else {
        $app.Namespace($Root).Self.InvokeVerb('pintohome')
        Write-Output "pinned to Quick Access: $Root"
    }
}
