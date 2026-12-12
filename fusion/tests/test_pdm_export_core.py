"""Tests for the PDM STEP export core. Standard library only."""

from __future__ import annotations

import ast
import copy
import dataclasses
import hashlib
import json
import os
import stat
import sys
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "PdmStepExport"))
import pdm_export_core as core  # noqa: E402

ADDIN_DIR = Path(__file__).resolve().parents[1] / "PdmStepExport"
EXAMPLE_SETTINGS = ADDIN_DIR / "settings.example.json"
MANIFEST = ADDIN_DIR / "PdmStepExport.manifest"
ADDIN_FILE = ADDIN_DIR / "PdmStepExport.py"
CORE_FILE = ADDIN_DIR / "pdm_export_core.py"

BANNED_MODULES = {"socket", "http", "urllib", "requests", "importlib"}
PROJECT = "Desk Project"
JOB_FOLDER = "Desks"
SUB_PATH = ("CAD", "Exports")
NOW = datetime(2026, 12, 9, 14, 5, 0, tzinfo=timezone.utc)
ADDIN_VERSION = "0.1.0"


def module_names(source: str) -> list[str]:
    """Return every module name that the source imports."""
    names: list[str] = []
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            names.extend(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module and node.level == 0:
            names.append(node.module)
    return names


def scan_source(source: str) -> list[str]:
    """Return the banned imports and __import__ calls found in the source."""
    problems = [name for name in module_names(source) if name.split(".")[0] in BANNED_MODULES]
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == "__import__":
            problems.append("__import__")
    return problems


def target(root: Path, sub_path: tuple[str, ...] = (), fusion_folders: bool = False) -> core.TargetSettings:
    """Return target settings for a test root."""
    return core.TargetSettings(root=root, sub_path=sub_path, fusion_folders=fusion_folders)


def build_settings(targets: dict[str, core.TargetSettings], active: str, export_on_save: bool = True) -> core.Settings:
    """Return settings that map the test project to its job folder."""
    return core.Settings(
        target=active,
        export_on_save=export_on_save,
        projects={PROJECT: JOB_FOLDER},
        targets=targets,
    )


def make_design(folder: tuple[str, ...] = (), name: str = "Desk", bodies: tuple[core.BodyInfo, ...] = ()) -> core.DesignInfo:
    """Return a test design in the test project."""
    return core.DesignInfo(
        file_id="file-0001",
        version=3,
        name=name,
        project=PROJECT,
        folder=folder,
        units="mm",
        bodies=bodies,
    )


def run_export(settings: core.Settings, payload: bytes, design: core.DesignInfo | None = None) -> core.ExportResult:
    """Plan an export, write the bytes as Fusion would, and finish the export."""
    the_design = design or make_design()
    plan = core.plan_export(settings, the_design, token="ab12")
    if not isinstance(plan, core.ExportPlan):
        raise AssertionError(f"Expected an export plan, got {plan!r}")
    plan.temp_step_path.parent.mkdir(parents=True, exist_ok=True)
    plan.temp_step_path.write_bytes(payload)
    return core.finish_export(plan, the_design, NOW, ADDIN_VERSION)


class ExportCoreTests(unittest.TestCase):
    """Tests for pdm_export_core."""

    def test_no_network_imports(self) -> None:
        for path in (ADDIN_FILE, CORE_FILE):
            with self.subTest(file=path.name):
                self.assertEqual(scan_source(path.read_text(encoding="utf-8")), [])
        core_imports = module_names(CORE_FILE.read_text(encoding="utf-8"))
        self.assertNotIn("adsk", [name.split(".")[0] for name in core_imports])

        self.assertIn("urllib.request", scan_source("import urllib.request"))
        self.assertIn("http", scan_source("from http import client"))
        self.assertIn("socket", scan_source("import socket"))
        self.assertIn("requests", scan_source("import requests"))
        self.assertIn("__import__", scan_source('__import__("socket")'))

    def test_export_writes_the_folder_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            jobs = Path(tmp) / "jobs"
            settings = build_settings({"share": target(jobs, SUB_PATH)}, "share")
            design = make_design()
            plan = core.plan_export(settings, design, token="ab12")
            self.assertIsInstance(plan, core.ExportPlan)
            plan.temp_step_path.parent.mkdir(parents=True, exist_ok=True)
            payload = b"STEP test bytes"
            plan.temp_step_path.write_bytes(payload)

            result = core.finish_export(plan, design, NOW, ADDIN_VERSION)

            folder = jobs / JOB_FOLDER / "CAD" / "Exports"
            step = folder / "Desk.step"
            sidecar = folder / "Desk.step.fusion.json"
            self.assertEqual(result.step_path, step)
            self.assertEqual(result.sidecar_path, sidecar)
            self.assertEqual(step.read_bytes(), payload)
            data = json.loads(sidecar.read_text(encoding="utf-8"))
            self.assertEqual(data["step_sha256"], hashlib.sha256(payload).hexdigest())
            self.assertEqual(sorted(path.name for path in folder.iterdir()), ["Desk.step", "Desk.step.fusion.json"])

    def test_a_target_change_sends_the_next_export_to_the_new_folder(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            jobs = Path(tmp) / "jobs"
            pdm_root = Path(tmp) / "pdm"
            targets = {"share": target(jobs, SUB_PATH), "pdm": target(pdm_root, SUB_PATH)}
            settings = build_settings(targets, "share")
            first = run_export(settings, b"first bytes")
            first_sidecar_before = first.sidecar_path.read_bytes()

            pdm_settings = dataclasses.replace(settings, target="pdm")
            second = run_export(pdm_settings, b"second bytes")

            self.assertTrue(second.step_path.is_relative_to(pdm_root))
            self.assertEqual(second.step_path.relative_to(pdm_root), first.step_path.relative_to(jobs))
            self.assertEqual(second.step_path.read_bytes(), b"second bytes")
            self.assertEqual(first.step_path.read_bytes(), b"first bytes")
            self.assertEqual(first.sidecar_path.read_bytes(), first_sidecar_before)

    def test_pdm_path_uses_fusion_folders(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "pdm"
            settings = build_settings({"pdm": target(root, (), True)}, "pdm")
            design = make_design(folder=("Tables", "Top: v2?"))
            plan = core.plan_export(settings, design, token="ab12")
            self.assertIsInstance(plan, core.ExportPlan)
            self.assertEqual(plan.step_path, root / JOB_FOLDER / "Tables" / "Top_ v2_" / "Desk.step")

    def test_unmapped_project_is_not_exported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "jobs"
            settings = build_settings({"share": target(root)}, "share")
            design = core.DesignInfo(
                file_id="file-0002",
                version=1,
                name="Desk",
                project="Other Project",
                folder=(),
                units="mm",
                bodies=(),
            )
            result = core.plan_export(settings, design, token="ab12")
            self.assertIsInstance(result, core.Skipped)
            self.assertEqual(result.reason, "unmapped")
            self.assertIn("Other Project", result.message)
            self.assertFalse(root.exists())

    def test_read_only_rule_applies_to_pdm_target_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "jobs"
            step = root / JOB_FOLDER / "CAD" / "Exports" / "Desk.step"
            step.parent.mkdir(parents=True)
            step.write_bytes(b"checked in")
            os.chmod(step, stat.S_IREAD)
            try:
                pdm_settings = build_settings({"pdm": target(root, SUB_PATH)}, "pdm")
                skipped = core.plan_export(pdm_settings, make_design(), token="ab12")
                self.assertIsInstance(skipped, core.Skipped)
                self.assertEqual(skipped.reason, "read_only")
                self.assertEqual(skipped.path, step)
                self.assertIn(str(step), skipped.message)

                share_settings = build_settings({"share": target(root, SUB_PATH)}, "share")
                plan = core.plan_export(share_settings, make_design(), token="ab12")
                self.assertIsInstance(plan, core.ExportPlan)
            finally:
                os.chmod(step, stat.S_IREAD | stat.S_IWRITE)

    def test_new_file_in_pdm_target_is_exported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "pdm"
            settings = build_settings({"pdm": target(root, SUB_PATH)}, "pdm")
            plan = core.plan_export(settings, make_design(), token="ab12")
            self.assertIsInstance(plan, core.ExportPlan)
            self.assertFalse(root.exists())

    def test_sidecar_fields(self) -> None:
        bodies = (
            core.BodyInfo(name="Top", component="Desk:1", volume_cm3=2.5, box_cm=(1.0, 3.0, 2.0)),
            core.BodyInfo(name="Base", component="", volume_cm3=1.0, box_cm=(0.5, 4.0, 1.0)),
        )
        design = make_design(folder=("Tables", "Lobby"), bodies=bodies)
        aware = core.build_sidecar("A" * 64, design, datetime(2026, 12, 9, 14, 5, 0, tzinfo=timezone.utc), ADDIN_VERSION)
        naive = core.build_sidecar("a" * 64, design, datetime(2026, 12, 9, 14, 5, 0), ADDIN_VERSION)

        expected_keys = {
            "format",
            "step_sha256",
            "fusion_file_id",
            "fusion_version",
            "document_name",
            "fusion_project",
            "fusion_folder",
            "units",
            "bodies",
            "exported_at",
            "addin_version",
        }
        self.assertEqual(set(aware), expected_keys)
        self.assertEqual(aware["format"], "pdm-fusion-sidecar/1")
        self.assertEqual(aware["step_sha256"], "a" * 64)
        self.assertEqual(aware["fusion_folder"], "Tables/Lobby")
        self.assertEqual(aware["exported_at"], "2026-12-09T14:05:00Z")
        self.assertEqual(naive["exported_at"], "2026-12-09T14:05:00Z")
        self.assertEqual(
            aware["bodies"],
            [
                {"name": "Base", "component": "", "volume_cm3": 1.0, "box_cm": [4.0, 1.0, 0.5]},
                {"name": "Top", "component": "Desk:1", "volume_cm3": 2.5, "box_cm": [3.0, 2.0, 1.0]},
            ],
        )
        data = core.sidecar_bytes(aware)
        self.assertTrue(data.endswith(b"\n"))
        self.assertEqual(json.loads(data.decode("utf-8")), aware)

    def test_write_atomic_replaces_and_leaves_no_temp(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "sub" / "Desk.step.fusion.json"
            core.write_atomic(path, b"one", token="t1")
            core.write_atomic(path, b"two", token="t2")
            self.assertEqual(path.read_bytes(), b"two")
            self.assertEqual([item.name for item in path.parent.iterdir()], [path.name])

            with patch.object(core.os, "replace", side_effect=OSError("disk failed")):
                with self.assertRaises(OSError):
                    core.write_atomic(path, b"three", token="t3")
            self.assertEqual(path.read_bytes(), b"two")
            self.assertEqual([item.name for item in path.parent.iterdir()], [path.name])

    def test_finish_export_failure_removes_temp(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "jobs"
            settings = build_settings({"share": target(root, SUB_PATH)}, "share")
            design = make_design()
            plan = core.plan_export(settings, design, token="ab12")
            self.assertIsInstance(plan, core.ExportPlan)
            plan.temp_step_path.parent.mkdir(parents=True, exist_ok=True)
            plan.temp_step_path.write_bytes(b"step bytes")

            real_replace = os.replace

            def fail_step_rename(source, destination):
                if Path(destination) == plan.step_path:
                    raise PermissionError(13, "Access is denied")
                return real_replace(source, destination)

            with patch.object(core.os, "replace", side_effect=fail_step_rename):
                with self.assertRaises(core.ExportError) as context:
                    core.finish_export(plan, design, NOW, ADDIN_VERSION)

            message = str(context.exception)
            self.assertIn("could not be written", message)
            self.assertIn("read-only or open in another program", message)
            self.assertFalse(plan.temp_step_path.exists())
            self.assertFalse(plan.sidecar_path.exists(), "no sidecar was there before, so none stays")

    def test_finish_export_failure_puts_the_old_sidecar_back(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "jobs"
            settings = build_settings({"share": target(root, SUB_PATH)}, "share")
            design = make_design()
            first = run_export(settings, b"first bytes")
            old_sidecar = first.sidecar_path.read_bytes()

            plan = core.plan_export(settings, design, token="cd34")
            self.assertIsInstance(plan, core.ExportPlan)
            plan.temp_step_path.write_bytes(b"second bytes")
            real_replace = os.replace

            def fail_step_rename(source, destination):
                if Path(destination) == plan.step_path:
                    raise PermissionError(13, "Access is denied")
                return real_replace(source, destination)

            with patch.object(core.os, "replace", side_effect=fail_step_rename):
                with self.assertRaises(core.ExportError):
                    core.finish_export(plan, design, NOW, ADDIN_VERSION)

            self.assertEqual(plan.step_path.read_bytes(), b"first bytes")
            self.assertEqual(plan.sidecar_path.read_bytes(), old_sidecar, "the sidecar still matches the STEP file in place")
            self.assertEqual(sorted(p.name for p in plan.step_path.parent.iterdir()), ["Desk.step", "Desk.step.fusion.json"])

    def test_finish_export_names_the_sidecar_when_its_write_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "jobs"
            settings = build_settings({"share": target(root, SUB_PATH)}, "share")
            design = make_design()
            plan = core.plan_export(settings, design, token="ab12")
            self.assertIsInstance(plan, core.ExportPlan)
            plan.temp_step_path.parent.mkdir(parents=True, exist_ok=True)
            plan.temp_step_path.write_bytes(b"step bytes")

            real_replace = os.replace

            def fail_sidecar_rename(source, destination):
                if Path(destination) == plan.sidecar_path:
                    raise OSError("disk failed")
                return real_replace(source, destination)

            with patch.object(core.os, "replace", side_effect=fail_sidecar_rename):
                with self.assertRaises(core.ExportError) as context:
                    core.finish_export(plan, design, NOW, ADDIN_VERSION)

            self.assertTrue(str(context.exception).startswith(str(plan.sidecar_path) + " could not be written"))
            self.assertFalse(plan.step_path.exists())
            self.assertFalse(plan.temp_step_path.exists())
            self.assertFalse(plan.sidecar_path.exists())

    def test_finish_export_refuses_missing_or_empty_temp(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "jobs"
            settings = build_settings({"share": target(root, SUB_PATH)}, "share")
            design = make_design()
            plan = core.plan_export(settings, design, token="ab12")
            self.assertIsInstance(plan, core.ExportPlan)

            with self.assertRaises(core.ExportError):
                core.finish_export(plan, design, NOW, ADDIN_VERSION)

            plan.temp_step_path.parent.mkdir(parents=True, exist_ok=True)
            plan.temp_step_path.write_bytes(b"")
            with self.assertRaises(core.ExportError):
                core.finish_export(plan, design, NOW, ADDIN_VERSION)
            self.assertFalse(plan.temp_step_path.exists(), "the empty temp file is removed")

    def test_temp_names_are_hidden_and_keep_the_extension(self) -> None:
        step_temp = core.temp_path(Path("/x/Desk.step"), "ab12")
        self.assertEqual(step_temp, Path("/x/.Desk.pdmtmp-ab12.step"))
        sidecar_temp = core.temp_path(Path("/x/Desk.step.fusion.json"), "ab12")
        self.assertEqual(sidecar_temp, Path("/x/.Desk.step.fusion.pdmtmp-ab12.json"))
        self.assertTrue(step_temp.name.startswith("."))
        self.assertTrue(sidecar_temp.name.startswith("."))

    def test_safe_name(self) -> None:
        self.assertEqual(core.safe_name('a<b>c:d"e/f\\g|h?i*j'), "a_b_c_d_e_f_g_h_i_j")
        self.assertEqual(core.safe_name("Top. "), "Top")
        self.assertEqual(core.safe_name(""), "_")
        self.assertEqual(core.safe_name("CON"), "CON_")
        self.assertEqual(core.safe_name("com1.step"), "com1_.step")
        self.assertEqual(core.safe_name("Tab\x01le"), "Tab_le")

    def test_settings_parse_and_errors(self) -> None:
        raw = json.loads(EXAMPLE_SETTINGS.read_text(encoding="utf-8"))
        settings = core.parse_settings(raw, EXAMPLE_SETTINGS)
        self.assertEqual(settings.target, "pdm")
        self.assertTrue(settings.export_on_save)
        self.assertEqual(settings.projects, {PROJECT: JOB_FOLDER})
        self.assertEqual(settings.targets["share"].sub_path, ("CAD", "Exports"))

        def without_pdm_entry(obj: dict) -> None:
            del obj["targets"]["pdm"]

        def bad_target(obj: dict) -> None:
            obj["target"] = "cloud"

        def relative_root(obj: dict) -> None:
            obj["targets"]["pdm"]["root"] = "PDM"

        def parent_sub_path(obj: dict) -> None:
            obj["targets"]["share"]["sub_path"] = "../x"

        def slash_project(obj: dict) -> None:
            obj["projects"][PROJECT] = "a/b"

        def unknown_key(obj: dict) -> None:
            obj["targt"] = "pdm"

        def text_flag(obj: dict) -> None:
            obj["export_on_save"] = "yes"

        cases = [
            (bad_target, "target"),
            (without_pdm_entry, "targets"),
            (relative_root, "root"),
            (parent_sub_path, "sub_path"),
            (slash_project, PROJECT),
            (unknown_key, "targt"),
            (text_flag, "export_on_save"),
        ]
        for mutate, key_text in cases:
            with self.subTest(case=mutate.__name__):
                obj = copy.deepcopy(raw)
                mutate(obj)
                with self.assertRaises(core.SettingsError) as context:
                    core.parse_settings(obj, EXAMPLE_SETTINGS)
                self.assertIn(key_text, str(context.exception))

        accepted = copy.deepcopy(raw)
        accepted["targets"]["share"]["root"] = "//fileserver/Jobs"
        accepted["targets"]["pdm"]["root"] = "C:/PDM"
        core.parse_settings(accepted)

    def test_missing_settings_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "missing" / "settings.json"
            with self.assertRaises(core.SettingsError) as context:
                core.load_settings(path)
            self.assertIn(str(path), str(context.exception))
            self.assertIsInstance(context.exception, core.MissingSettingsError)

    def test_settings_file_with_a_byte_order_mark(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "settings.json"
            text = EXAMPLE_SETTINGS.read_text(encoding="utf-8")
            path.write_bytes(b"\xef\xbb\xbf" + text.encode("utf-8"))
            self.assertEqual(core.load_settings(path).target, "pdm")

    def test_settings_file_that_is_not_utf8(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "settings.json"
            path.write_bytes(b'{"target": "\xff"}')
            with self.assertRaises(core.SettingsError) as context:
                core.load_settings(path)
            self.assertIn("is not UTF-8 text", str(context.exception))

    def test_set_export_on_save_keeps_other_keys(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "settings.json"
            path.write_text(EXAMPLE_SETTINGS.read_text(encoding="utf-8"), encoding="utf-8")
            before = json.loads(path.read_text(encoding="utf-8"))

            core.set_export_on_save(path, False)

            after = json.loads(path.read_text(encoding="utf-8"))
            self.assertIs(after["export_on_save"], False)
            self.assertEqual(
                {key: value for key, value in before.items() if key != "export_on_save"},
                {key: value for key, value in after.items() if key != "export_on_save"},
            )
            self.assertFalse(core.load_settings(path).export_on_save)

    def test_default_settings_path(self) -> None:
        home = Path("/home/tester")
        override = "/custom/PdmStepExport/settings.json"
        self.assertEqual(
            core.default_settings_path({core.SETTINGS_ENV: override, "APPDATA": "C:/AppData"}, "win32", home),
            Path(override),
        )
        self.assertEqual(
            core.default_settings_path({core.SETTINGS_ENV: ""}, "linux", home),
            home / ".config" / "PdmStepExport" / "settings.json",
        )
        self.assertEqual(
            core.default_settings_path({"APPDATA": "C:/AppData/Roaming"}, "win32", home),
            Path("C:/AppData/Roaming") / "PdmStepExport" / "settings.json",
        )
        self.assertEqual(
            core.default_settings_path({}, "win32", home),
            home / "AppData" / "Roaming" / "PdmStepExport" / "settings.json",
        )
        self.assertEqual(
            core.default_settings_path({}, "darwin", home),
            home / "Library" / "Application Support" / "PdmStepExport" / "settings.json",
        )
        self.assertEqual(
            core.default_settings_path({}, "linux", home),
            home / ".config" / "PdmStepExport" / "settings.json",
        )

    def test_should_export_on_save(self) -> None:
        self.assertFalse(core.should_export_on_save(None))
        off = build_settings({"share": target(Path("/x"))}, "share", export_on_save=False)
        on = build_settings({"share": target(Path("/x"))}, "share", export_on_save=True)
        self.assertFalse(core.should_export_on_save(off))
        self.assertTrue(core.should_export_on_save(on))

    def test_settings_notice_rule(self) -> None:
        notice = core.SettingsNotice()
        e1 = core.SettingsError("a: unknown key x")
        self.assertTrue(notice.should_show(e1, explicit=False))
        self.assertFalse(notice.should_show(e1, explicit=False))
        self.assertTrue(notice.should_show(e1, explicit=True))
        e2 = core.SettingsError("b: wrong value")
        self.assertTrue(notice.should_show(e2, explicit=False))
        notice.read_ok()
        self.assertTrue(notice.should_show(e1, explicit=False))
        missing = core.MissingSettingsError("No settings file")
        self.assertFalse(notice.should_show(missing, explicit=False))
        self.assertTrue(notice.should_show(missing, explicit=True))

    def test_manifest_matches_addin_version(self) -> None:
        manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
        self.assertEqual(manifest["type"], "addin")
        self.assertIs(manifest["runOnStartup"], True)
        self.assertEqual(manifest["supportedOS"], "windows|mac")
        version_line = f'ADDIN_VERSION = "{manifest["version"]}"'
        self.assertIn(version_line, ADDIN_FILE.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
