# Codex Free Plus

Codex Free Plus connects ChatGPT to a project on your computer through MCP.
ChatGPT can search and edit project files, run permitted commands, and show
you what changed. You choose the workspace and the tools it can use.

[Latest release](https://github.com/reallootfury/codex-free-plus/releases/latest) · [Install by platform](packaging/INSTALL.md) · [Technical reference](docs/REFERENCE.md)

## Quick start

### 1. Install and open Codex Free Plus

Download the installer for your system from the latest release.

| System | What to open |
| --- | --- |
| macOS | Choose the Apple Silicon (`arm64`) or Intel (`x86_64`) DMG. Open it, drag **Codex Free Plus** into **Applications**, then open the app. |
| Windows x64 | Run the Setup EXE, then open **Codex Free Plus** from the Start menu. Follow the launcher’s Python/Tk prompt if it appears. |
| Debian or Ubuntu, including WSL | In the Linux terminal, open the download folder and run `sudo apt install ./codex-free-plus-linux-x86_64.deb`. On ARM64 use `codex-free-plus-linux-arm64.deb`. Open **Codex Free Plus** from the app menu or run `codex-free-plus`. Without a graphical desktop, run `codex-free quickstart` instead. |

For other Linux distributions, portable archives, or building from source,
follow the [platform guide](packaging/INSTALL.md). To install the browser
extension, follow the [Chat Capture quick start](packaging/chatgpt_capture/README.md#quick-start).

#### Terminal-only option

Download a release and run the [Quickstart command for your platform](packaging/INSTALL.md#terminal-only-setup)
in Terminal or PowerShell. To build from source with Git, Rust, and your
platform's build tools installed, run these commands.

```sh
git clone https://github.com/reallootfury/codex-free-plus.git
cd codex-free-plus
cargo run --release --locked -- quickstart
```

### 2. Connect it to ChatGPT

1. In the desktop app, choose your project folder and open **Settings**. Choose
   **Copy Quickstart Command** on macOS or **Copy Quickstart** on Windows or
   Linux. Paste the command into Terminal or PowerShell and run it. If you
   already ran `codex-free quickstart`, continue with the wizard.
2. Follow Quickstart’s links to create an OpenAI Secure MCP Tunnel and enter its
   tunnel ID and runtime API key. Agree to start the bridge, leave the terminal
   open, and wait for `OpenAI Secure MCP Tunnel: ready`.
3. In ChatGPT web, open **Settings → Security and login** and enable
   **Developer mode**. In a managed workspace, check **Settings → Apps →
   Advanced Settings** after your admin grants access.
4. Open **Plugins**, click **+**, and choose **Add custom MCP server**.
   Choose **Tunnel** and select the tunnel you just created. Review the tools
   found by the scan, then create the connector. [OpenAI setup guide](https://developers.openai.com/api/docs/guides/custom-mcp-server) ·
   [Connection details](docs/REFERENCE.md#connecting-to-chatgpt)

### 3. Verify your first chat

Open a new chat. From the **+** menu, choose **Developer mode** and select your
connector. If Quickstart printed a conversation authorization instruction,
follow it first. If the connector serves multiple projects, select yours first.

> Call get_agent_brief, tell me which project you’re connected to, and follow its instructions in this chat.

When ChatGPT returns the local project details, the connection is ready.
[Multi-project setup](docs/REFERENCE.md#multi-project-mode)

## What you can do

- **Work on code.** Find files, apply patches, run tests, and review Git changes.
- **Move files between ChatGPT and your project.** Import supported attachments or
  send a project file back as a download. [File transfers](docs/REFERENCE.md#native-host-file-ingress)
- **Connect more tools.** Use other MCP servers through the same connection.
  [MCP integrations](docs/REFERENCE.md#bridging-other-mcp-servers)

## Context and memory

Ask ChatGPT to save a handoff with `remember` before you leave a chat. In a new
chat, select the same project and ask it to `recall` the handoff and saved notes.
[Project memory guide](docs/CONTEXT_AND_MEMORY.md)

The optional browser companion archives rendered messages from ChatGPT tabs you
enable. Recall can search the messages that reach your project archive.
[Browser capture setup](packaging/chatgpt_capture/README.md#quick-start)

## Documentation

| Looking for | Start here |
| --- | --- |
| macOS, Windows, Linux, or WSL setup | [Install by platform](packaging/INSTALL.md) |
| Commands, configuration, tools, and access controls | [Technical reference](docs/REFERENCE.md) |
| Project layout and performance for large projects | [Large projects](docs/LARGE_PROJECTS.md) |
| How the bridge is built | [Architecture](docs/ARCHITECTURE.md) |
| What changed | [Changelog](CHANGELOG.md) |

## Credits and license

Codex Free Plus is an unofficial derivative of [Codex Free](https://github.com/hypnguyen1209/codex-free),
created by [hypnguyen1209](https://github.com/hypnguyen1209). The original copyright
and [MIT license](LICENSE) are preserved.
