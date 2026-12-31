# pdm-agent (working name)

The local PDM agent. There is one for each signed-in user on each PC, and it is the only part of the PDM that talks to the PDM server.

The CAD, CAM and other programs it works with see only local files, their own command-line tools and their own local channels.

This is an independent project. It is not part of, or endorsed by, SolidCraft, CamCraft or Autodesk.

## Connectors: any program, by configuration

The agent works with programs through **connectors**, set up in a TOML file. The example is `agent.example.toml` in this folder (`apps/pdm-agent/agent.example.toml` from the repo root).
- **What a connector declares:** the file types it handles, and the operations it can do right now: open, open read-only, list open documents, export, item id, CAM job steps and so on.
- **How the agent uses that:** only what a connector offers. A program with no channel, or with its channel off, narrows what the agent does. It never breaks check-in or check-out.

| Kind | What it is | State |
|---|---|---|
| `solidcraft` | Built in. Uses the control channel when on, launches `solidcraft <file>` when off, and reads SolidCraft's lock files | Works |
| `files` | Any file type, opened with its default program (or a named one). Watched and hashed | Works |
| `export` | Files a program or an add-in exports, each with a sidecar file that names its SHA-256 and design. A matching sidecar makes a check-in need no --saved. Each new version keeps the design and version as item properties. With `auto_checkin`, the always-running agent checks in a complete save on its own | Works against test files |
| `mcp`, profile `mapped` | A program's own MCP server on this computer (Fusion's desktop server over HTTP, CamCraft's `camcraft-cli mcp` over stdio or its window's `--mcp-port` over `tcp://`). The configuration maps each PDM operation to one of its tools | Works. Stdio was run live against CamCraft and SolidCraft; HTTP and TCP only against test servers |
| `mcp`, profile `plugin` | A **plugin**: any MCP server, in any language, that serves `pdm_connector_<operation>` tools itself. No mapping needed | Works, against the reference plugin `pdm-example-plugin` |
| `camcraft` | Built in: no-window job builds from a template and a pinned model, status, post (`camcraft-cli`), and windows opened with `--mcp-port` and read by the agent | Works; run live with CamCraft 0.26.0 |

The proposal, built this way but not yet decided, is that MCP is the one plugin mechanism. A plugin is either a program's own server, mapped in the configuration, or a server written for the PDM. `pdm-agent mcp-tools <connector>` lists a server's tools for writing a mapping.

**MCP endpoints:**
- They must be on this computer (`127.0.0.1`, `localhost`, `[::1]`), or be a stdio program the agent starts.
- So the agent itself connects only to programs on this computer and to the PDM server.
- What a plugin or a program does on its own is up to it. Choosing a plugin is a trust decision.

## Crates

- **`crates/pdm-agent-core`:** application-neutral. It holds:
  - the check-out, check-in, undo, add, get and status flows (`workspace`), against the `Server` trait;
  - `MemoryServer`, which keeps the server's rules in memory or in a folder, for tests and development (not the PDM server);
  - project paths and the local state (`<root>/.pdm-agent/state.json`);
  - the `Connector` trait and its operations;
  - configuration and its checks;
  - the registry;
  - the plain-files connector;
  - the export connector: sidecar files and the automatic check-in;
  - MCP connector settings, argument templates and result pointers;
  - lock-file conventions;
  - the folder watcher;
  - SHA-256.
- **`crates/pdm-agent-camcraft`:** the CamCraft connector: job scripts, `camcraft-cli` with time limits, `.camproj` header, windows read over `--mcp-port`.
- **`crates/pdm-agent-mcp-lite`:** a small synchronous MCP client (stdio, `tcp://`, Streamable HTTP) and stdio server loop.
- **`crates/pdm-agent-mcp-connector`:** the live MCP connector, and `pdm-example-plugin`, a reference plugin to copy.
- **`crates/pdm-agent-http`:** the `Server` trait over HTTP, against a FoundryPDM server: the browser device sign-in with the token kept in the Windows Credential Manager (`tokens.rs`), https (or http on this computer), refusals by `error.reason`. The flow tests in `crates/pdm-agent-core/tests/workspace_flows.rs` also run against a live server when `PDM_LIVE_SERVER`, `PDM_LIVE_TOKEN_A`, `PDM_LIVE_TOKEN_B` and `PDM_LIVE_PROJECT` are set.
- **`crates/pdm-agent-solidcraft`:** the SolidCraft connector. It holds:
  - the control-channel client;
  - SolidCraft's lock convention;
  - `SolidCraftConnector`.
- **`crates/pdm-agent-menu-rule`:** the rule for the PDM submenu in Explorer: which items show for the selected files. No Windows code. The menu DLL and the agent use it.
- **`apps/pdm-agent-menu`:** `pdm_menu.dll`, the Explorer handler for the PDM submenu items. It reads the agent's state file and hides the items that do not fit the selected files. The agent copies it to `%LOCALAPPDATA%\pdm-agent\menu` and registers it only after it loads there.
- **`apps/pdm-agent`:** the binary: the CLI, the always-running agent (`serve`, with its per-user pipe in `pipe.rs` and `daemon.rs`; what it sees in the local root in `activity.rs`; its tray icon, status window and Allow prompt in `tray.rs`; the status text and the tray menu items in `view.rs`; the user actions of the tray and Explorer in `actions.rs`; the Explorer menu keys in `shell_menu.rs` and `reg.rs`), the Explorer helper `pdm-agent-shell.exe` (`src/bin/pdm-agent-shell.rs`), the MCP bridge, sign-in, and manual checks.

```
pdm-agent [--config FILE] connectors | watch <folder> [--seconds N] | open <file> [--read-only] | check-config
pdm-agent channel-status | follow [--seconds N] | hash <file>

# Sign in to the PDM server (the configuration's [server]): approve the code in the portal;
# the token is kept in the Windows Credential Manager. Then who you are, and sign out.
pdm-agent [--config FILE] sign-in [--no-browser] | whoami | sign-out
# At sign-in and at each serve start the agent reads the server's GET /capabilities (if it has one), keeps it in server-capabilities.json in its data folder, logs it, and status and agent-status show it.

# PDM commands, against the PDM server (signed in as above)
# or, with --dev-server DIR, a development server in a folder:
pdm-agent [--config FILE] [--root DIR] [--dev-server DIR] add <file> | checkout <file> | checkin <file> [--keep] [--saved] [--other-design]
                                                      | undo-checkout <file> [--discard] | get <file> | status | items
                                                      | mcp --in-process   # the MCP tools in this process (development)
                                                      | cam-push <piece> | cam-jobs | cam-refresh <piece> | cam-status <job> | cam-post <job> --out FILE
# undo-checkout --discard moves the changed file to .pdm-agent/recovered/<UTC time>/ before it puts the checked-out version back.
# After a check-out, the agent closes and opens again a SolidCraft design that is open read-only with no unsaved changes, so that it can be saved. Otherwise the check-out message says what to do.
# With design_stamp_key set, add writes a design id into each SolidCraft design, and checkin refuses
# a file that is another design (checkin --other-design takes it on purpose).
# design_properties (on by default) copies the design properties between each design and its item
# on the server. design_properties = false in agent.example.toml turns it off.
# design_references (on by default) sends the files each design links as the references of its new
# version. design_references = false in agent.example.toml turns it off.
# solidcraft_panel (on by default): the always-running agent runs the button presses of the
# SolidCraft panel plugin (solidcraft-plugin/README.md). solidcraft_panel = false turns it off.
# import_skip lists the names that `pdm-agent import` skips (*.bak, ~$*, .*, Thumbs.db, desktop.ini by default).
# With shop_dir set (agent.example.toml), cam-push and cam-post use only checked-in, current shop
# files (template; every post the job reads), and each program posted is recorded with them.
# cam-push gives the CAM program the pinned .sc. If CamCraft refuses it at "import model", the agent
# exports a flat STEP copy (every body, where the design puts it) and builds the job from that copy.
# Before the save, the job script checks that the model is where the design puts it: the box around
# every body, from solidcraft-cli eval, within 0.01 mm. If it is not, the agent refuses the job and
# saves nothing. cam-refresh checks each new version in the same way.
# From SolidCraft 0.77.0, solidcraft-cli can rebuild a saved design with another shape than the bodies
# saved in it, and say so. A save keeps the rebuilt bodies. So before the agent writes its design id or
# the design properties, a check run without a save reads what SolidCraft rebuilt differently. If it
# names a change, the agent leaves the design as it was, does not write the value, and says what to do:
# open the design in SolidCraft, compare it, save it and check it in. The check-out and the check-in go
# on with the note. An add with design_stamp_key set stops, because the add must write the design id.
# The split, the flat STEP copy and the size check name each body that SolidCraft rebuilt differently.
# With a changed body, cam-push and cam-refresh send no box: CamCraft imports the bodies as they were
# saved, and solidcraft-cli measured the rebuilt ones. The SolidCraft connector's rebuilt_bodies setting
# ("warn" by default, or "refuse") says whether the split, the STEP copy, cam-push and cam-refresh go on
# with the note or stop. A changed sketch with no changed body never stops them.

# The always-running agent, one per Windows user: it holds the local root, renews check-outs
# hourly, checks the server every 30 s, watches the local root (edits, files changed without a
# check-out, files not in the PDM, open documents, CAM job folders, replaced CAM models), and serves
# the PDM's MCP tools behind a pipe only this user can open. It shows a tray icon (status window,
# notifications, the Allow prompt; no answer in 5 minutes is No) unless --no-tray. The tray menu
# shows who is signed in and the role, and has Sign in, Check in all changed files, Get latest for
# all files, Pull released programs (with floor_dir), Open the portal and Start at Windows sign-in.
# Notifications are Windows toasts from "PDM agent", and they stay in the Win+N list. The agent writes
# HKCU\Software\Classes\AppUserModelId\PdmAgent at each start with the tray. A balloon shows only when a toast fails.
pdm-agent [--config FILE] [--root DIR] [--dev-server DIR] serve [--renew-secs N] [--no-tray]
pdm-agent agent-status | stop   # agent-status prints what the status window shows
pdm-agent --config FILE login-start on | off | status
                     # start it at sign-in: the per-user Run key starts pdm-agent-login.exe (no console
                     # window), which starts serve with that configuration; failures go to agent.log
pdm-agent mcp        # the bridge an MCP client starts (stdio <-> the agent); change tools ask in the agent's prompt
                     # (pdm_cam_post posts a CAM job while the agent runs: shop_dir, checked posts, the prompt names them)
pdm-agent take-over <file>   # take over your own check-out from the web portal or another PC. Asks first.
pdm-agent action <name> [<file>] [--wait-secs N]
                     # one user action through the running agent, with no Allow prompt (the tray and the
                     # Explorer menu use it). It prints one JSON line. Exit 0: done. 1: refused. 4: the agent does not run.
pdm-agent [--config FILE] [--root DIR] shell-menu on | off | status
                     # the PDM submenu in Explorer for files in the local root (Windows 11: "Show more options").
                     # The agent writes it at each start with the tray. Each item runs pdm-agent-shell.exe.
                     # off removes it, and the agent does not write it again until shell-menu on.
                     # With pdm_menu.dll beside the agent, the menu shows only the items that fit the selected files.
                     # Post program needs program_extension. post_dir sets its folder (agent.example.toml).
                     # lease_watch = false turns off the watch for check-outs made elsewhere. The default is on.

# MCP connectors: list a server's tools (to write a mapping), call one
pdm-agent [--config FILE] mcp-tools <connector> | mcp-call <connector> <tool> [<json arguments>]
```

`pdm-agent call <method> [<json params>]` sends one request to SolidCraft's control channel. It can change the open design, so it is only in a build with the `dev-commands` feature: `cargo build -p pdm-agent --features dev-commands`.

## CAM runner

An engineer's PC can queue a CAM job on the PDM server. A CAM PC runs the job and reports the result. The flow is: engineer's agent, then the PDM server, then the CAM PC's agent.

- `cam-queue <piece> [--pool P] [--post OUT]` queues a build of the piece's checked-in version. With `--post`, the runner posts the program too.
- `cam-queue-sheet <plan.json> [--pool P] [--post OUT]` queues a sheet job from a plan file, as `pdm_cam_sheet_job` takes it.
- `cam-queued` lists the jobs this PC queued, with their status read again from the server.
- The MCP tools are `pdm_cam_queue`, `pdm_cam_queue_sheet` and `pdm_cam_queued`.

The queue needs a server that lists `agent_jobs` in its features. Without it, the queue refuses and says to build the job here with `cam-push`.

Settings:

```toml
cam_jobs_dir = "CAM"            # on the CAM PC, the folder CAM jobs go in

[cam]
runner_pool = "cam"             # the pool cam-queue uses with no --pool

[runner]                        # only on a CAM PC: this agent claims and runs CAM jobs
pool = "cam"
kinds = ["cam.build", "cam.sheet"]   # default: both
every_seconds = 15              # how often to ask for a job, 5 to 3600
lease_seconds = 1800            # 60 to 3600
```

A pool name has 1 to 64 characters: a to z, 0 to 9, `.`, `-` and `_`, starting with a letter or digit. A `[runner]` section needs `cam_jobs_dir`. A job with a post also needs `shop_dir` on the CAM PC, because the agent checks the posts against the PDM shop files before it posts.

The CAM PC's account needs the editor role on the server, because posting and recording need it.

The runner runs only these tools for a job: `pdm_cam_push`, `pdm_cam_refresh`, `pdm_cam_sheet_job`, `pdm_cam_post`, and `pdm_get_latest`. Before each job, the runner brings the files under `shop_dir` to their current versions. For a sheet job it also brings in the sheet DXF and its nest file, which must be in the PDM. The payload never names a tool. A build fails when the piece has a newer version than the queued one. The engineer then queues it again.

A post's `out` can't take the type sc, step, stp, camproj, dxf, nest or json, can't name a file this PC tracks or the job's pinned model or STEP copy, and must have the configured `program_extension` type when one is set. The same checks apply when the tray posts to the folder that `post_dir` sets, and a `post_dir` with a `..` part is refused. When the job already exists, the runner refreshes it only if the CAM records list one CAM job for the piece on this PC, and otherwise fails the job and says to post a job by hand. A shop file checked out on this PC is not brought in again, and its project path is listed as `shop_checked_out` in the job's result.

The CAM job file stays on the CAM PC. Posted programs and CAM records go to the server. The runner never releases a program. The engineer releases it on the server, and the shop floor pulls it from there.

## Build and test

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

`PDM_AGENT_UI_TESTS=1` adds a test that shows a tray icon and two Allow prompts on the desktop for a few seconds and answers them itself.

## Test samples

The live tests read their sample files from environment variables. A test whose variable is not set skips, and it prints a line that names the variable.

| Variable | What it is |
|---|---|
| `PDM_TEST_CAM_TEMPLATE` | A CamCraft job template with a setup and the tool `T1 3/8 Flat`. |
| `PDM_TEST_SC_DESIGN` | A small single-body SolidCraft design in millimetres, in a format that CamCraft imports. |
| `PDM_TEST_SC_DESIGN_WIDE` | The same design made wider. |
| `PDM_TEST_SC_INCH_DESIGN` | A multi-body SolidCraft design in inches. |
| `PDM_TEST_SC_INCH_PARTS_MAP` | The parts map (JSON) of that inch design. |
| `PDM_TEST_SPLIT_BODIES_1` | A SolidCraft design with several bodies, the first split sample. |
| `PDM_TEST_SPLIT_BODIES_2` | The second split sample. |
| `PDM_TEST_SPLIT_BODIES_3` | The third split sample. |
| `PDM_TEST_SPLIT_BODIES_4` | The fourth split sample. |
| `PDM_TEST_SC_STAMP_DESIGN` | A small SolidCraft design with no PDM stamp. |
| `PDM_TEST_SC_REBUILT_DESIGN` | A SolidCraft design that the installed `solidcraft-cli` rebuilds with another shape than the bodies saved in it (it says so in `rebuilt_differently`), such as a design that an older SolidCraft saved. |
| `PDM_TEST_SC_REBUILT_SKETCH_DESIGN` | A SolidCraft design with a sketch and no body that the installed `solidcraft-cli` rebuilds differently. It says so on stderr only, because the design has no saved model. |

### Router programs from a nest

On a completed nest sheet with mounting holes, **Build router programs** queues a
`cam.sheet` job. Give the CAM runner pool and the names of the mounting, inside
and outside tools in its sheet template. The runner posts with its configured
`program_extension`. The nest page lists the NC downloads in run order
alongside the Markdown setup sheet. A stage the sheet has no contours for is
skipped and the programs renumber: a nest of plain parts gets a mounting
program and an outside program, and inside cut-outs are held by the vacuum
table (the web flow has no shop hold settings to fall back on).

For a contour-by-contour plan, use `pdm_cam_sheet_features` and set
`mode: "router_3_stage"` in `pdm_cam_sheet_job` or `pdm_cam_queue_sheet`.
Use `mount_holes` for the MOUNT circles with a smaller end mill, `holes`,
`pocket` or `inside_cut_out` for inside features, and `cut_out` for OUTLINE.
Include every machining contour once. The default for outside cuts is screws
through the inside cuts. Confirm the hold-down for each outline in the setup
sheet before running the outside program.

## License

MIT. See `LICENSE` in the repo root.
