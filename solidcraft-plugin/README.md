# FoundryPDM panel for SolidCraft

This plugin adds a docked panel named FoundryPDM to SolidCraft. The panel has four buttons: Check out, Check in, Undo check-out and Get latest.

The plugin is not part of SolidCraft. It is a separate plugin for SolidCraft.

## What it does

A button press calls `doc.info`. It then adds one request to the key `requests` of the plugin's user settings. A request has these fields: `id`, `op`, `document_id`, `path`, `read_only`, `unsaved` and `at`.

The list keeps the last 20 requests. The ids increase by one for each request.

A settings write does not change the design. It adds no undo step.

The FoundryPDM agent (`apps/pdm-agent`) watches the settings file. It runs the same actions as its tray and Explorer menu: check-out, check-in, undo check-out and get-latest. When SolidCraft's control channel is on and the design is the active design, the agent shows the result in the panel. It uses the entry `show-status` for this. Otherwise, the agent shows the result in its tray notices and its log. For a design that was never saved, the agent finds the active design by its `document_id`, so the refusal shows in the panel too.

The plugin is optional. The agent works without it. The plugin has no network and no file access.

## The settings file

The plugin stores its requests in `<settings>/plugin-user-data/foundrypdm-panel.json`. The value of `<settings>` depends on the system:

- Windows: `%APPDATA%\SolidCraft\data`.
- macOS: `~/Library/Application Support/SolidCraft`.
- Linux: `$XDG_DATA_HOME/solidcraft`. When `XDG_DATA_HOME` is not set, the path is `~/.local/share/solidcraft`.

An absolute `SOLIDCRAFT_SETTINGS_DIR` replaces `<settings>`.

SolidCraft writes the file. The agent only reads it.

## Entries

| Entry | Effect | What it does |
|---|---|---|
| `checkout` | edit | Adds a Check out request. |
| `checkin` | edit | Adds a Check in request. |
| `undo-checkout` | edit | Adds an Undo check-out request. |
| `get-latest` | edit | Adds a Get latest request. |
| `show-status` | read | Shows the text `text` in the Result field of the panel. |
| `pending` | read | Returns `{requests, last_id}`: the stored requests and the last id. |
| `open-panel` | edit | Shows the panel. |
| `close-panel` | edit | Hides the panel. |

## Build

The build needs two tools:

- `rustup target add wasm32-unknown-unknown`
- `cargo install wasm-tools --locked`

The build makes two files: `foundrypdm-panel.zip`, which you install, and `foundrypdm-panel/foundrypdm-panel.wasm`. The zip holds `plugin.json`, `foundrypdm-panel.wasm` and `tests/` at its top level.

On Linux and macOS, run `./build.sh` in the `solidcraft-plugin` folder. The script prints the SHA-256 of the zip.

On Windows, run these steps in PowerShell in the `solidcraft-plugin` folder:

1. Run `cargo build --release --target wasm32-unknown-unknown`.
2. Run `$t = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "target" }`.
3. Run `wasm-tools component new "$t\wasm32-unknown-unknown\release\foundrypdm_panel.wasm" -o foundrypdm-panel\foundrypdm-panel.wasm`.
4. Run `tar -a -c -f foundrypdm-panel.zip -C foundrypdm-panel plugin.json foundrypdm-panel.wasm tests`. Windows 10 and later include `tar`. Do not use `Compress-Archive` of Windows PowerShell 5.1, because it can write `\` in the names of the files in `tests`.
5. Run `Get-FileHash foundrypdm-panel.zip -Algorithm SHA256`.

## Check and test

Caution: the check compiles the component into SolidCraft's cache folder. Before you run the check, set `LOCALAPPDATA` (Windows) or `XDG_CACHE_HOME` (Linux) to a folder for this run. This keeps a test profile apart from your own profile.

Run the check and the tests from the `solidcraft-plugin` folder:

```
solidcraft-cli plugin check foundrypdm-panel
solidcraft-cli plugin test foundrypdm-panel
```

To test the zip, run `solidcraft-cli plugin test foundrypdm-panel.zip`.

## Install in a SolidCraft window

1. Open Preferences, then Plugins, then Install plugin.
2. Pick `foundrypdm-panel.zip`.
3. Approve the `doc` command group. The plugin asks for no folder, no network and no design storage.
4. Open the panel with the `open-panel` entry, or with the window's panel menu.

## Install through the control channel

Send an `engine.execute` request with the `plugin.install` command.

1. Send a dry run: `{"command": "plugin.install", "params": {"path": "<full path of the zip>", "dry_run": true}}`. Keep `approval` and `archive` from the reply.
2. Install the plugin: `{"command": "plugin.install", "params": {"path": "<zip>", "approval": "<approval>", "archive": "<archive>", "approve": {"command_groups": ["doc"]}}}`. Add `"replace": true` to update an installed plugin.
3. Remove the plugin: `{"command": "plugin.remove", "params": {"id": "foundrypdm-panel"}}`.

The channel installs a `.zip` only, not a folder.

This PowerShell example sends the dry run. It sends one request line to the control port `$port`. It uses the token file in `$env:LOCALAPPDATA\SolidCraft\control`. The first line of a connection carries the token. Each request and reply is one JSON object per line.

```powershell
$port = 27991
$token = (Get-Content "$env:LOCALAPPDATA\SolidCraft\control\$port.token" -Raw).Trim()
$client = [Net.Sockets.TcpClient]::new("127.0.0.1", $port)
$stream = $client.GetStream()
$writer = [IO.StreamWriter]::new($stream); $reader = [IO.StreamReader]::new($stream)
$zip = (Resolve-Path foundrypdm-panel.zip).Path
$req = @{id = 1; token = $token; method = "engine.execute"; params = @{command = "plugin.install"; params = @{path = $zip; dry_run = $true}}}
$writer.WriteLine(($req | ConvertTo-Json -Depth 10 -Compress)); $writer.Flush()
$reply = $reader.ReadLine()
$reply
$client.Close()
```

Windows PowerShell 5.1 cannot read this reply with `ConvertFrom-Json`, because the reply has an empty key. Take `approval` and `archive` from the text:

```powershell
$approval = [regex]::Match($reply, '"approval"\s*:\s*"([0-9a-f]{64})"').Groups[1].Value
$archive = [regex]::Match($reply, '"archive"\s*:\s*"([0-9a-f]{64})"').Groups[1].Value
```

Compare both values with the reply text before you send the install.

## The agent

- The agent reads the setting `solidcraft_panel` in its configuration file (TOML). The default is `true`. Set `solidcraft_panel = false` to turn the watch off.
- The watch runs only in the always-running agent (`pdm-agent serve`). One-shot commands do not run the watch.
- The agent keeps the last request id that it handled in `solidcraft-panel.json` in its data folder. The data folder is `PDM_AGENT_DATA_DIR`. When that is not set, it is `%LOCALAPPDATA%\pdm-agent` on Windows.
- At its very first start, the agent takes the newest id in the file as handled. So it runs no request that was made before it was set up.
- After that, a request made while the agent is stopped is handled at its next start, if it is at most 120 s old. The agent does not run an older request. It shows why, so that the user can press the button again.
- The agent saves the last id before it runs a request. So a request runs at most once. If the agent cannot save the id, it does not run the request and shows why.
- A missing settings file means that the plugin is not installed. The agent reports no error.

The agent refuses a request in these cases:

- The design was never saved. It has no path.
- The request is more than 120 s old, or it has no time.
- The request is a check-in, and the design has changes that are not saved.
- The design is outside the PDM folder.
- The request is unknown.

The agent finds the item by the path. It never finds the item by `document_id`.

The agent runs the same actions, with the same questions, as its tray and Explorer menu:

- A check-in needs to know that the design is saved. With the control channel on, the agent asks SolidCraft. Without the channel, the agent asks the user to confirm, as for a check-in from the tray. An agent with no tray (`--no-tray` on a system with no desktop) cannot ask, so it refuses the check-in.
- An undo check-out of a changed design asks the user before it discards the changes.
- Get latest of a newer version, and an undo check-out that discards changes, replace the file. The agent refuses both while a program has the design open, as it does for the tray. Close the design in SolidCraft first, then use the tray or the Explorer menu.

## Test with a development server

This test needs no network and no sign-in. It uses these folders and files:

- `<C>`: a configuration file.
- `<R>`: the PDM folder.
- `<D>`: an empty folder for the development server.
- `<O>`: another empty folder.

1. Create `<C>` with this content:

   ```toml
   solidcraft_panel = true

   [[connector]]
   id = "solidcraft"
   kind = "solidcraft"
   ```

2. Start the agent: `pdm-agent --config <C> --root <R> --dev-server <D> serve`. Add `--no-tray` for no tray icon. Start the agent in a shell with every one of these variables that the SolidCraft window has: `SOLIDCRAFT_SETTINGS_DIR`, `APPDATA` and `LOCALAPPDATA` (on Linux: `SOLIDCRAFT_SETTINGS_DIR` and `XDG_DATA_HOME`). The agent then reads the settings file and the control folder of that window. The agent's log has the line "the SolidCraft panel watch reads <file>". Check that `<file>` is the settings file of the window.
3. While the agent runs, the command line cannot open `<R>`, because the agent holds it. Add a design through the running agent: `pdm-agent action add <R>\Job\box.sc`. Other actions are `pdm-agent action checkout|checkin|undo-checkout|get <file>`. Run `action`, `agent-status` and `stop` with the same `LOCALAPPDATA` (or `PDM_AGENT_DATA_DIR`) as the agent, because they find the agent through its data folder.
   - The agent adds a SolidCraft design only when no program has it open, because it writes the design properties into the file. Close the design in SolidCraft, add it, then open it again. With `design_properties = false` in `<C>`, the agent adds an open design.
4. List the items and their check-outs: `pdm-agent --config <C> --root <O> --dev-server <D> items`. This command reads the development server only. `<O>` is a separate folder, because the agent holds `<R>`.
5. With no agent running, add a file and list the items: `pdm-agent --config <C> --root <R> --dev-server <D> add <file>`, then `pdm-agent --config <C> --root <R> --dev-server <D> items`.
6. Run `pdm-agent agent-status` to show the state of the agent and its notices. The log is `agent.log` in the agent's data folder.

## License

MIT. See `LICENSE` in the repo root.
