# Large projects and PS Vita ports

Edit your bridge configuration, which defaults to
`~/.codex-free/codex.config.json`. Restart the bridge to apply saved changes.
Refresh the ChatGPT connector's tools if its catalog still shows older schemas.

## Read capacity

An example profile for larger projects uses these ceilings:

```json
{
  "output": {
    "maxToolOutputTokens": 65536,
    "maxFileLines": 20000,
    "maxFileBytes": 4194304,
    "maxEntries": 10000,
    "maxTreeNodes": 20000
  },
  "skills": { "maxPromptSkills": 0 }
}
```

These are ceilings, not mandatory response sizes. The shared model-output
budget still limits every response, including JSON escaping and line numbers.
No profile can enlarge the host model's context window or service limits.

`read_file` scans line-mode input through a 64 KiB buffer and retains only the
requested output window. It no longer reads and duplicates the entire file.
Line mode counts all lines for its continuation notice. For direct access to a
large file, or a minified file with a huge single line, use byte mode:

```json
{"path":"large.log","byte_offset":104857600,"byte_limit":65536}
```

Byte mode seeks directly and returns an exclusive end byte plus the next
`byte_offset`. Follow that exact offset to avoid gaps. Valid UTF-8 characters
are kept together; a requested window too small for the next character returns
an explicit error. Non-UTF-8 text retains the existing lossy decoding behavior.
Use binary-analysis tools for exact binary bytes.

`read_files` accepts up to 64 `read_file` argument objects. Four readers run
concurrently, each receiving an equal share of the response budget. Results
keep input order and individual error/continuation information:

```json
{
  "files": [
    {"path":"src/loader.c","offset":100,"limit":150},
    {"path":"src/renderer.c","offset":200,"limit":150}
  ]
}
```

Search for symbols first, then batch the relevant source windows. Use a single
read when a file needs a larger share of the available response. The profile's
larger search ceilings complement the existing bounded glob, grep, and tree
walkers; ignored build outputs and binary assets remain excluded from normal
source searches.

## Skills and analysis tools

All configured skill roots remain enabled. `maxPromptSkills: 0` replaces the
expanded startup catalogue with discovery instructions, keeping a library of
thousands of skills from occupying the model context before work begins.
`skills_list` searches names/descriptions with case-insensitive keywords and
returns pages using `offset`, `limit`, and `next_offset`. `skills_read` still
loads any named skill directly.

To use REA, register it as a local MCP stdio server with the absolute path to
your launcher. Keep its Node, JDK, and Ghidra installations separate from the
Java and VitaSDK toolchains used by the project where their versions differ.
Discover the installed REA tools in the bridge's MCP catalogue and fetch the
matching schema before calling an operation. If your workflow also calls REA
through the shell, permit its launcher in your command configuration.

The public OpenAI documentation MCP is registered in the same catalogue, as
documented at <https://developers.openai.com/learn/docs-mcp>. Existing build,
ELF inspection, debugger, archive, shader, Android, and Vita tool allowances
are preserved; JDK diagnostic commands are also permitted for Java-heavy
projects such as Eaglercraft. An allowlist entry permits a command but does not
install its executable or prove support for a target.

Review the REA process's filesystem permissions and configure a writable
directory for its temporary Ghidra projects. It runs with the host account's
permissions and any OS-level sandbox restrictions applied to that process.

## Build and verification

From the source checkout:

```bash
cargo test
cargo build --release
```

The release executable is `target/release/codex-free`. Large-read regression
tests cover a direct seek into an 8 GiB sparse file, partial single-line
continuations, UTF-8 pages, shared batch budgets, and connector serialization.
Skill tests cover complete search pagination and small response budgets.
