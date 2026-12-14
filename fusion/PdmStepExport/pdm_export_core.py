"""Pure logic for the PDM STEP export add-in.

This module does not import Fusion. It uses only the standard library.
The tests run it on any system with Python.
"""

from __future__ import annotations

import hashlib
import json
import os
import secrets
import stat
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any

SIDECAR_FORMAT = "pdm-fusion-sidecar/1"
SIDECAR_SUFFIX = ".fusion.json"
STEP_EXTENSION = ".step"
SETTINGS_ENV = "PDM_STEP_EXPORT_SETTINGS"
TARGETS = ("pdm", "share")

_TOP_KEYS = ("target", "export_on_save", "projects", "targets")
_TARGET_KEYS = ("root", "sub_path", "fusion_folders")
_INVALID_CHARS = frozenset('<>:"/\\|?*')
_RESERVED_STEMS = frozenset(
    ["CON", "PRN", "AUX", "NUL"]
    + [f"COM{number}" for number in range(1, 10)]
    + [f"LPT{number}" for number in range(1, 10)]
)
_BLOCK_SIZE = 1024 * 1024


class SettingsError(ValueError):
    """The settings file is missing or wrong."""


class MissingSettingsError(SettingsError):
    """There is no settings file."""


class SettingsNotice:
    """Decide when a settings error appears in a message box.

    An export from the button shows each error. A load or a save shows each
    error once, until the file reads correctly again, so a wrong file does
    not open a message box at every save. A missing file only goes to the
    log on a load or a save, because the add-in is then not set up.
    """

    def __init__(self) -> None:
        self._shown: str | None = None

    def read_ok(self) -> None:
        """Forget the last error after the file reads correctly."""
        self._shown = None

    def should_show(self, error: SettingsError, explicit: bool) -> bool:
        """Return True when the error must appear in a message box."""
        message = str(error)
        if explicit:
            self._shown = message
            return True
        if isinstance(error, MissingSettingsError) or message == self._shown:
            return False
        self._shown = message
        return True


class ExportError(RuntimeError):
    """The add-in could not write the STEP file or the sidecar file."""


@dataclass(frozen=True)
class TargetSettings:
    """Where one target writes its files."""

    root: Path
    sub_path: tuple[str, ...]
    fusion_folders: bool


@dataclass(frozen=True)
class Settings:
    """The settings the add-in reads from its settings file."""

    target: str
    export_on_save: bool
    projects: dict[str, str]
    targets: dict[str, TargetSettings]
    path: Path | None = None


@dataclass(frozen=True)
class BodyInfo:
    """One visible body in a design."""

    name: str
    component: str
    volume_cm3: float
    box_cm: tuple[float, float, float]


@dataclass(frozen=True)
class DesignInfo:
    """The Fusion design that the designer saved."""

    file_id: str
    version: int
    name: str
    project: str
    folder: tuple[str, ...]
    units: str
    bodies: tuple[BodyInfo, ...]


@dataclass(frozen=True)
class ExportPlan:
    """The paths the add-in uses for one export."""

    step_path: Path
    sidecar_path: Path
    temp_step_path: Path


@dataclass(frozen=True)
class Skipped:
    """The add-in does not export the design."""

    reason: str
    message: str
    path: Path | None = None


@dataclass(frozen=True)
class ExportResult:
    """The files that one export wrote."""

    step_path: Path
    sidecar_path: Path
    step_sha256: str


def default_settings_path(environ: Mapping[str, str], platform: str, home: Path) -> Path:
    """Return the settings file path for this user and platform.

    The settings file sits in a user folder. An update of the add-in keeps it.
    The environment variable SETTINGS_ENV overrides the default path.
    """
    override = environ.get(SETTINGS_ENV)
    if override:
        return Path(override)
    if platform == "win32":
        appdata = environ.get("APPDATA")
        base = Path(appdata) if appdata else home / "AppData" / "Roaming"
        return base / "PdmStepExport" / "settings.json"
    if platform == "darwin":
        return home / "Library" / "Application Support" / "PdmStepExport" / "settings.json"
    return home / ".config" / "PdmStepExport" / "settings.json"


def safe_name(name: str) -> str:
    """Return a file or folder name that Windows and the PDM agent accept."""
    cleaned = "".join(
        "_" if (char in _INVALID_CHARS or ord(char) < 32) else char for char in name
    )
    text = cleaned.lstrip(" ").rstrip(" .")
    if not text:
        return "_"
    stem, dot, rest = text.partition(".")
    if stem.upper() in _RESERVED_STEMS:
        stem = stem + "_"
    return stem + dot + rest


def _error(path: Path | None, message: str) -> SettingsError:
    """Return a settings error that names the file when the file is known."""
    if path is None:
        return SettingsError(message)
    return SettingsError(f"{path}: {message}")


def _check_keys(obj: dict[str, Any], allowed: tuple[str, ...], path: Path | None, where: str) -> None:
    """Raise a settings error for any key that is not allowed."""
    for key in obj:
        if key not in allowed:
            raise _error(path, f"Unknown key '{key}' in {where}. Check the spelling.")


def _require(obj: dict[str, Any], key: str, path: Path | None, where: str) -> Any:
    """Return the value of a required key."""
    if key not in obj:
        raise _error(path, f"Key '{key}' is required in {where}.")
    return obj[key]


def _text_value(value: Any, key: str, path: Path | None) -> str:
    """Return the value when it is text, else raise a settings error."""
    if not isinstance(value, str):
        raise _error(path, f"Key '{key}' must be text.")
    return value


def _bool_value(value: Any, key: str, path: Path | None) -> bool:
    """Return the value when it is a true or false value, else raise a settings error."""
    if not isinstance(value, bool):
        raise _error(path, f"Key '{key}' must be true or false.")
    return value


def _is_absolute(root: str) -> bool:
    """Return True when the root is an absolute Windows, POSIX or UNC path."""
    return (
        PureWindowsPath(root).is_absolute()
        or PurePosixPath(root).is_absolute()
        or root.startswith("//")
        or root.startswith("\\\\")
    )


def _parse_projects(obj: dict[str, Any], path: Path | None) -> dict[str, str]:
    """Return the project map. Each folder name must be one safe folder name."""
    raw = _require(obj, "projects", path, "the top level")
    if not isinstance(raw, dict):
        raise _error(path, "Key 'projects' must be an object.")
    projects: dict[str, str] = {}
    for project, folder in raw.items():
        folder_text = _text_value(folder, f"projects.{project}", path)
        if (
            not folder_text
            or "/" in folder_text
            or "\\" in folder_text
            or folder_text in (".", "..")
            or folder_text != safe_name(folder_text)
        ):
            raise _error(
                path,
                f"The folder for the project '{project}' must be one safe folder name.",
            )
        projects[project] = folder_text
    return projects


def _parse_target(name: str, entry: Any, path: Path | None) -> TargetSettings:
    """Return the settings of one target."""
    where = f"targets.{name}"
    if not isinstance(entry, dict):
        raise _error(path, f"Key '{where}' must be an object.")
    _check_keys(entry, _TARGET_KEYS, path, where)

    root = _text_value(_require(entry, "root", path, where), f"{where}.root", path)
    if not _is_absolute(root):
        raise _error(path, f"Key 'root' in '{where}' must be an absolute path. It is '{root}'.")

    raw_sub = entry.get("sub_path", "")
    sub_text = _text_value(raw_sub, f"{where}.sub_path", path)
    parts: list[str] = []
    for part in sub_text.replace("\\", "/").split("/"):
        if not part:
            continue
        if part in (".", "..") or ":" in part or part != safe_name(part):
            raise _error(path, f"Key 'sub_path' in '{where}' has an unsafe folder name '{part}'.")
        parts.append(part)

    fusion_folders = _bool_value(entry.get("fusion_folders", False), f"{where}.fusion_folders", path)
    return TargetSettings(root=Path(root), sub_path=tuple(parts), fusion_folders=fusion_folders)


def parse_settings(obj: dict[str, Any], path: Path | None = None) -> Settings:
    """Check the settings object and return the settings.

    Unknown keys and wrong types raise SettingsError. The message names the key.
    """
    if not isinstance(obj, dict):
        raise _error(path, "The settings file must hold one JSON object.")
    _check_keys(obj, _TOP_KEYS, path, "the top level")

    target = _text_value(_require(obj, "target", path, "the top level"), "target", path)
    if target not in TARGETS:
        raise _error(path, f"Key 'target' must be one of {', '.join(TARGETS)}. It is '{target}'.")

    export_on_save = _bool_value(obj.get("export_on_save", False), "export_on_save", path)
    projects = _parse_projects(obj, path)

    raw_targets = _require(obj, "targets", path, "the top level")
    if not isinstance(raw_targets, dict):
        raise _error(path, "Key 'targets' must be an object.")
    for name in raw_targets:
        if name not in TARGETS:
            raise _error(path, f"Key 'targets.{name}' is not a target. Use one of {', '.join(TARGETS)}.")
    if target not in raw_targets:
        raise _error(path, f"Key 'targets' needs an entry for the active target '{target}'.")

    targets = {name: _parse_target(name, entry, path) for name, entry in raw_targets.items()}
    return Settings(
        target=target,
        export_on_save=export_on_save,
        projects=projects,
        targets=targets,
        path=path,
    )


def _read_json_object(path: Path) -> dict[str, Any]:
    """Read a UTF-8 JSON object from the path. Raise SettingsError on failure.

    The file can start with a byte order mark. Notepad can save one.
    """
    try:
        text = path.read_text(encoding="utf-8-sig")
    except FileNotFoundError:
        raise MissingSettingsError(
            f"No settings file at {path}. Copy settings.example.json there and set the values."
        ) from None
    except UnicodeDecodeError as error:
        raise SettingsError(f"The settings file {path} is not UTF-8 text: {error}") from error
    except OSError as error:
        raise SettingsError(f"The settings file {path} could not be read: {error}") from error
    try:
        obj = json.loads(text)
    except json.JSONDecodeError as error:
        raise SettingsError(f"The settings file {path} is not valid JSON: {error}") from error
    if not isinstance(obj, dict):
        raise SettingsError(f"The settings file {path} must hold one JSON object.")
    return obj


def load_settings(path: Path) -> Settings:
    """Read and check the settings file at the path."""
    return parse_settings(_read_json_object(path), path)


def set_export_on_save(path: Path, value: bool) -> None:
    """Set export_on_save in the settings file and keep every other key."""
    if not isinstance(value, bool):
        raise TypeError("export_on_save must be True or False.")
    obj = _read_json_object(path)
    obj["export_on_save"] = value
    text = json.dumps(obj, indent=2, sort_keys=False, ensure_ascii=False) + "\n"
    write_atomic(path, text.encode("utf-8"))


def step_path(settings: Settings, design: DesignInfo) -> Path | None:
    """Return the STEP path for the design, or None when its project has no folder."""
    folder_name = settings.projects.get(design.project)
    if folder_name is None:
        return None
    target = settings.targets[settings.target]
    parts: list[str] = [folder_name, *target.sub_path]
    if target.fusion_folders:
        parts.extend(safe_name(folder) for folder in design.folder)
    parts.append(safe_name(design.name) + STEP_EXTENSION)
    return target.root.joinpath(*parts)


def sidecar_path(step: Path) -> Path:
    """Return the sidecar path for a STEP path. Desk.step has Desk.step.fusion.json."""
    return step.with_name(step.name + SIDECAR_SUFFIX)


def temp_path(final: Path, token: str) -> Path:
    """Return a hidden temporary path in the same folder as the final path.

    The PDM agent ignores names that start with a dot. The name keeps the
    final suffix, so Fusion does not add an extension to the STEP file.
    """
    return final.with_name("." + final.stem + ".pdmtmp-" + token + final.suffix)


def new_token() -> str:
    """Return a token that is unlikely to repeat between two exports."""
    return f"{os.getpid()}-{secrets.token_hex(4)}"


def is_read_only(path: Path) -> bool:
    """Return True when the file exists and has no owner write bit."""
    try:
        mode = os.stat(path).st_mode
    except FileNotFoundError:
        return False
    return not (mode & stat.S_IWRITE)


def plan_export(settings: Settings, design: DesignInfo, token: str | None = None) -> ExportPlan | Skipped:
    """Return the export plan, or a Skipped result when the design must not export.

    This function does not create folders. The finish_export function does.
    It does not read export_on_save. The add-in checks that setting first.
    """
    step = step_path(settings, design)
    if step is None:
        return Skipped(
            "unmapped",
            f'The Fusion project "{design.project}" has no project folder in the settings. '
            f'The add-in did not export "{design.name}".',
        )
    if settings.target == "pdm" and is_read_only(step):
        return Skipped(
            "read_only",
            f"{step} is read-only, so you do not hold its check-out. "
            "Check out the file in the PDM, then save again.",
            step,
        )
    return ExportPlan(step, sidecar_path(step), temp_path(step, token or new_token()))


def should_export_on_save(settings: Settings | None) -> bool:
    """Return True when the settings turn on export on save."""
    if settings is None:
        return False
    return settings.export_on_save


def sha256_file(path: Path) -> str:
    """Return the lower case SHA-256 hex digest of a file."""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            block = handle.read(_BLOCK_SIZE)
            if not block:
                break
            digest.update(block)
    return digest.hexdigest()


def _utc_stamp(moment: datetime) -> str:
    """Return the time in UTC. A naive time counts as UTC."""
    if moment.tzinfo is None:
        utc_moment = moment.replace(tzinfo=timezone.utc)
    else:
        utc_moment = moment.astimezone(timezone.utc)
    return utc_moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def build_sidecar(step_sha256: str, design: DesignInfo, exported_at: datetime, addin_version: str) -> dict[str, Any]:
    """Return the sidecar data for one export."""
    bodies = sorted(design.bodies, key=lambda body: (body.component, body.name))
    return {
        "format": SIDECAR_FORMAT,
        "step_sha256": step_sha256.lower(),
        "fusion_file_id": design.file_id,
        "fusion_version": design.version,
        "document_name": design.name,
        "fusion_project": design.project,
        "fusion_folder": "/".join(design.folder),
        "units": design.units,
        "bodies": [
            {
                "name": body.name,
                "component": body.component,
                "volume_cm3": body.volume_cm3,
                "box_cm": sorted(body.box_cm, reverse=True),
            }
            for body in bodies
        ],
        "exported_at": _utc_stamp(exported_at),
        "addin_version": addin_version,
    }


def sidecar_bytes(sidecar: dict[str, Any]) -> bytes:
    """Return the sidecar as UTF-8 JSON that ends with a new line."""
    text = json.dumps(sidecar, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
    return text.encode("utf-8")


def _remove_quietly(path: Path) -> None:
    """Remove a file if it exists. Ignore every error."""
    try:
        path.unlink()
    except OSError:
        pass


def write_atomic(path: Path, data: bytes, token: str | None = None) -> None:
    """Write the data to the path so a reader never sees a partial file.

    The data goes to a hidden temporary file first. Then os.replace moves it.
    On failure the temporary file is removed and the error is raised again.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = temp_path(path, token or new_token())
    try:
        with temp.open("wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temp, path)
    except BaseException:
        _remove_quietly(temp)
        raise


def _write_failure_message(path: Path, error: Exception) -> str:
    """Return the message for a failed write of the STEP file or its sidecar."""
    if isinstance(error, PermissionError):
        return (
            f"{path} could not be written: {error}. "
            "The file may be read-only or open in another program."
        )
    return f"{path} could not be written: {error}."


def _read_quietly(path: Path) -> bytes | None:
    """Return the bytes of a file, or None when it cannot be read."""
    try:
        return path.read_bytes()
    except OSError:
        return None


def _put_back_sidecar(path: Path, old: bytes | None) -> None:
    """Put the old sidecar back after a failed export. Ignore every error.

    With no old sidecar, the new one is removed. The sidecar then still
    matches the STEP file that stays in place.
    """
    if old is None:
        _remove_quietly(path)
        return
    try:
        write_atomic(path, old)
    except OSError:
        pass


def finish_export(plan: ExportPlan, design: DesignInfo, exported_at: datetime, addin_version: str) -> ExportResult:
    """Move the STEP file that Fusion wrote into place, with its sidecar.

    The sidecar is written first. When the agent sees the new STEP file,
    its sidecar already names the file's hash. If the STEP file cannot move
    into place, the old sidecar goes back.
    """
    temp = plan.temp_step_path
    if not temp.is_file() or temp.stat().st_size == 0:
        _remove_quietly(temp)
        raise ExportError(f"Fusion wrote no STEP file at {temp}.")
    old_sidecar = _read_quietly(plan.sidecar_path)
    sidecar_written = False
    try:
        failed = plan.step_path
        sha = sha256_file(temp)
        failed = plan.sidecar_path
        write_atomic(plan.sidecar_path, sidecar_bytes(build_sidecar(sha, design, exported_at, addin_version)))
        sidecar_written = True
        failed = plan.step_path
        os.replace(temp, plan.step_path)
    except Exception as error:
        _remove_quietly(temp)
        if sidecar_written:
            _put_back_sidecar(plan.sidecar_path, old_sidecar)
        raise ExportError(_write_failure_message(failed, error)) from error
    return ExportResult(plan.step_path, plan.sidecar_path, sha)


def discard_temp(plan: ExportPlan) -> None:
    """Remove the temporary STEP file. Ignore every error."""
    _remove_quietly(plan.temp_step_path)
