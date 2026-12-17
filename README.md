# Codex Free Plus

Codex Free Plus connects ChatGPT to a project on your computer through MCP.
ChatGPT can search and edit project files, run permitted commands, and show
you what changed. You choose the workspace and the tools it can use.

[Downloads](https://github.com/reallootfury/codex-free-plus/releases) · [Install by platform](packaging/INSTALL.md) · [Technical reference](docs/REFERENCE.md)

## Quick start

1. **Install.** Check the downloads for a build that matches your system. For
   other platforms, follow the [source build instructions](packaging/INSTALL.md#building-the-source).
2. **Run Quickstart.** The macOS app has a Quickstart command in Settings. From
   a terminal with `codex-free` on your path, run `codex-free quickstart`.
   From a source checkout, run:

   ```bash
   cargo run --release --locked -- quickstart
   ```

3. **Connect ChatGPT.** Pick a project in Quickstart, then follow its instructions
   to configure an OpenAI Secure MCP Tunnel and add a developer-mode connector in
   ChatGPT. Keep the local bridge running while you use the connector.
   [Connection details](docs/REFERENCE.md#connecting-to-chatgpt)
4. **Start a chat.** Enable the connector and say:

   > Call get_agent_brief and follow it for the rest of this chat.

   If your connection serves multiple projects, select the project first.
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
[Browser capture setup](packaging/chatgpt_capture/README.md)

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
