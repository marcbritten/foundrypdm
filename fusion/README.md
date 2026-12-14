# PDM STEP export for Fusion

## What the add-in does

The add-in is a Fusion add-in written in Python. It exports the root component of a design as a STEP file. It also writes a JSON sidecar file beside it. The add-in runs on each save when export on save is on. You can also run it with the Export to PDM button.

The add-in makes no network calls.

## The two targets

The settings file names one active target. The target decides where the files go.

- `pdm` is the PDM agent's local folder. If the STEP file already exists and is read-only, you do not hold the check-out. The add-in writes nothing and shows a message.
- `share` is a job folder on a file share. The read-only rule does not apply to this target.

## The settings file

The add-in reads its settings from one file. The path depends on your system:

- Windows: `%APPDATA%\PdmStepExport\settings.json`
- macOS: `~/Library/Application Support/PdmStepExport/settings.json`
- Other systems: `~/.config/PdmStepExport/settings.json`

The file sits in your user folder, so an update of the add-in keeps it. To use another file, set the environment variable `PDM_STEP_EXPORT_SETTINGS` to its full path.

Copy `settings.example.json` to the path above and change the values. The keys are:

- `target`: required. `pdm` or `share`.
- `export_on_save`: optional. `true` or `false`. The default is `false`.
- `projects`: required. Each Fusion project name maps to one folder name in the PDM or the job folder.
- `targets`: required. Each target has `root`, `sub_path` and `fusion_folders`. The entry for the active target must exist.
- `root`: required. An absolute path, such as `C:/PDM` or `//fileserver/Jobs`.
- `sub_path`: optional. Folder names below the project folder, such as `CAD/Exports`. The default is empty.
- `fusion_folders`: optional. `true` adds the Fusion folder path below `sub_path`. The default is `false`.

The add-in reads the file on each load, save and export. An unknown key or a wrong value shows a message that names the key. On a load or a save, the same message shows once, until the file reads correctly again. An export from the button shows the message each time. With no settings file, a load or a save writes the message only to the log.

The example file:

```json
{
  "target": "pdm",
  "export_on_save": true,
  "projects": { "Desk Project": "Desks" },
  "targets": {
    "pdm":   { "root": "C:/PDM", "sub_path": "", "fusion_folders": true },
    "share": { "root": "//fileserver/Jobs", "sub_path": "CAD/Exports", "fusion_folders": false }
  }
}
```

## The files it writes

For a design named `Desk` in the example, the add-in writes:

- `Desk.step`: the STEP file of the root component.
- `Desk.step.fusion.json`: the sidecar file.

The add-in first writes each file under a hidden temporary name. The names start with a dot, such as `.Desk.pdmtmp-<token>.step`. The PDM agent ignores these names. The add-in then renames each file to its final name.

The sidecar is written before the STEP file. When the PDM agent sees the new STEP file, its sidecar already holds the file's hash. If the STEP file cannot move into place, the add-in puts the old sidecar back and shows a message. The sidecar then still matches the STEP file in the folder.

The PDM agent reads the sidecar through its `export` connector (see `apps/pdm-agent/agent.example.toml`). The agent does not check in the sidecar. At each new version, the agent keeps the design id and the Fusion version as item properties of the STEP file: `export.fusion_file_id` and `export.fusion_version`. The body list stays on the local computer.

## The read-only rule

The read-only rule applies to the `pdm` target only. When the STEP file exists and is read-only, the add-in does not export. The message names the file. Check out the file in the PDM, then save again.

A new file in the `pdm` target is exported. The PDM agent adds it.

## No network calls

The add-in has no network code. The tests check that the two Python files import no network module.

## Running the tests

The tests use only the Python standard library. Run them from the `fusion` folder:

```
cd fusion
python3 -m unittest -v
```

## Installing in Fusion

1. Copy the `PdmStepExport` folder into the Fusion add-ins folder:
   - Windows: `%APPDATA%\Autodesk\Autodesk Fusion 360\API\AddIns`
   - macOS: `~/Library/Application Support/Autodesk/Autodesk Fusion 360/API/AddIns`
2. In Fusion, open Utilities > Add-Ins > Scripts and Add-Ins.
3. Select PdmStepExport, then click Run.
4. Create the settings file as described above.

## Sidecar fields

The sidecar is UTF-8 JSON with these fields:

| Field | Value |
| --- | --- |
| `format` | `pdm-fusion-sidecar/1` |
| `step_sha256` | SHA-256 of the STEP file, in lower case |
| `fusion_file_id` | Fusion identity of the design |
| `fusion_version` | Fusion version number of the design |
| `document_name` | Name of the design |
| `fusion_project` | Fusion project name |
| `fusion_folder` | Folder path below the project root, joined with `/` |
| `units` | Default length unit of the design |
| `bodies` | Visible bodies. Each has `name`, `component`, `volume_cm3` and `box_cm` |
| `exported_at` | Export time in UTC, such as `2026-12-09T14:05:00Z` |
| `addin_version` | Version of the add-in |

Each body lists its sizes in `box_cm`, largest first. The bodies are sorted by component and then by name.
