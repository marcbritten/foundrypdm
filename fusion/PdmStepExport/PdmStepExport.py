"""Fusion add-in that exports the active design as a STEP file and a sidecar file.

The add-in runs on each save. It makes no network calls.
The logic lives in pdm_export_core.py. This file only talks to Fusion.
"""

from __future__ import annotations

import datetime
import os
import pathlib
import sys
import time
import traceback
from typing import Any

import adsk.core
import adsk.fusion

try:
    from . import pdm_export_core as core
except ImportError:
    import pdm_export_core as core

ADDIN_VERSION = "0.1.0"
CMD_EXPORT_ID = "PdmStepExport_ExportNow"
CMD_TOGGLE_ID = "PdmStepExport_ExportOnSave"
PANEL_ID = "SolidScriptsAddinsPanel"
DIALOG_TITLE = "PDM STEP export"

_app: Any = None
_ui: Any = None
_handlers: list[Any] = []
_notice = core.SettingsNotice()


def settings_file() -> pathlib.Path:
    """Return the path of the settings file for this user."""
    return core.default_settings_path(os.environ, sys.platform, pathlib.Path.home())


def _log(text: str) -> None:
    """Write a line to the Fusion log. Older Fusion versions have no log."""
    try:
        _app.log(f"PdmStepExport: {text}")
    except Exception:
        pass


def _show_traceback() -> None:
    """Show the current error in a message box and in the log."""
    text = traceback.format_exc()
    _log(text)
    try:
        _ui.messageBox(text, DIALOG_TITLE)
    except Exception:
        pass


def read_settings(explicit: bool) -> core.Settings | None:
    """Return the settings, or None when the settings file is wrong.

    The error goes to the log. core.SettingsNotice decides when it also
    appears in a message box.
    """
    try:
        settings = core.load_settings(settings_file())
    except core.SettingsError as error:
        _log(str(error))
        if _notice.should_show(error, explicit):
            _ui.messageBox(str(error), DIALOG_TITLE)
        return None
    _notice.read_ok()
    return settings


def _design_of(doc: Any) -> Any:
    """Return the Fusion design of a document, or None when it is not a design."""
    return adsk.fusion.Design.cast(doc.products.itemByProductType("DesignProductType"))


def _body_info(body: adsk.fusion.BRepBody, component: str) -> core.BodyInfo:
    """Return the size and volume of one body."""
    try:
        box = body.orientedMinimumBoundingBox
        sizes = sorted((box.length, box.width, box.height), reverse=True)
        box_cm = (sizes[0], sizes[1], sizes[2])
    except Exception:
        box_cm = (0.0, 0.0, 0.0)
    return core.BodyInfo(
        name=body.name,
        component=component,
        volume_cm3=body.volume,
        box_cm=box_cm,
    )


def design_info(doc: Any) -> core.DesignInfo | None:
    """Return the design data for a saved Fusion document.

    Return None when the document is not a design or was never saved to a project.
    """
    design = _design_of(doc)
    if design is None:
        return None
    data_file = doc.dataFile
    if data_file is None:
        return None

    folders: list[str] = []
    folder = data_file.parentFolder
    while folder is not None and not folder.isRoot:
        folders.append(folder.name)
        folder = folder.parentFolder
    folders.reverse()

    bodies: list[core.BodyInfo] = []
    for body in design.rootComponent.bRepBodies:
        if body.isVisible:
            bodies.append(_body_info(body, ""))
    for occurrence in design.rootComponent.allOccurrences:
        for body in occurrence.bRepBodies:
            if body.isVisible:
                bodies.append(_body_info(body, occurrence.fullPathName))

    return core.DesignInfo(
        file_id=data_file.id,
        version=data_file.versionNumber,
        name=data_file.name,
        project=data_file.parentProject.name,
        folder=tuple(folders),
        units=design.unitsManager.defaultLengthUnits,
        bodies=tuple(bodies),
    )


def export_document(doc: Any, interactive: bool) -> None:
    """Export the document's design to the mapped folder.

    Interactive calls show their messages. Calls from a save show only
    the messages that the designer must see.
    """
    settings = read_settings(explicit=interactive)
    if settings is None:
        return

    info = design_info(doc)
    if info is None:
        if interactive:
            _ui.messageBox(
                "Save the design to a Fusion project first. Then click Export to PDM again.",
                DIALOG_TITLE,
            )
        return

    plan = core.plan_export(settings, info)
    if isinstance(plan, core.Skipped):
        _log(plan.message)
        if plan.reason == "read_only" or (plan.reason == "unmapped" and interactive):
            _ui.messageBox(plan.message, DIALOG_TITLE)
        return

    design = _design_of(doc)
    started = time.perf_counter()
    try:
        plan.temp_step_path.parent.mkdir(parents=True, exist_ok=True)
        options = design.exportManager.createSTEPExportOptions(str(plan.temp_step_path), design.rootComponent)
        ok = design.exportManager.execute(options)
        failure = "" if ok else "Fusion reported an error."
    except Exception as error:
        ok = False
        failure = str(error)
    if not ok:
        core.discard_temp(plan)
        _ui.messageBox(f"Fusion could not export {plan.step_path}: {failure}", DIALOG_TITLE)
        return

    try:
        result = core.finish_export(
            plan,
            info,
            datetime.datetime.now(datetime.timezone.utc),
            ADDIN_VERSION,
        )
    except core.ExportError as error:
        _ui.messageBox(str(error), DIALOG_TITLE)
        return

    # The time and the Fusion version answer probe P5 in the Text Commands window.
    seconds = time.perf_counter() - started
    _log(f"exported {result.step_path} (Fusion version {info.version}, {len(info.bodies)} bodies, {seconds:.1f} s)")
    if interactive:
        _ui.messageBox(f"Exported {result.step_path}", DIALOG_TITLE)


class SavedHandler(adsk.core.DocumentEventHandler):
    """Export the design each time the designer saves it, when the setting is on."""

    def notify(self, args: adsk.core.DocumentEventArgs) -> None:
        try:
            if core.should_export_on_save(read_settings(explicit=False)):
                export_document(args.document, interactive=False)
        except Exception:
            _show_traceback()


class ExportExecuteHandler(adsk.core.CommandEventHandler):
    """Run the Export to PDM command for the active document."""

    def notify(self, args: adsk.core.CommandEventArgs) -> None:
        try:
            export_document(_app.activeDocument, interactive=True)
        except Exception:
            _show_traceback()


class ExportCreatedHandler(adsk.core.CommandCreatedEventHandler):
    """Connect the execute handler when Fusion creates the export command."""

    def notify(self, args: adsk.core.CommandCreatedEventArgs) -> None:
        try:
            handler = ExportExecuteHandler()
            args.command.execute.add(handler)
            _handlers.append(handler)
        except Exception:
            _show_traceback()


class ToggleExecuteHandler(adsk.core.CommandEventHandler):
    """Save the checkbox state to the settings file."""

    def notify(self, args: adsk.core.CommandEventArgs) -> None:
        try:
            control = _ui.commandDefinitions.itemById(CMD_TOGGLE_ID).controlDefinition
            checked = adsk.core.CheckBoxControlDefinition.cast(control).isChecked
            core.set_export_on_save(settings_file(), checked)
        except Exception as error:
            _ui.messageBox(f"The setting could not be saved: {error}", DIALOG_TITLE)


class ToggleCreatedHandler(adsk.core.CommandCreatedEventHandler):
    """Connect the toggle handler when Fusion creates the checkbox command."""

    def notify(self, args: adsk.core.CommandCreatedEventArgs) -> None:
        try:
            handler = ToggleExecuteHandler()
            args.command.execute.add(handler)
            _handlers.append(handler)
        except Exception:
            _show_traceback()


def run(context: Any) -> None:
    """Start the add-in. Create the commands, the panel controls and the save handler."""
    global _app, _ui
    try:
        _app = adsk.core.Application.get()
        _ui = _app.userInterface

        export_def = _ui.commandDefinitions.itemById(CMD_EXPORT_ID)
        if export_def is None:
            export_def = _ui.commandDefinitions.addButtonDefinition(
                CMD_EXPORT_ID,
                "Export to PDM",
                "Export the active design as a STEP file and a sidecar file into the mapped folder.",
            )
        export_created = ExportCreatedHandler()
        export_def.commandCreated.add(export_created)
        _handlers.append(export_created)

        initial = core.should_export_on_save(read_settings(explicit=False))
        toggle_def = _ui.commandDefinitions.itemById(CMD_TOGGLE_ID)
        if toggle_def is None:
            toggle_def = _ui.commandDefinitions.addCheckBoxDefinition(
                CMD_TOGGLE_ID,
                "Export to PDM on save",
                "Export a STEP file each time you save the design.",
                initial,
            )
        toggle_created = ToggleCreatedHandler()
        toggle_def.commandCreated.add(toggle_created)
        _handlers.append(toggle_created)

        panel = _ui.allToolbarPanels.itemById(PANEL_ID)
        for definition in (export_def, toggle_def):
            if panel.controls.itemById(definition.id) is None:
                panel.controls.addCommand(definition)

        on_saved = SavedHandler()
        _app.documentSaved.add(on_saved)
        _handlers.append(on_saved)
    except Exception:
        _show_traceback()


def stop(context: Any) -> None:
    """Stop the add-in. Remove the handler, the panel controls and the commands."""
    try:
        for handler in list(_handlers):
            if isinstance(handler, SavedHandler):
                _app.documentSaved.remove(handler)

        panel = _ui.allToolbarPanels.itemById(PANEL_ID)
        for cmd_id in (CMD_EXPORT_ID, CMD_TOGGLE_ID):
            if panel is not None:
                control = panel.controls.itemById(cmd_id)
                if control is not None:
                    control.deleteMe()
            definition = _ui.commandDefinitions.itemById(cmd_id)
            if definition is not None:
                definition.deleteMe()
        _handlers.clear()
    except Exception:
        _log(traceback.format_exc())
