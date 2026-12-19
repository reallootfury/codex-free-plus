# Codex Free Plus — portable installation

Codex Free Plus is a native Rust MCP bridge. It is an unofficial local software
project, not an OpenAI subscription or an official OpenAI product. It does not
grant access to paid ChatGPT services, waive service limits, or include accounts,
tunnel credentials or a hosted service.

## Terminal-only setup

1. Download the ZIP or tarball for your operating system and CPU from the
   [latest release](https://github.com/reallootfury/codex-free-plus/releases/latest).
2. Extract it and open a terminal in the folder that contains the app or
   executable. Run the command for your platform.

   | System | Quickstart command |
   | --- | --- |
   | macOS | `"./Codex Free Plus.app/Contents/Resources/codex-free" quickstart` |
   | Windows PowerShell | `.\codex-free.exe quickstart` |
   | Linux or WSL | `./codex-free quickstart` |

   If you installed the Linux DEB, run `codex-free quickstart` from any
   terminal. If you installed from a macOS DMG, open a terminal in the app's
   parent folder. If you used Windows Setup, open PowerShell in the install
   folder. Use the same platform command shown above.
3. In Quickstart, choose your project folder and follow the tunnel and
   connector instructions. Leave the terminal open while the bridge is
   running. In ChatGPT, enable your connector in a new chat and ask it to
   call `get_agent_brief`. The returned project details confirm the connection.

The standalone bridge runs without Python. Install any system development
tools separately as needed. From a source checkout, you can use the
[optional tool provisioning commands](#optional-developer-tool-provisioning).
[Build from source](#building-the-source)

## macOS (native application)

Extract the matching Apple Silicon or Intel archive. Move **Codex Free Plus.app**
to a folder you own. Open it, choose a project, and choose your configuration.
For first-time setup, copy Quickstart from Settings, then run it in Terminal.
Follow the upstream setup instructions for the native tunnel and connector.
Stop an existing terminal bridge before starting the managed process.

To start the bridge from a source checkout, copy the paths shown under
**Connections → Advanced connection settings → Bridge configuration**. Use your
selected **Configuration** and **Workspace**. The standard user configuration
is `~/.codex-free/codex.config.json`. From the source checkout, replace the two
example paths with your own and run:

    ./target/release/codex-free --config "/absolute/path/to/settings.json" --work-dir "/absolute/path/to/project" --require-authentication

Use an explicit `--port` only if overriding that configuration's development
port. A missing configuration is not a reason to disable authentication.

From a source checkout, `bash macos-app/build.sh` updates the existing
recognized launcher in `/Applications` or `~/Applications`. A new
installation defaults to `~/Applications`. If both exist, it refuses to
create or overwrite another copy; keep one recognized app in Finder first.
It uses the release executable from the checkout.
During development use `bash macos-app/build.sh --check` to run the native
core tests and typecheck the interface without creating or installing another
application bundle. Use `bash macos-app/build.sh --build-only` for the
optimized GUI executable and icon without a discoverable application bundle.
The old `--app-only` spelling is an alias for this behavior. Keep one installed
launcher. Quit the desktop manager before running the normal installer; an
independently launched terminal bridge is not stopped by the installer.
After verifying the installed bundle, the installer retires the known
GUI-only workspace preview when it is safe. For separate retirement, run
`bash macos-app/build.sh --retire-preview` after closing the manager. The
retirement helper refuses a running manager or unexpected bundle contents.

To stage a newly tested release for a later launch, run
`bash macos-app/build.sh --stage-release /absolute/path/to/codex-free`.
The dashboard in the macOS launcher for the default source checkout offers
**Use staged release for next launch**. For other checkouts, use the printed
path in the executable picker. The app validates that release and its settings
before starting it, then saves the selected path after the process launches.
Each staged release has its own executable and local embedding helper.

Local development builds are ad-hoc signed, not Developer ID notarized. A
downloaded public release will need appropriate distribution signing and
notarization before it can be recommended as a frictionless installer.

## Windows and Linux (portable server)

### Existing source checkout: no archive installation

For an already connected development workspace, use the native release
binary in `target/release` and the control center in the checkout. On
Windows double-click `packaging/launch_control_panel.cmd` or run
`python packaging/control_panel.py`. On Linux (including WSLg), run
`sh packaging/launch_control_panel.sh`. If Tk is missing on Ubuntu/Debian,
install the system `python3-tk` package; Fedora uses `python3-tkinter`.
The launcher checks the dependency and does not install packages or change
the system automatically. A graphical desktop session is required.
The control center selects the checkout and its release binary by default.
Keep the existing local configuration. In **Memory → Browser companion**,
use **Copy extension folder** to locate the installed extension and
**Register browser** after you enter the browser-displayed extension ID.
Follow the [Chat Capture quick start](https://github.com/reallootfury/codex-free-plus/blob/main/packaging/chatgpt_capture/README.md#quick-start)
to load the extension and verify its first archive write.

### Explicit MCP workspace synchronization

`packaging/workspace_sync.py` exchanges selected source files and explicit
artifacts over the existing authenticated command connections. It adds no
listener, background process or dependency. Each call takes an action and
one JSON object, limited to 128 KiB. Pass small requests as a positional argument
or use `-` to read UTF-8 JSON from stdin. For example,
`python -B packaging/workspace_sync.py append -` reads one object through EOF
and avoids shell argument limits for binary frames.
For a connector that provides a file-writing tool and a command argument array,
write the JSON into a new file under `target/workspace-sync/requests/` and pass
`@target/workspace-sync/requests/example.json` as the payload argument. This
also keeps large frame data out of the command line.
Use one writer per destination and quiesce external editors
for replacements. Do not transfer secrets, live SQLite files or browser
profiles. The source allowlist and heuristic secret checks are defense in
depth, not a general secret scanner or a hostile filesystem sandbox.

1. Call `manifest` with `{"paths":["packaging/control_panel.py"]}` on
   both endpoints (up to 64 paths). Skip identical hashes. New paths may
   be created; differing existing paths require a previously verified
   baseline and explicit review, not merely the current destination hash.
2. Form a payload with `path`, `sha256` and `size` from the source
   manifest. Call `prepare` at the source to freeze and verify its bytes.
3. Call `progress` at the destination. Until its offset reaches the size,
   call `chunks` at the source with the payload and `offset`. Put its returned
   array in `frames` and call `append-batch` at the destination with the same
   payload. Use the returned offset for the next batch. The receiver validates
   each frame and any replayed prefix before writing the new bytes. Use an
   explicit `limit` of 1–8, or pair `maxReplyBytes` between 12 and 96 KiB with
   a `limit` up to 64 to pack more compressible frames into the JSON budget.
   Both endpoints need the updated helper for batches larger than eight.
   Leave space for the connector's
   response envelope. Relay frames
   directly between tools, using stdin or a request file for larger requests. Older checkouts
   can still use `chunk` and `append` with one `frame` at a time.
4. Call destination `finish` with the payload and, only for an approved
   update, `expected` equal to the verified baseline hash. Check the
   destination manifest against the source hash. Once every intended
   destination is verified, call `release` at the source to remove the
   frozen snapshot. No source or destination user files are deleted.

After a lost completion reply, use `progress` again. It recognizes an
already published matching file by size and whole-file SHA-256, so a retry
can confirm completion without retransmitting the artifact.

Source files are limited to 4 MiB, and explicit artifacts under
`target/workspace-sync/artifacts/` to 64 MiB. Before relaying a file from
ChatGPT, save it under that artifact directory in the source workspace.
Every frame contains up to 8 KiB before compression. The larger batches are
opt-in and cap decoded bytes at 512 KiB. The destination synchronizes the
new bytes once per batch.
The coordinator relays the frames through the two existing MCP connections.
There is no automatic propagation of deletions, executable permissions,
or private conversation archives.

### Portable distributions for new installations

Extract the Windows or Linux portable archive to a folder you own. Follow
the [Terminal-only setup](#terminal-only-setup) to configure the bridge before
using the optional control panel. Keep your generated credential files private.

Optional cross-platform control panel (requires Python 3 with Tk installed):

    python control_panel.py

On Linux, run `./launch_control_panel.sh` or `python3 control_panel.py`.
On Windows, double-click `launch_control_panel.cmd`. The launcher checks the
Python launcher first, then the Python command, for a working Tk interpreter.
The panel follows the macOS manager's eight-page navigation: Workspace,
Connections, Integrations, Performance, Memory, Storage, Diagnostics and Settings. The Workspace dashboard
contains managed process status, reported tool count and session events.
Settings contains appearance, paths, first-time setup and command access.
Choose a saved connection in the top toolbar and click **Start**. Stop and
Restart apply to the selected connection; other managed connections can keep
running. On macOS, saved connections also have Start/Stop buttons on the
**Connections** page. If a connection is not saved, import its existing
configuration first. Expand **Advanced connection settings** (macOS) or
**Show advanced connection settings** (Windows/Linux) for paths, ports,
profile management and tunnel setup. These forms start collapsed.
Open **Connections** to inspect saved profiles and bounded local discovery of
configuration-named JSON files in the standard ~/.codex-free directory. On
macOS, expand **Discover or import connections** to see the inventory. The
connection cards show a saved profile name or the MCP name, the complete tunnel
identifier and explicit MCP integration names, not runtime connectivity. The
runtime key stays masked until the operator chooses Reveal key and confirms;
only the local dialog reads the referenced credential, and closing it hides
the key. Environment references require the variable to be available to the
application. Import other existing configuration files by choosing
their workspace and a unique display name; this does not start a server.
Other operating systems (including WSL) have independent local inventories.

Under **Native tunnel setup**, load the selected configuration (or a new
configuration path), enter the tunnel identifier and a restricted runtime API
key, or reuse an existing env:NAME or file:absolute-path reference. The key
field is masked and cleared when leaving the page or submitting. A new key is
stored in a distinct credential file outside the project under
~/.codex-free/openai-tunnel/credentials; Unix files use 0600 and Windows uses a
restricted local-account ACL before writing the key. The JSON stores only the
reference. Existing keys are never overwritten or included in inventory output. Converting
legacy HTTP apiKey authentication requires explicit approval. If a save fails
after creating a credential, the private file may remain for recovery. Use
Terminal quickstart if the GUI cannot complete setup. A restricted key needs
Tunnels Read + Use; create the tunnel and key in Platform and complete ChatGPT
connector registration in the browser. The GUI does not create remote tunnels.

Open **Integrations** and select the bridge profile that should own an external
MCP server. The local list shows configured names, transport, exposure and
enabled state. Edit an existing entry directly, or enter a new name in the
editor and choose **Load / new**. Fill in the executable, JSON arguments and
working directory for stdio, or the HTTP endpoint and optional token
environment-variable name for HTTP. Select the exposure mode and optional tool
filters and timeouts. Existing protected environment and header values are
preserved; do not enter literal credentials in the form.

Under **MCP setup**, select a custom local or HTTP server, or a documented
application template. GitHub uses its read-only remote endpoint with an
environment-backed PAT; Playwright uses npx and isolated browser mode. Both
are disabled drafts by default and require independent dependency and
credential setup before enabling. No package is installed by loading a template.
For Roblox Studio, enable Studio as an MCP server in Studio's Assistant
settings, then choose the Roblox preset on the native macOS or Windows bridge.
The preset fills in the host-specific launch command. On WSL/Linux, use the
native host bridge for Studio rather than trying to run the macOS or Windows
preset directly. Review the populated fields and choose **Review & save**.
The manager retains a configuration backup when it makes a change. No server
is launched or contacted by the editor. Restart only the affected bridge and
refresh the client tool inventory when ready. The list is configuration state,
not a live connectivity indicator. Ordinary diagnostic inventory remains
redacted; names and editable details are shown only in the local interface.

Save independent configurations under **Saved server profiles**. Each running
profile owns its process and keeps running while another profile is selected.
Use separate effective ports and tunnel IDs for concurrent profiles. Stop
and restart target the selected owned process. The manager validates each
launch, and an occupied port remains advisory until a fresh socket check.
Close the manager to request graceful shutdown of the processes it launched.

The macOS integration report additionally shows tool filter counts and timeout
settings. Inspection is bounded, on demand, and reads local configuration
metadata only. It does not launch an external MCP server or verify connectivity.

The portable GUI uses original line icons, rounded button surfaces and native
flat cards and scrollbars, with explicit focus, hover, pressed and disabled
states. Large stretched image elements were removed after profiling WSLg
first paint; native controls retain keyboard and disabled behavior. The
scrollbar hides its thumb when all content is visible without changing the
content width. No additional GUI libraries or downloaded fonts are required.
Storage offers an explicit read-only volume-free-space and archive database-size
inspection, not the macOS debug-cache cleanup feature. The scrollable content
keeps server controls visible while navigating or resizing. Old Context & memory
and Server events preferences migrate to Memory and Workspace respectively.
Local panel preferences are stored atomically in
`~/.codex-free/control-panel.json` (also on Windows). Paths, appearance, active
page, launch overrides, browser choice and extension ID survive reopening.
Changes save after a 400 ms debounce, with explicit Save settings/Ctrl+S and
close-time save. Malformed or externally changed preference files are not
silently overwritten. No credentials are displayed or stored in panel
preferences. The explicit command-access merge described below preserves
existing credential fields. Performance overrides apply to the next launch command
only when enabled; they do not change an already running bridge. The panel
also includes a metadata-only local recall check on the Diagnostics page.
Queries are passed via stdin, are not stored in GUI preferences, and do not
override the configured transcript-access policy. Match counts do not
establish retrieval accuracy or completeness.
Use **Start Server** to validate and launch the selected binary with its
existing authenticated configuration; **Stop** requests shutdown of that
managed process, and **Restart** stops it before validating and launching
again. If the selected port already has a listener, stop that independently
launched server yourself. The port check is advisory; the server's actual
bind is authoritative. Reported tunnel readiness is not proof of remote
ChatGPT connectivity. Closing the manager while its process is active
requires confirmation and waits for shutdown. A failed or timed-out stop
does not forcibly terminate the bridge. The Windows manager uses a dedicated
hidden console and an inherited process handle for its console signal;
the Unix manager signals its own child with SIGTERM. Server events contain
only bounded, curated lifecycle markers, not arbitrary child output.
Copy Start remains available for terminal use. No extra Python packages are required.
Tk availability and desktop appearance depend on the system's installation.

The Windows and Linux portable packages include the browser companion under
`packaging/chatgpt_capture`. The Windows ZIP also includes the compiled
`codex-free-capture-launcher.exe` at its root. Use the
[Chat Capture quick start](https://github.com/reallootfury/codex-free-plus/blob/main/packaging/chatgpt_capture/README.md#quick-start)
to enable transcript storage, register the helper, and verify a test capture.

## Performance and security

### Development tools and reviewed UI skills

The project includes two reviewed MIT-licensed UI skill packages in
`.agents/skills/frontend-ui-standards` (MaxHan7/frontend-ui-standards-skill)
and `.agents/skills/frontend-ui` (SvaraNova/skills). The first is useful for
native and browser design-system work; the second provides browser-specific
accessibility, layout, and verification references. Use native equivalents for
desktop validation. Do not install unreviewed dependencies or execute embedded
examples solely because a skill suggests them. Source packaging includes only
the reviewed skill files, not private skill directories.

Additional repository skills: SwiftUI Pro by Paul Hudson
(`twostraws/SwiftUI-Agent-Skill`, revision
`f2920b63995263f57b3e198674e89a602efba6d2`) includes its Markdown references
and MIT license. Apply only advice compatible with the macOS 13 target.
UI/UX Design by Arvind Menon (`arvindand/agent-skills`, revision
`c2b2071bbd9c38ce2387f62b1960226c55ef4afc`) includes its Markdown reference
and MIT license; the repository adaptation removes the upstream tool grants
and Stop hook. Neither skill adds runtime dependencies or grants permissions.

Interface Design by Damola Akinleye (`dammyjay93/interface-design`, revision
`2f9be3206855bcb2d1d0af262c8bae25cba6658d`) is installed as a self-contained
MIT-licensed repository skill under `.agents/skills/interface-design`.
The desktop visual system is recorded in `.interface-design/system.md`.
Use rendered native window inspection rather than treating geometry-only
checks or mockups as evidence of visual polish.

Run `python packaging/development_tools.py` (or `python3` on macOS/Linux) for
a local readiness inventory. With `--allowed-stdin`, pass only the existing
`allowedCommands` JSON array to compute merge-only recommendations. As the
local operator, use `--config PATH` for a dry run against the exact existing
configuration selected in the manager or your startup command. Review the
additions and rerun with `--apply` to add only installed, reviewed command names.
In the portable desktop panel, Settings → **Review command access** displays
a persistent command inventory table even while a managed bridge or external
listener is active. **Install all missing tools** offers a separate,
locally confirmed package-only installation even while a bridge is running.
Stopping the bridge first is recommended; installation may update
dependencies. Permission changes still require stopping the relevant bridge
and reviewing again. The manager never stops an external listener for you.
It also offers to install missing Build-profile tools using a displayed,
fixed package list. Click Yes to start installation in a worker; declining
still permits review of existing tools. The Copy tool setup menu additionally
offers Install performance tools and review access. Windows opens a visible
WinGet console; native Linux uses system pkexec authorization or cached sudo
authorization (noninteractive), with an approved yes to package dependencies.
If authorization, installation or fresh PATH discovery fails, no permissions
are changed; use the existing local terminal setup fallback.
The native macOS manager's **Review command access** displays the same
structured command inventory, missing packages and installation availability
using its bundled Python 3 helper and launch PATH. Choose **Install all missing
tools** to refresh the exact plan and explicitly confirm Homebrew installation.
Stopping a running bridge first is recommended; restart it later to refresh PATH.
It does not change permissions; use the local CLI for a reviewed merge. Pass
--summary for the human-readable inventory instead of JSON.
Both views distinguish found-and-allowed names, found names proposed for
permission, missing PATH entries and unverified WindowsApps aliases.
An alias or a missing executable is not proposed for addition, even when
some existing command permissions remain. PATH discovery is not a runtime
execution test, and reviewing a file does not prove the running bridge
has loaded it. The readiness review alone never installs software without
local confirmation.
The confirmation binds the reviewed additions to the exact configuration
revision; changes to either require a new review. The panel does not
restart an independently launched bridge or alter a running policy.
Use a private configuration directory and close other configuration editors
first. The merge preserves unrelated JSON values, including authentication,
memory and execution mode; it makes a same-directory original-file backup
with suffix `.pre-development-tools.bak` and does not overwrite an existing
backup. Retain that backup privately. Restart the relevant bridge yourself
to activate the changed policy. The permission-review/merge path does not
install software, change a running policy, restart services or elevate privileges.
Keep allowlist mode; only authorize tools you need.

### Optional developer-tool provisioning

Both desktop panels provide **Copy tool setup** in Settings. Choose Essential,
Build, or Performance, then paste the command into a local interactive terminal.
The installer is opt-in and never runs from the bridge, browser, or on startup.
For a source checkout, a read-only preview is:

    python3 packaging/development_tools.py --provision performance --summary

To install the missing packages in that profile:

    python3 packaging/development_tools.py --provision performance --install

For only a specific missing tool, use repeatable --tool options within the
selected profile. For example, to install only the compiler cache:

    python3 packaging/development_tools.py --provision performance --tool sccache --install

The setup menu also offers individual cache, search, and CMake/Ninja presets.
The Performance + review selected configuration menu entry copies the
interactive installer with the selected configuration path; it does not
run the command or grant permissions. Stop the relevant bridge first.

Use a working Python 3 executable (on Windows, e.g. py -3). In a portable
release, use development_tools.py beside the control panel instead of the
packaging/ prefix. The native Mac app copies the path to its bundled helper.
Essential contains basic Git, Python, Node/npm and ripgrep tools; Build adds
available compiler/build utilities (including Rustup on native Windows;
MSVC build tools may still be required); Performance adds supported caches,
profilers and Rust analysis tools. Profiles are cumulative and optional.
The bridge itself does not require these extra packages to serve requests.

The helper supports Homebrew (macOS and Linux), WinGet (native Windows),
APT (Debian/Ubuntu/WSL), and DNF (Fedora-like systems), using fixed package
identifiers and the user's existing package sources. Other package managers
and platform SDKs require manual setup. An unavailable package manager is
not automatically downloaded. Native Linux package installation may invoke
sudo after local approval; installers can request their own confirmation,
credentials or agreements. No automatic system-wide upgrade is requested,
but dependencies may be installed or updated by the package manager.
Actual package availability and PATH behavior depend on OS/repository versions.
The helper displays the exact argument vectors; type INSTALL to proceed.
It stops at the first substantive failure and does not automatically retry a partial
installation. A package-manager success is followed by fresh PATH discovery,
not an assertion that all versions or commands work.

After installation, reopen the terminal and manager if PATH changed. The
portable panel offers a fresh review of installed catalog commands; the
interactive --install command with --config PATH offers a separate ALLOW
confirmation scoped to the selected profile or explicit tool names, not
every executable on PATH.
This never automatically grants the package managers
or modifies the shell execution allowlist. Each later merge keeps a separate
backup revision without overwriting the original. Stop the relevant
bridge before updating its configuration and restart it afterward.
The Windows launcher can offer an explicit WinGet Python 3.13 bootstrap
when no working Python/Tk runtime is detected. That bootstrap requires
WinGet already installed and a fresh launch afterward.

### Desktop manager (Windows / Linux)

The standard Python/Tk manager is the default in both source and portable
distributions. Launch normally; --classic remains a compatibility alias.
On Windows, double-click launch_control_panel.pyw for a console-free entry
point when the Python windowed file association is configured; the CMD
launcher remains available for bootstrap and diagnostics.
The experimental Rust GUI has been retired. The Rust MCP server and native
browser capture launcher are unchanged.

Review command access now opens a selectable checklist within Settings,
using the Performance catalog by default. One checkbox requests one package
(which may provide several commands). Only checked packages are installed.
After fresh discovery, a separate checklist grants only checked installed
command names, retaining the original configuration backup. Cancelling either
stage does not grant permissions. Missing or unverified tools are not granted.
Windows uses quiet WinGet steps without automatically accepting agreements;
UAC or installers that require interaction may still need a terminal.
The Windows manager refreshes its process PATH from saved registry entries;
if the standard LLVM executable exists but is not discoverable, an explicit
repair checkbox appends its bin directory to the current user's saved PATH.
Existing processes retain their environment; the managed bridge must be
restarted, and independently launched terminals may need a fresh login.
WSL uses cached system sudo authorization without spawning a terminal.
If authentication or package agreements are required, use Copy tool setup
in a local terminal; native Linux can still use its polkit authorization prompt.
The Installation console now sits immediately below First-time setup &
command access in Settings. It retains bounded in-memory output when you
visit other pages; use Copy command or Copy output after a failure. It is
not an interactive shell or an administrator password prompt.

Use the default existing configuration or opt in to Lightweight, Balanced,
Heavy or Custom launch-time tuning. These overrides do not rewrite your config.
Use `--check-config` to inspect effective settings without serving, and
`--require-authentication` to reject unauthenticated startup.

Choose a narrow workspace. An allowlist is not a filesystem sandbox; review
permissions and authenticate connections before exposing the bridge. Do not
publish local configuration or secret key files. Keep the tunnel and server
versions compatible. A successful local configuration check does not prove
tunnel connectivity.

Mac benchmark numbers are not Windows or Linux performance guarantees.
Unix metadata-based cache acceleration conservatively falls back on Windows
until a Windows-specific freshness implementation has been validated.

## Optional project conversation history

Conversation imports are disabled by default. To enable, add
`"transcriptsEnabled": true` within the existing configuration's
memory object, without removing other settings. Review selected text for
secrets and private information before importing. The archive is private
local plaintext, shares the configured archiveMib page quota, and is
available to authorized callers of this project's recall tool.

Run the bundled server executable (on macOS it is inside
Codex Free Plus.app/Contents/Resources/codex-free):

    codex-free context-history import --work-dir /path/to/project --config /path/to/config.json --conversation CONVERSATION_ID --file /path/to/conversations.json --format chatgpt --confirm

The legacy export importer only retains supported visible text on the
selected active branch. It reports skipped nodes/parts. For other sources
use JSONL records containing message_id, role (user/assistant), and text.
For a reviewed export, import multiple selected chats atomically:

    codex-free context-history import-export --work-dir /path/to/project --config /path/to/config.json --conversation ID1 --conversation ID2 --file /path/to/conversations.json --confirm

Use --all instead of --conversation only to authorize every chat in the
file. Bounds: 64 MiB input, 256 chats, 16384 visible records, 256 KiB per
text record and archive quota. Add `--stream-large` with explicit IDs
to scan an input up to 512 MiB while keeping the 64 MiB cap for each
scanned record and all retained selected records together. Split inputs
larger than 512 MiB offline. Identical replays are safe; conflicts roll
back the batch.
Default capture covers visible active-branch text, not live ChatGPT
sessions. With explicit IDs, add `--include-alternates` to separately
archive other visible text in `export-alternates:ID`. That address
requires an exact-scoped recall and deletion is separate. Hidden
content, tool payloads and attachments are not imported.
The default JSONL format also accepts stdin via --file -. No host session
scraping is performed. Query with recall scope=transcript,
or explicitly include transcript matches in scope=context.

    codex-free context-history delete --work-dir /path/to/project --config /path/to/config.json --conversation CONVERSATION_ID --confirm

Disable transcriptsEnabled to stop recall; confirmed local deletion is
still available when the archive is enabled and writable. Deletion does
not erase original exports, backups, previous tool responses or logs.
This is external memory, not an unlimited host context window.

For authorized live capture from a local host:

    codex-free context-history capture --work-dir /path/to/project --config /path/to/config.json --conversation HOST_ID --confirm

Send one newline-terminated JSON object per batch, for example
{"sequence":1,"messages":[{"message_id":"m1","role":"user","text":"Example"}]}.
Wait for the committed receipt before discarding the source frame.
Sequences must be contiguous; retries require identical contents.
Use context-history capture-status with the same conversation to
inspect the committed sequence. Capture limits are 4 MiB per frame,
64 messages per frame and 256 KiB per message.

For supported Codex lifecycle hooks, merge the following example
into a trusted project's .codex/hooks.json after replacing the
absolute executable, project and configuration paths. Review and
trust the hook definitions through Codex. Do not overwrite existing
hooks. POSIX command quoting is shown; adapt for your Windows shell.

    {
      "hooks": {
        "UserPromptSubmit": [
          {"hooks":[{"type":"command","command":"\"/absolute/codex-free\" context-history codex-hook --confirm --work-dir \"/absolute/project\" --config \"/absolute/config.json\"","timeout":10}]}
        ],
        "Stop": [
          {"hooks":[{"type":"command","command":"\"/absolute/codex-free\" context-history codex-hook --confirm --work-dir \"/absolute/project\" --config \"/absolute/config.json\"","timeout":10}]}
        ]
      }
    }

Only supplied prompt/latest assistant text is captured; no raw
transcript file is read. Use recall scope=transcript with conversation
codex-hook:SESSION_ID and capture_status=true for observed turn counts.
For an owned app-server client, context-history capture-codex --thread
THREAD_ID --confirm (with the same --work-dir and --config) accepts
completed message notifications and stores supported visible text
under codex-items:THREAD_ID. It does not start app-server itself.
Stop capture processes and remove/disable hooks before deleting
history or opting out; running local streams retain launch config.
These integrations cannot capture unseen native ChatGPT conversations.

For a compatible installed Codex CLI, selected persisted thread and
explicitly authorized project, recover missing visible messages:

    codex-free context-history backfill-codex --work-dir /path/to/project --config /path/to/config.json --thread THREAD_ID --codex-bin /absolute/path/to/codex --confirm --resume

The client starts only the selected trusted executable via app-server
stdio, verifies thread identity and exact canonical cwd, and uses only
read-only history requests. If the host advertises paginated history,
the client reads turn metadata and then requests separate item pages.
Legacy hosts continue to use the full-item turn view. It never starts a model turn or answers an
approval request. The tracked mode saves messages and continuation in
one transaction and pauses at unfinished turns. Reinvoke after an
interruption or turn completion. Use --restart instead of --resume for
a fresh tracked sweep, or --cursor CURSOR for the original untracked
manual mode. Completed sweeps restart from the beginning next time.
Cursor validity is host-controlled; this does not erase source-reverted
messages or guarantee all content was captured. No automatic scheduler.

For relevance-ranked transcript recovery, use recall scope=transcript
with goal or terms and ranked=true. It returns top-k BM25 matches with
more_matches (not a relevance cursor). For unified context use
include_transcripts=true and transcript_ranked=true. Ordinary
capture-order browsing is still available. This is lexical, not
semantic search.

### Durable capture for applications you control

An authorized host can first persist visible JSONL batches:

    codex-free context-history spool-enqueue --conversation SESSION_ID --batch-id STABLE_BATCH_ID --file selected.jsonl --confirm
    codex-free context-history spool-status --conversation SESSION_ID
    codex-free context-history spool-verify --conversation SESSION_ID --max-batches 16
    codex-free context-history spool-drain --conversation SESSION_ID --max-batches 32 --confirm

Pass the same --work-dir and --config to each command. Transcript
storage must be enabled. The source queue is a separate private 64 MiB
database; receipts persist until retirement.
Candidate 58 and newer read compressed and original raw queued frames;
drain compressed frames before downgrading to an older bridge.
Retry identical batch IDs and contents after a lost enqueue receipt. Drain commits archive groups
before clearing source payloads. Repeat while more=true. Recall with
scope=transcript, conversation=spool:SESSION_ID, source_order=true
returns supplied frame ordering with paired continuation cursors.
Do not mix direct capture/import with this reserved-by-convention
namespace. Stop source processes before deleting. First use
spool-discard --conversation SESSION_ID --confirm to retire the queue,
then delete --conversation spool:SESSION_ID --confirm for the archive.
No native ChatGPT history capture is provided.

Optional owned text client (official API, separately billed where
applicable, API account and OPENAI_API_KEY required):

    codex-free context-history chat-preview --conversation SESSION --file prompt.txt
    codex-free context-history chat-turn --conversation SESSION --turn t1 --model MODEL --file prompt.txt --confirm
    codex-free context-history chat-result --conversation SESSION --turn t1

Use the same explicit --work-dir and --config each time. Preview
does not send or persist the prompt. The send command persists the
prompt before the request and supported visible response before
display. Default context is only this conversation; opt in to other
project evidence with --include-project-memory and review the preview
first. Context bytes default to 32768, maximum 131072; max output
tokens default to 2048, maximum 4096. No tool execution, streaming,
ChatGPT browser capture or automatic retry. Pending turns must be
recovered or explicitly abandoned after the sender stops; never
blindly resend the same turn. If archive_pending, use spool-drain
--conversation host:SESSION --confirm. Recall captured messages
under spool:host:SESSION. See the
[native text client reference](../docs/CONTEXT_AND_MEMORY.md#native-text-conversation-client)
for retirement and limits.

## Building the source

Rust stable toolchain plus the system's native C linker/compiler (including
MSVC Build Tools on Windows). From the source checkout:

    cargo build --release --locked
    cargo test --release --locked

macOS with Xcode command line tools:

    bash macos-app/build.sh --bundle-server

Release packaging (Python 3.11+ is required only for packaging):

    python3 packaging/package_release.py

On Windows use `python packaging/package_release.py`. The packager selects the
native host architecture; it is not a cross-compiler. Archives and checksum
files appear under target/plus-dist. Archives include the source license and
the license for the embedded Prism review highlighter. Distribution signing,
platform testing, and a full dependency notice inventory remain release tasks.

### Windows x64 source handoff

Use `codex-free-plus-source.zip` and its accompanying `.sha256` file. In
PowerShell, compare the output of
`Get-FileHash .\codex-free-plus-source.zip -Algorithm SHA256` with the digest in
the checksum, then extract the ZIP to a writable directory. It includes the
Rust, launcher, and browser-capture source and their build and test inputs.

Install the Visual Studio C++ build tools with the Windows SDK and install
Rust through rustup. Open PowerShell in the extracted `codex-free-plus`
directory:

    rustup toolchain install stable-x86_64-pc-windows-msvc --profile minimal
    cargo +stable-x86_64-pc-windows-msvc build --release --locked
    cargo +stable-x86_64-pc-windows-msvc test --release --locked
    .\target\release\codex-free.exe --version

Run `codex-free.exe quickstart` from the project you want to connect, using
the built executable's absolute path if it is outside that project. For a
shareable Windows executable ZIP, run `python -B packaging/package_release.py`
from the source directory after building. It writes
`target/plus-dist/codex-free-plus-windows-x86_64.zip`.

Generate an updated source handoff from a Git checkout with
`python3 -B packaging/package_source.py` or use `python` on Windows. The
generator packages current versioned source and eligible untracked source.
It excludes Git history, local configuration, archive databases and built
artifacts, then checks file contents and Windows filename compatibility.

### One GitHub release

Before the first push, create a reviewed source-only checkout (without old
private Git history), commit only the approved files, and run
`python3 -B packaging/package_source.py --audit-public` (use `python` on
Windows). The audit checks the committed tree, including files omitted
from the distribution ZIP, and rejects dirty tracked checkouts, unexpected
paths, nonregular Git entries, oversized blobs, and likely private content.
It is not a comprehensive secret scanner and does not audit Git history;
review the files, dependencies, licenses, and privacy disclosures separately.
CI repeats this check before allocating the native build matrix.
Release source and browser-companion ZIPs are generated with `--committed`
(add `--capture` for the companion). This reads and validates original Git
blobs and their committed modes in one pass, ignores local replacement refs,
and excludes untracked or checkout-filtered bytes. The normal source handoff
command continues to include eligible working-tree changes.

From the repository's Actions tab, run **Assemble Codex Free Plus release**
with an existing Git tag. The default manual action assembles a draft.
An explicit publish request, or a push to a dedicated release branch
named `release/vX.Y.Z`, builds and tests the exact selected revision for
Windows x64, Linux x64 and ARM64, and macOS Intel and Apple Silicon.
For publication the tag must match the application's declared version.
The workflow verifies all twelve distribution files (five portable native
archives, five native installers, the source ZIP and browser capture ZIP)
and their twelve SHA-256 checksums before creating a draft. The branch
release creates a new tag without replacing an existing tag; all publish
requests verify the draft's attachment inventory and the tested tag
before marking the release public. Do not push to a release branch unless
you intend to publish it. Ordinary development branches do not publish.

Each native job uses the release executable for synthetic catalogue searches,
uniform and skewed upstream startup, deferred catalogue first use, and an
engineering recall check against a fresh synthetic archive. The
`performance-smoke-*` artifacts retain one catalogue or startup observation
per workload with its binary hash and runner environment. The recall report
identifies the fixture and records exact-match, stale-evidence, and
conversation isolation checks. Compare
multiple trials on the same hardware for a performance claim.

The Windows setup EXE is built from the exact checked portable ZIP by
Inno Setup 6, using the runner's installed compiler. It is per-user,
defaults to Local AppData Programs, adds a Start Menu shortcut and optional
desktop shortcut, and includes an uninstaller. It does not require
administrator access, register the browser, start a service or change
bridge permissions. Close running managers and bridges before updating.
It does not bundle Python: the existing launcher can offer the explicit
Python/Tk bootstrap on first use. The portable ZIP remains available.
Native setup/uninstall smoke tests must pass before the release draft is
assembled. Unsigned setup EXEs may trigger Windows reputation warnings.
For a local build on Windows with Inno Setup installed, run
python -B packaging/package_windows_installer.py after package_release.py.
macOS users can open the DMG and drag Codex Free Plus into Applications.
The application is ad-hoc signed, not notarized. The native app ZIP remains
available. Linux users on compatible Debian/Ubuntu distributions can install
the DEB using their local package manager (for example sudo apt install
./codex-free-plus-linux-x86_64.deb). The DEB places application files under
/opt/codex-free-plus, adds launchers, and declares Python/Tk dependencies.
Other distributions can use the portable tar archive; RPM is not supplied.
Run package_unix_installer.py after package_release.py on the native host
to build the corresponding installer.

Desktop Assistant has been retired from this release. The independent
desktop-only profile and launch flag are rejected; screen capture, native
input companions and live preview are no longer included. Development
port overrides, ordinary file image viewing, browser companion and memory
remain supported. Stop any older desktop-only process and remove its
separate ChatGPT connector before using this release. Do not repurpose
the old profile for a development tunnel. The runtime intentionally rejects
retired profiles without modifying them. Global Codex MCP discovery skips
obsolete helper registrations. After stopping the old desktop
process and confirming the development configuration is separate, explicitly
remove the retired file if present (macOS/Linux/WSL):

    rm -f "$HOME/.codex-free/desktop.config.json"

Windows PowerShell:

    Remove-Item -LiteralPath "$HOME\.codex-free\desktop.config.json" -Force -ErrorAction Stop

Do not delete the shared `.codex-free` directory or its credential store:
these may contain active development authentication, archives and command
permissions. Retire the old tunnel and any dedicated credential in the
provider's management interface only after verifying it is not used for
development.

Release verification runs the packaged development bridge from a temporary
installation, not the build-tree executable. On a native build host run
python -B packaging/verify_installed_release.py after packaging (use --out
for a different output directory). The macOS DMG is mounted read-only and
detached, the Linux DEB is extracted without root, and the Windows ZIP is
staged without modifying installed applications. The Windows release CI
uses the actual setup EXE and attempts its uninstaller after the installed
MCP checks. Verification covers authentication, development-tool discovery,
retired entrypoint rejection, ordinary file images, lossless memory recovery
and duplicate port rejection, followed by temporary installation cleanup.

The Memory page shows project memory, transcript access, effective recall,
committed browser message IDs and unverified host-history completeness.
An unavailable count is not zero. Changing the selected workspace, binary,
or configuration invalidates the previous summary; run a new health check.

The same draft also contains `codex-free-plus-capture.zip` and its checksum.
It includes the extension, helper scripts, and capture guides. Extract the
ZIP and follow its [Chat Capture quick start](https://github.com/reallootfury/codex-free-plus/blob/main/packaging/chatgpt_capture/README.md#quick-start)
with the bridge installed for your browser’s operating system.

For a local companion-only bundle, run
`python3 -B packaging/package_source.py --capture` from the checkout
(or `python` on Windows). The ZIP intentionally contains only the
explicit installation file inventory; no test fixtures or local settings.
