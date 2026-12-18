# Chat Capture for Codex Free Plus

Chat Capture saves supported text from conversations you open on ChatGPT into
a local project archive. It works in Chrome, Chromium, and Edge. Start with one
ordinary chat so you can verify delivery before enabling automatic capture.

## Quick start

### 1. Download the app and the extension

1. Open the [latest GitHub release](https://github.com/reallootfury/codex-free-plus/releases/latest).
2. Install Codex Free Plus for the system running your browser. Use the DMG
   for macOS, the Setup EXE for Windows x64, or the DEB or portable tarball
   on Linux. If your browser runs on Windows and your project runs in WSL,
   [follow the Windows capture setup](REFERENCE.md#windows-browser-and-wsl-projects).
3. Download and extract `codex-free-plus-capture.zip`. Keep the extracted
   folder in a permanent location because the browser loads files from it.
   The ZIP includes the extension and helper installer. The helper requires
   Python 3. [Python downloads](https://www.python.org/downloads/)

If your Windows or Linux desktop manager already includes the companion,
you can use its packaged copy. In the app, open **Memory → Browser companion**
and click **Copy extension folder**.

### 2. Choose where to save chats

1. Choose a **workspace** folder. Use the same project folder as the MCP
   connection if you want to recall the saved text from ChatGPT later.
2. Choose a **settings JSON file** on that computer. If you already use
   Codex Free Plus, use the file shown in your launcher’s **Configuration**
   field. Open it in a plain-text editor and set `"transcriptsEnabled": true`
   inside the existing `"memory"` object. Keep the other settings.
3. For capture alone, you can create a plain-text file named
   `codex-free-capture.json` in your home folder with the following contents.
   For an existing file, merge the setting as described above.

   ```json
   {
     "memory": {
       "transcriptsEnabled": true
     }
   }
   ```

Persistent memory and the archive quota must be enabled. The defaults work for
the example above. If your settings contain `"enabled": false` or
`"archiveMib": 0` inside `memory`, review them before opting in. Captured
messages are stored as local plaintext.

### 3. Load and pin the extension

1. In Chrome or Chromium, open `chrome://extensions`. In Edge, open
   `edge://extensions`.
2. Turn on **Developer mode**, then click **Load unpacked**.
3. Select `packaging/chatgpt_capture/extension` inside the extracted capture
   folder, or use the path copied from the desktop manager. Select the
   **extension** directory containing `manifest.json`.
4. Find **Codex Free Plus Chat Capture** and copy its **ID** from the extension
   card or its **Details** page. Pin the extension from the browser’s puzzle
   menu so you can open it from the toolbar.

### 4. Connect the browser to the local archive

The registration tells the browser which local program to call and which
workspace and settings file to use. Capture can run with the bridge server
closed. A running bridge and connector are needed when you want ChatGPT to
recall that archive through MCP.

**Windows or Linux desktop manager**

1. Open **Connections → Bridge configuration**. Check the **Workspace**,
   **Configuration**, and **Server binary** paths.
2. Open **Memory → Browser companion**, choose your browser, and paste the
   extension ID you copied.
3. Click **Register browser** and confirm the displayed destination. Wait
   for **Helper registered**.

**macOS**

1. Open Terminal and go to the extracted capture folder. The example assumes
   it is still in Downloads and you installed the app in Applications.
2. Replace `PASTE_EXTENSION_ID_HERE`, set the workspace and settings paths
   to the values from step 2, then run the command. Use `edge` or `chromium`
   for those browsers. If the app is in your home folder’s Applications
   directory, change the start of the quoted executable path from
   `/Applications/` to `$HOME/Applications/`. If your desktop app uses a
   separate **Server binary**, use the absolute path it displays.

   ```bash
   cd "$HOME/Downloads/codex-free-plus-capture"
   python3 packaging/chatgpt_capture/install_native_host.py \
     --browser chrome --extension-id PASTE_EXTENSION_ID_HERE \
     --executable "/Applications/Codex Free Plus.app/Contents/Resources/codex-free" \
     --project "$HOME/Projects/my-project" \
     --config "$HOME/codex-free-capture.json" --confirm
   ```

3. Look for **Registered** and **Manifest located at** in Terminal.

[Manual registration on Windows and Linux](REFERENCE.md#manual-registration) ·
[Updating an existing registration](REFERENCE.md#updating-the-extension-and-helper)

### 5. Verify the first saved message

1. Open an existing chat on [ChatGPT](https://chatgpt.com/), or send a short
   test message in a new chat and wait until the conversation opens.
2. Click the pinned extension and choose **Start capture**. **Capture on**
   means it is watching the tab.
3. Wait a few seconds, then choose **Check archive**. A positive count such
   as **2 saved messages** confirms delivery for that conversation.
4. To find the files on disk, open **Settings & recovery → Archive folder**.
   On macOS, use **Show archive folder** if available. On other systems,
   paste the displayed path into your file manager.

## Common first-run problems

| What you see | What to do |
| --- | --- |
| **The local native host is missing** | Register the helper for the same browser and extension ID shown on the extensions page. If you loaded a new copy and its ID changed, review the [registration update steps](REFERENCE.md#updating-the-extension-and-helper). |
| **The local archive is unavailable** | Check that the workspace exists, the settings path is readable, and `memory.transcriptsEnabled` is `true`. Check persistent memory and the archive quota as well. |
| **0 saved messages. Archive reachable** | The browser can reach the helper. Leave the conversation visible and let the answer finish, then use **Rescan loaded messages** and **Check archive** again. |
| **Buffered** or **!** | Open **Settings & recovery** to see archive health, pending delivery, or a capture limit. [Status and recovery guide](REFERENCE.md#coverage-and-diagnostics) |

## After the first capture

- To keep collecting in this chat when you reopen it, choose **Remember this
  chat** under **Automatic capture** and grant the browser permission.
- To try older messages in the current conversation, select **Capture earlier
  by scrolling** while capture is on. The extension can save the messages
  that ChatGPT renders as the page scrolls.
- Choose **Stop capture** to pause the current tab. Use **Settings & recovery**
  to remove automatic approvals. [Capture modes](REFERENCE.md#capture-modes)
- To search the archive through MCP, enable transcript recall for the same
  project and settings. [Recall and archive commands](REFERENCE.md#recall-and-archive-commands)

Capture covers supported rendered user and assistant text. Complete account
history, unopened chats, hidden branches, attachments, and tool output are
outside its scope. [Capture reference](REFERENCE.md) · [Extension changelog](CHANGELOG.md)
