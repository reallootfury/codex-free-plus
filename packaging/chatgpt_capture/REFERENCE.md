# Chat Capture reference

For first-time installation and a test capture, start with the
[quick start](README.md#quick-start). Historical implementation notes are in
the [extension changelog](CHANGELOG.md).

## Manual registration

Install the native bridge for the system that runs your browser, then complete
the [workspace, settings, and extension steps](README.md#quick-start). Run the
helper installer with the workspace and settings file for the archive you
intend to use. It prints the manifest path on success. Use the same Python
installation for future updates.

### Linux

The DEB installs the actual bridge binary at `/opt/codex-free-plus/codex-free`.
For a portable tarball, substitute the `codex-free` binary inside the extracted
portable folder. Use a release binary in a stable location so deleting a build
cache does not break capture.

From the extracted capture folder, replace the browser, extension ID, and paths
as needed. You can run the same command from a source checkout with its tested
release binary.

```bash
cd "$HOME/Downloads/codex-free-plus-capture"
python3 packaging/chatgpt_capture/install_native_host.py \
  --browser chrome --extension-id PASTE_EXTENSION_ID_HERE \
  --executable /opt/codex-free-plus/codex-free \
  --project "$HOME/Projects/my-project" \
  --config "$HOME/codex-free-capture.json" --confirm
```

### Windows

Use PowerShell on Windows for a Windows browser. The setup EXE installs both
`codex-free.exe` and `codex-free-capture-launcher.exe` in the same folder.
The example uses the installer’s default destination. For the portable ZIP,
change `$install` to the folder where you extracted it.

```powershell
Set-Location "$HOME/Downloads/codex-free-plus-capture"
$install = "$env:LOCALAPPDATA/Programs/Codex Free Plus"
python packaging/chatgpt_capture/install_native_host.py `
  --browser chrome --extension-id PASTE_EXTENSION_ID_HERE `
  --executable "$install/codex-free.exe" `
  --project "$HOME/Projects/my-project" `
  --config "$HOME/codex-free-capture.json" `
  --windows-launcher "$install/codex-free-capture-launcher.exe" --confirm
```

The registration is per user and allows only the extension ID passed to the
installer. If you are building the Windows launcher from source, run
`cargo build --release --locked --manifest-path packaging/chatgpt_capture/windows-launcher/Cargo.toml`
from the repository root. Then use the launcher in
`packaging/chatgpt_capture/windows-launcher/target/release` unless you have set
your Cargo target directory elsewhere.

### Windows browser and WSL projects

Match the helper to the operating system that runs the browser. For a Windows
Chrome or Edge window, use the Windows executable and register it from
Windows. For a Linux browser running under WSLg, install the Linux helper
inside that distribution. Capture and recall need to resolve to the same archive.
A separate bridge in WSL will normally use a separate archive from a native
Windows helper.

## Updating the extension and helper

1. Pause capture. If you enabled disk recovery, check **Settings & recovery →
   Local recovery** and retry pending delivery before replacing an extension or
   downgrading its version.
2. Extract the new release’s files into the same unpacked extension location,
   then click **Reload** for the extension on the browser’s extensions page.
   Check that the extension ID still matches the native registration.
3. On macOS and Linux, rerun the installer with the original arguments and
   `--refresh-helper` to update the helper script. To move only the binary, set
   `--executable` to the new path and pass `--repoint-from` with the previously
   registered path. Repointing and refresh are separate operations.
4. If the extension ID, workspace, or settings path changes, remove the old
   registration and register the new destination. On Windows, use this route
   for a helper upgrade as well. [Remove a browser registration](#remove-a-browser-registration)
5. Open a chat again and choose **Check archive** to verify the new setup.

If you change the settings file’s contents at the same path, the capture
helper reads the updated file for its next archive operation. Restart a running
MCP bridge when it needs to pick up changed transcript settings for recall.

## Capture modes

Choose a mode in **Automatic capture** in the extension popup.

| Mode | Behavior |
| --- | --- |
| **Off (manual only)** | **Start capture** enables a temporary observer for the current tab. Stop, reload, conversation navigation, or closing the tab ends it. |
| **Remember this chat** | The companion resumes this approved conversation when you open it again. It can remember up to 256 conversation IDs. |
| **Remember with disk recovery** | The companion can also retry batches staged on local disk if it loses the connection to the archive. |
| **All opened chats with disk recovery** | The companion can automatically capture supported chats opened in this browser profile. That includes chats from other ChatGPT accounts used in the same profile. Use this only when the entire profile is suitable for the same local archive. |

Automatic modes require the browser’s optional site permission. **Stop capture**
pauses the current tab. To remove an approval across tabs, use **Stop automatic
capture of this conversation** in the toolbar icon menu or manage approvals in
**Settings & recovery**. In all-opened mode, switching the current conversation
to manual only excludes that conversation. The extension disables automatic
capture if the exclusion list reaches capacity.

**Stop all automatic capture and discard pending batches** clears automatic
approvals and pending batches. Committed records remain in the archive. Revoking
site permission also disables automatic capture. An in-progress archive write
can finish after you stop capture.

## Local recovery

Disk recovery uses extension-local storage with an eight-reservation queue
budget and up to 6 MiB of encoded payload plus bounded metadata. Larger singleton
frames can reserve multiple slots. Pending batches are plaintext on the
computer. A buffered acknowledgement means the extension saved a retry batch.
Use **Check archive** to verify the distinct-message count actually committed
for the current chat.

The worker retries validated batches in order, including after a worker
restart. **Retry pending delivery** lets you try immediately after fixing the
connection. While the queue is full, some observations can remain pending in
the tab. Closing it can lose observations that were never staged. Discarding
pending batches or removing approval can also lose their uncommitted text.

## Coverage and diagnostics

- **Capture earlier by scrolling** visits earlier positions in the current
  conversation for up to 12 moves or 60 seconds. It waits for capture at
  each position before moving. You can stop it from the popup or take over
  scrolling. A completed pass covers the positions the extension could reach.
- **Extended earlier-message sweep** allows up to 48 moves or 180 seconds.
  Keep the selected chat open while it runs.
- **Rescan loaded messages** checks the current rendered view in an active
  collector. An unchanged saved revision is recognized when it appears again.
- **Inspect visible chat list** checks already-rendered navigation links
  against the local archive and reports metadata. Open a chat yourself to
  capture its text.
- **Settings & recovery** shows the configured **Archive folder**, **Archive
  health**, and **Capture coverage**. Coverage gaps flag observations the
  extension could not confirm. **Check archive** counts distinct saved messages.
  Edited versions can add separate archive records for the same message ID.

The collector confirms stable rendered text before saving it. Its scan and
message-size limits can skip oversized, unstable, or unsupported content.
Unloaded messages, alternate branches, hidden content, attachments, and tool
output remain outside the observation. ChatGPT’s rendered page can change
independently of the extension.

Ordinary messages and multi-message requests have limits of 512 KiB of UTF-8
text per message and 768 KiB per request. With a compatible helper and bridge,
an extended request can save one message up to 2 MiB of UTF-8 text in a frame
up to 3 MiB. Older helpers can report a lower limit. Extended requests use
additional reservations from the existing recovery queue.

**Capture performance** offers Balanced and Low impact. Low impact uses smaller
scan slices and fewer concurrent candidates. Turn off **Capture in background
tabs** to pause observation while a chat is hidden. Already buffered deliveries
can finish. **Restore capture defaults** restores Balanced and background
scanning.

## Recall and archive commands

For ChatGPT recall, enable transcript access in the running MCP bridge for the
same workspace and configuration used by the helper. In a chat with the
connector enabled and the project selected, ask:

> Call recall with scope transcript for conversation web-visible:CONVERSATION_ID.

Replace `CONVERSATION_ID` with the UUID after `/c/` in the chat address. For
example, `https://chatgpt.com/c/12345678-1234-1234-1234-123456789abc` uses
`web-visible:12345678-1234-1234-1234-123456789abc`.

For command-line diagnostics, use the installed executable and the same project
and settings paths. If `codex-free` is unavailable in your terminal’s command
path, use the full executable path in quotes.

```bash
codex-free context-history archive-location \
  --work-dir "/absolute/path/to/project" --config "/absolute/path/to/settings.json"

codex-free context-history capture-status \
  --work-dir "/absolute/path/to/project" --config "/absolute/path/to/settings.json" \
  --conversation web-visible:CONVERSATION_ID
```

The folder lookup can report a path before the first capture creates it.
Capture status reports counts and revision metadata. The host’s total message
count and the original order of edited revisions can remain unknown.

### Remove a browser registration

1. Stop capture, then remove the extension from the browser if you no longer
   need it. For a reinstall, keep the extension and its ID.
2. On macOS or Linux, use the printed manifest path to identify
   `org.codexfreeplus.chatgpt_capture.json`. Remove that manifest and the
   matching browser-specific helper directory under
   `~/.local/share/codex-free-plus/chatgpt-capture/`.
3. On Windows, remove the corresponding current-user Native Messaging
   registration for `org.codexfreeplus.chatgpt_capture` and the matching
   browser folder under `%LOCALAPPDATA%\Codex Free Plus\chatgpt-capture`. The
   registration lives under the browser’s `NativeMessagingHosts` key in the
   32-bit registry view. The base keys are `HKCU\Software\Google\Chrome`,
   `HKCU\Software\Chromium`, and `HKCU\Software\Microsoft\Edge`.

Removing the helper or extension leaves saved messages in the archive. To
delete a specifically selected local conversation, stop its capture, then
review the conversation ID and run:

```bash
codex-free context-history delete \
  --work-dir "/absolute/path/to/project" --config "/absolute/path/to/settings.json" \
  --conversation web-visible:CONVERSATION_ID --confirm
```

Deletion retires the local conversation for browser capture. To enable new
capture later, use `allow-web-capture` in place of `delete` with the same
project, settings, conversation, and confirmation. Then enable capture from the
extension again.

## Developer verification

In a source checkout, build the debug bridge and run the integrated fixture
from the repository root:

```bash
cargo build --locked
CODEX_FREE_CAPTURE_TEST_BINARY="$PWD/target/debug/codex-free" \
  node --test packaging/chatgpt_capture/test_capture_pipeline.mjs
```

The fixture simulates the browser page and extension API, then exercises the
collector, service worker, native framing, helper, and Rust archive using a
temporary project.

[Chrome tab permissions](https://developer.chrome.com/docs/extensions/develop/concepts/activeTab) ·
[Chrome Native Messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging)
