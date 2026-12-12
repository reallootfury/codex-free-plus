# Context and memory

Codex Free Plus limits how much tool output enters the host's context window. It also saves project state and retrieves it across conversations. This guide covers the storage, recovery, and capture interfaces.

- [Working state and handoffs](#working-state-and-handoffs)
- [Archive notes and project recall](#archive-notes-and-project-recall)
- [Conversation history and transcript recall](#opt-in-conversation-history)
- [Browser, Codex, and local application capture](#authorized-live-capture)
- [Local semantic and hybrid search](#on-device-meaning-search)
- [Bulk export recovery](#bulk-historical-export-recovery)
- [Durable queue and archive verification](#durable-source-queue)
- [Optional Responses API client](#native-text-conversation-client)

## Tool output and pagination

Every non-self-managed tool result has a 10,000-token model-output ceiling by default. The policy covers both textual `content` and model-visible `structuredContent`. Component-only result `_meta` remains outside model context. File and list tools report the arguments needed to continue the result.

```
(showing lines 1-1000 of 4820 — call again with offset=1000 for the rest)
```

That line matters as much as the cap. Silent truncation reads as "that was the whole file", which is worse than no cap at all. `read_file` has a byte ceiling as well as a line one, because a minified bundle is a single line several megabytes long that a line cap alone would hand back in full. `grep` additionally caps context, match count and individual lines while preserving the actual match inside a long minified line. `exec_command` and `write_stdin` keep Codex's 10,000-token default but clamp larger requests to server policy. `run_command` drains stdout and stderr through bounded head/tail buffers before applying the same model-output policy, so a chatty or timed-out child cannot consume unbounded process memory or context. Oversized arbitrary `structuredContent` becomes a bounded error requesting narrower arguments rather than invalid partial JSON.

## Working state and handoffs

The Windows/Linux manager's Memory page displays the selected configuration's
archive quota, measured SQLite main-database page usage, utilization and
reusable pages from the existing memory-health report. Unavailable or disabled
measurements remain unknown, and an over-quota database is identified without
automatically deleting or compacting it. These values do not estimate remaining
message-text capacity or establish complete host conversation coverage.

`remember` writes a keyed note. `recall` returns the notes and current plan. `update_plan` saves the plan across conversations. Writing to an existing key replaces the note. An empty value deletes it.

Task state lives in `~/.codex-free/projects/<name>-<hash>/memory.json`, keyed by the absolute active project root. Nothing is written into the repository you pointed the server at, and two checkouts of the same repo do not share notes. Multi-project conversations therefore share task state only when they select the same canonical project root.

### Cross-chat continuation

Save an explicit continuation
checkpoint with `remember({"handoff":"Objective; verified results; unresolved failures; exact next step; relevant archive keys."})`.
The latest checkpoint (up to 4096 UTF-8 bytes, separate from the working-note
budget) is stored atomically alongside the plan and notes. Save it proactively
after verified milestones and before lengthy operations; the bridge cannot
detect when the host chat reaches its length limit. In a fresh authorized
chat select the same project if needed, then call `get_agent_brief` or ordinary
`recall`. Both restore the saved checkpoint. It is historical evidence, not
permission to resume work without current user intent. Save a new checkpoint
to replace it, or `remember({"handoff":""})` to clear it. Filtered working
recall and archive queries omit the checkpoint. No full transcript ingestion,
automatic host chat creation, or model context-window expansion is performed.
A handoff also accepts `archive_keys` (up to 8 existing exact keys) and
`expected_revision` to a handoff update. For example, after archiving
evidence with scope=archive, save:
`{"handoff":"Verify renderer next","archive_keys":["renderer-abi"],"expected_revision":"none"}`.
Use the latest displayed Handoff revision instead of "none" when a
checkpoint exists. Compare-and-set happens under the existing write lock.
A conflict rejects the change; recover the latest state before retrying.
Unguarded legacy writes still use last-writer-wins. A cleared checkpoint
has revision "none"; this is a visible-state guard, not a history ledger.
Only explicitly linked archive notes are restored in the project brief,
in key order, within a separate approximate 2048-token ceiling (or the
configured lower tool ceiling). Missing keys are omitted, not recreated.
If evidence is clipped or unavailable, use explicit recall. The startup
working-state section is capped at 12 KiB UTF-8, with the checkpoint and
plan first and recent notes prioritized when the full state will not fit.
An abbreviated plan shows active and pending steps first, with the
completed count. Use `recall` with `scope=working` and an exact `key` or
`plan_only=true` to recover a large note or the complete plan as JSON text.
Follow `next_value_offset` with the returned `value_sha256` for successive
chunks. A changed value requires starting again at offset zero.
Omitted notes remain on disk. The abbreviated brief lists up to 24 exact
keys for omitted notes within its existing byte budget. Use `keys_only=true`
to page through the full key list.

Filtered working-note pages (`query`, `offset`, `limit`, `keys_only` or
`include_plan`) reserve space for the continuation cursor and mirrored JSON
escaping before rendering complete notes. If the next note cannot fit after
other returned notes, it stays on the next page; if its value cannot fit on
an otherwise empty page, a key/byte-count locator replaces the body. Recover
the full value with exact `key` paging. Large plans get a separate recovery
locator. A fitting plan is also deferred when it would otherwise prevent
the first matching note or its exact-key locator from fitting on a page.
If even a key will not fit, the request fails explicitly rather than
skipping it. `next_offset=none` means every matching key was represented, not
that all values were returned. Offset paging reflects a fresh working-memory
snapshot per call; changes between calls may reorder results.

All read-only working recall modes (filtered, ordinary, exact note, plan,
and handoff) share a single session-local parsed snapshot for well-typed
documents up to 64 KiB of serialized input. Every request still reads the
current file and checks its exact bytes, path, and project root before reuse.
Same-size replacements, malformed files, and missing files cannot return a
stale cached snapshot. Writes retain their independent locked load path;
output budgets and version-checked continuation semantics are unchanged.

Ordinary working recall also checks the effective mirrored JSON budget.
When the entire state fits, its historical text format is unchanged.
Otherwise it retains the complete continuation checkpoint and revision,
complete fitting plan and note sections, a partial-note label and explicit
plan/key recovery guidance. Oversized plan renderings and note bodies are
rejected before copying them into the response. If even the checkpoint
and recovery guidance cannot fit, use `scope=working, handoff_only=true`
or request a larger permitted budget. Checkpoint paging returns JSON text
containing the complete `value`, `updated_at`, `archive_keys` and
`handoff_revision` (for compare-and-swap writes). Start at
`value_offset=0`, concatenate each returned value chunk, and follow
`next_value_offset` with the original `value_sha256` until null.
The hash covers the whole JSON envelope, not only the summary, so a
change to linked keys or the revision invalidates a continuation.
All exact-value pagers check a supplied version before validating the
cursor against the current value's UTF-8 layout. A changed value therefore
reports a restartable version mismatch, even if it shrank or the old
cursor now falls inside a multibyte character. Missing or malformed
continuation digests are rejected before hashing the stored text.
This is an explicit working-only selector, incompatible with note,
plan and list selectors; it does not read linked archive contents.
Plan and note paging remain independently available. This is a response
budget change, not a storage or capture policy change.

The local memory-health report distinguishes working-note capacity and
note-archive access from transcript opt-in. Its working metrics cover
UTF-8 key/value bytes, configured quota, recoverable note count, and
plan/handoff presence (not contents). A disabled, corrupt, or unreadable
working-state document produces unknown metrics rather than a false
zero. With archive access enabled, SQLite page metadata is available
even when transcripts are disabled; transcript counts remain null and
the transcript table is not queried in that case. The Python and native
macOS managers display the additional metadata while accepting older
reports. No capture opt-in, archive writes or background indexing are
performed by this diagnostic.

The native browser helper requests the archive-only form of memory-health
using a child-only environment hint, `CODEX_FREE_MEMORY_HEALTH_ARCHIVE_ONLY=1`.
This omits the `working` field and skips the working-state file read,
deserialization and note-byte scan. Archive metrics, policy checks and the
browser response allowlist are unchanged. The default CLI and managers
still request full diagnostics. Older bridges ignore the hint and return
the full report, which the helper filters as before. No version-probe
process, additional capture permissions or persistent settings are needed.

### Independent task histories

For work spanning many chats
or multiple independent tasks, save named revisions rather than relying only
on the single global handoff. Example `remember` request:

```json
{"scope":"checkpoints","task":"renderer","expected_id":0,"handoff":"Verify renderer on the next build.","archive_keys":["renderer-abi-v1"],"notes":[{"key":"renderer-abi-v1","value":"Verified ABI and the test used to verify it."}]}
```

The named checkpoint and up to 64 optional archive-note upserts commit
together. Linked keys must exist by the end of that transaction. Each task
has its own current revision, and an update requires its current numeric ID
(0 for a new task). A stale ID rejects the whole transaction. A repeated
identical summary/link set without note mutations is a no-op when the
expected ID matches. Historical summaries remain immutable until explicit
deletion. Without frozen evidence, archive values remain mutable.

#### Frozen evidence

Add `"snapshot_evidence":true` to a
named checkpoint write to retain the exact linked values and their source
timestamps in the same transaction. Identical values share one SHA-256
addressed payload (equality is checked before reuse), even across tasks.
Checkpoint recall with `include_evidence:true` reports
`linked_evidence_mode:"frozen"` and returns the captured values, not
later edits. Older checkpoints without this option remain live links;
the server cannot retroactively reconstruct their original values.
Identical frozen revisions without note mutations are deduplicated only
when their linked values and timestamps also match. Deleting an archive
key explicitly purges its frozen links across all task revisions, while
deleting a task purges its own links; unreferenced payloads are reclaimed.
Other keys sharing the same payload remain valid. Checkpoint summaries
and link names are separate records and are not automatically redacted by
archive-key deletion. Older binaries cannot correctly interpret frozen
links. Read them with a version that supports `snapshot_evidence`.

For large or heavily escaped values, read losslessly in UTF-8 byte chunks:

```json
{"scope":"checkpoints","task":"renderer","checkpoint_id":123,"evidence_key":"renderer-abi-v1","value_offset":0,"output_tokens":128}
```

Use the actual revision ID and pass back `next_value_offset` as
`value_offset` and the returned `value_sha256` on each continuation
until the cursor is null. For a current archive value use
`{"scope":"archive","key":"renderer-abi-v1","value_offset":0}`.
Live-note paging rejects changed content rather than mixing versions.
The JSON page limit includes the additional structuredContent escaping
performed by the MCP server, so even small budgets preserve valid JSON
and exact advancing cursors. If a combined evidence page cannot fit all
frozen values, retrieve each listed evidence key using this exact path.

#### Batched lossless recovery

Use scope=checkpoints
with queries to retrieve 1..16 exact historical summary or frozen
evidence chunks under one read snapshot:

`{"scope":"checkpoints","queries":[{"task":"renderer","checkpoint_id":123,"summary_only":true,"value_offset":0},{"task":"renderer","checkpoint_id":123,"evidence_key":"renderer-abi-v1","value_offset":0}],"output_tokens":256}`

Archive queries also accept exact key with value_offset and value_sha256.
Pages follow input order; carry each original query and its own returned
cursor/hash into the next batch, omitting finished members. Missing or
changed members produce an explicit error for the batch, not a partial
success. Each request is a new read snapshot, so hashes still protect
against changed live values across requests. Exact UTF-8 and double JSON
escape accounting now selects the longest fitting prefix in a single
pass instead of repeatedly serializing candidate prefixes. No schema
migration or change to stored memory.

The new-chat brief lists up to eight recent task heads as metadata within
an approximate 512-token ceiling; choose the task relevant to the user's
current request before recovering it. Call `recall` with
`{"scope":"checkpoints","task":"renderer","include_evidence":true}` to recover
its latest checkpoint and linked current or frozen archive evidence in one read
transaction. Linked evidence has its own approximate 2048-token ceiling
and must also fit the overall output budget; the checkpoint is preserved
and an unavailable flag or archive continuation indicates remaining evidence.
Retrieve older revisions with `limit` and `before_id` (pass
`next_before_id` until null), or select a specific `checkpoint_id` with its
task. Without a task, recall lists current task heads (metadata by default).
Each page is a fresh snapshot; task heads can advance during browsing.

#### Historical relevance and storage diagnostics

Search
all saved revisions (not just the current task heads):

`{"scope":"checkpoints","terms":["renderer","ABI"],"limit":8}`

Results are ranked metadata, not full summaries. Task-name matches have
weight four and summary matches weight one; newer revision IDs break ties.
Pass both fields of `next_cursor` as `before_score` and `before_id`
with unchanged terms until null. Each page is a new read snapshot; new
revisions preceding the cursor require a fresh search.

For several historical searches, submit up to 16 ranked queries together:

`{"scope":"checkpoints","queries":[{"terms":["renderer","ABI"],"limit":4},{"terms":["allocator","regression"],"limit":4}]}`

Each page retains its own score, limit and paired `next_cursor` fields. The
batch shares one read snapshot and output ceiling. Without a ready derived
index, an all-ranked batch scans history once and shares Unicode folding and
repeated literal matching across queries. With a ready index, batches with
substantial normalized term overlap and a shared dense posting use one
deduplicated candidate union, then the same exact per-query ranking.
Sparse or disjoint indexed batches keep selective lookups. Exact
summary/frozen-evidence chunks can be mixed with ranked
queries, using the ordinary per-query path in the same read transaction.
Use fewer queries or a larger permitted output budget if a match cannot fit.
This does not enroll new conversations or change archive retention.

For large histories, explicitly enable the optional derived index with
`remember {"scope":"checkpoints","build_index":true}`.
It stores deduplicated literal trigrams in ordinary SQLite tables and
uses an indexed necessary-condition filter before exact Unicode-folded
ranking. Newly saved revisions are indexed in the same transaction.
Older writers enqueue pending IDs via ordinary triggers, and a pending
index automatically falls back to exact scanning. Build again to catch
up. Index deletion triggers remove postings for deleted revisions.
The index uses the existing archive quota and increases storage and
write costs. Build is explicit, atomic, and may fail at the quota.
Remove only the derived index via `remember {"scope":"checkpoints","drop_index":true}`;
the original summaries and evidence remain. Freed pages are reusable,
not necessarily returned to the OS. No index is created on a read.

Use `recall {"scope":"status"}` to inspect the configured quotas,
recoverable working-note payload bytes, main database bytes, reusable
page bytes, page growth headroom, counts of notes/tasks/revisions/frozen
evidence and index readiness. No saved note bodies are returned.
The working counts reflect lenient recovery, not a file-integrity audit.
Disabled storage is not opened. Main database quota excludes rollback
journals, backups and other files; reported free pages do not guarantee
that a particular future note or transaction will fit.

Retrieve an oversized exact checkpoint summary via
`{"scope":"checkpoints","task":"renderer","checkpoint_id":123,"summary_only":true,"value_offset":0,"output_tokens":128}`
and follow `next_value_offset` with `value_sha256`. The returned
`value` chunks reconstruct the original UTF-8 summary exactly.

To remove a named task's complete checkpoint history, use
`{"scope":"checkpoints","task":"renderer","expected_id":123,"delete_task":true}`
with the actual current ID. This does not remove independent archive notes;
delete those explicitly through the normal archive API. Clearing the
global handoff does not clear named histories. Named checkpoint tables
are added lazily to the existing private archive database; no new dependency
or destructive migration is required. Older versions do not understand
these tables or their APIs. The bridge cannot capture unseen host messages
or automatically summarize a complete chat; proactively save milestones
and detailed engineering evidence before context compaction.

### Atomic working-memory batches

Send
`{"scope":"working","notes":[{"key":"build","value":"verified"},{"key":"next","value":"test renderer"}]}`
to `remember` to persist 1–64 distinct nonempty notes with one lock and one
durable JSON replacement. Batch keys are trimmed and limited to 256 UTF-8
bytes, values to 8192 bytes, and the aggregate working-memory budget still
applies. Missing or non-string single-note values are rejected, not interpreted
as deletion; an explicit empty string retains the deletion behavior.

## Project identity and startup state

ChatGPT project bindings live separately under `~/.codex-free/conversation-projects/<access-root-hash>/<conversation-hash>.json`. The raw `openai/session` value is never written to disk; only its SHA-256-derived key is used as the filename. Each small record contains the canonical access root and selected project root. Delete this directory to forget all conversation bindings. A missing or stale project fails closed rather than silently rebinding the conversation to another directory.

In single-project mode, `instructions` is rebuilt for every MCP session, so a new conversation opens with the saved plan and notes already in front of it, under a `## Saved state` heading between the environment and `AGENTS.md`. In multi-project mode the initialize-time instructions deliberately remain project-neutral: ChatGPT supplies its stable conversation identifier on tool calls, after the MCP initialize exchange. Calling `get_agent_brief` restores an existing conversation binding automatically; for a new conversation it reports that `set_project_root` is required and directs the agent to `list_projects` when the exact path is unknown. After binding, `get_agent_brief` returns the environment, saved state, skills, and `AGENTS.md` for the selected project. If the client ignores `instructions`, one `recall` gets the same saved state after selection.

The division of labour is worth keeping straight: `AGENTS.md` is what is true of the **project** and belongs in the repo; notes are what is true of the **task in flight** and belong here.

## Archive notes and project recall

Keep the small working handover and
explicitly archive longer-lived engineering knowledge separately. For example:

```json
{"scope":"archive","key":"renderer-abi","value":"Verified renderer ABI and the test used to verify it."}
```

Send that object to `remember`. To save a checkpoint atomically, use
`{"scope":"archive","notes":[{"key":"renderer-abi","value":"Verified ABI"},{"key":"build-baseline","value":"Verified build"}]}`.
Batch writes accept 1–64 distinct nonempty notes and either commit all updates
or none; delete notes using the existing single-key operation. Later call `recall` with
`{"scope":"archive","query":"renderer","limit":8}`, or
`{"scope":"archive","key":"renderer-abi"}` for an exact, case-sensitive key.
Use `{"scope":"archive","keys":["renderer-abi","build-baseline"],"limit":2}`
to retrieve multiple known keys in one consistent read transaction. Accepts
1–64 keys; missing keys are omitted and duplicates collapse. Results remain
sorted by key and use the same offset/next_offset and output limits. Without
an explicit limit, batch lookup requests all distinct keys (up to 64).

### Explicit cross-device note reconciliation

On each authorized project endpoint, request
`{"scope":"archive","manifest":true,"after_key":"","limit":32}` from recall.
Each note contains its exact key, byte count, local update timestamp and
SHA-256 of the UTF-8 value, not the value itself. Follow next_after_key
until null. Each page is a fresh snapshot, not a remote database lock.
Compare hashes (not timestamps); equal values need no transfer. Fetch
only selected differing source values with exact-key value paging, and
verify their hashes before transfer. Resolve divergent values explicitly.

For selective reconciliation, add `"keys":["build-baseline","renderer"]`
to the manifest request. Up to 64 exact keys are accepted; duplicates
collapse and absent keys are omitted. Results remain sorted and
metadata-only. Repeat the same keys with next_after_key for continuation.
This uses indexed key selection rather than retrieving unrelated records
or sending entire note bodies to the client.

To compare independent groups under one consistent read snapshot, use
`{"scope":"archive","queries":[{"manifest":true,"keys":["renderer"]},{"manifest":true,"keys":["build-baseline"]}]}`.
The existing 16-query limit and shared output budget apply. Each page has
its own cursor, and full-value chunk requests may share the same batch.
Follow each page's continuation independently in a subsequent request;
later requests are new snapshots. This reuses one database connection and
prepared statement cache without persistent caching or a schema migration.

When a peer already has exact hashes, send
`{"scope":"archive","manifest":true,"known_values":{"renderer":"none"}}`.
`known_values` accepts 1..64 normalized exact keys mapped to lowercase
SHA-256 hashes or "none" for a key absent at the peer. The result contains
`compared`, `unchanged`, and a `differences` map of only differing local
hashes ("none" means absent locally). An omitted requested key is equal to
its supplied baseline, including absence on both peers. No values or
timestamps are returned. This comparison uses a single read snapshot,
supports archive query batches, and is all-or-error: if its result exceeds
the permitted budget, retry with fewer keys, never assume a truncated
receipt proves equality. It cannot be combined with cursor/page filters.
Use actual observed local hashes as destination guards when explicitly
transferring selected values; differences do not authorize overwrites or
deletions. There is no automatic peer connection or background transfer.

On the destination, use remember with scope=archive, notes, and
expected_values: an object mapping every normalized note key to the
observed destination SHA-256 or the string "none" when absent.
The entire batch is rejected on a conflicting destination value.
Already-identical values are no-ops even after a lost receipt; their
timestamps are preserved. Successful receipts contain updated and
unchanged counts. This is content-based compare-and-set, not revision
history: changes that revert to the exact same bytes are indistinguishable.
No deletes, automatic discovery, background synchronization, credentials,
transcripts, checkpoint history or frozen evidence are transferred by this
interface. Ordinary unguarded writes retain their existing semantics.

The search is a literal case-insensitive substring over keys and note values
using Rust Unicode lowercase semantics. `keys_only:true` returns metadata
without values. Follow `next_offset` until it is null; archive pages contain
1–64 notes and are further bounded by the configured tool output budget.
Use `{"scope":"archive","terms":["renderer","ABI","Metal"],"limit":8}`
for ranked multi-phrase retrieval. Accepts 1–8 literal phrases, each
at least three Unicode characters and at most 128 UTF-8 bytes after
trimming and lowercasing. Any phrase can match. Notes covering every phrase
come first. Within each group, FTS5 BM25 weighs key matches more than value
matches, with key order breaking ties. This is lexical
retrieval, not embeddings or model-generated semantic search. It uses
offset pagination; rankings can change after archive edits. Do not combine
terms with query, key, keys or after_key.
For several independent searches, use a single read snapshot:

```json
{"scope":"archive","queries":[{"terms":["renderer","ABI"],"limit":4},{"query":"audio","limit":4},{"key":"build-baseline","keys_only":true}]}
```

Accepts 1–16 query objects with independent archive filters and pagination.
The response's `pages` array follows input order; each subpage has its own
continuation. All pages share the overall output budget, with a fair share
for each remaining query. A query that cannot fit returns an explicit
error rather than silently disappearing. This avoids repeated connection
opens, schema checks, statement compilation and tool round trips.

### Natural-language and batched context recovery

Use
`recall {"scope":"context","goal":"Find the renderer ABI in src/render.rs","include_history":true}`
to extract up to eight bounded literal search terms locally (goal limit
4096 UTF-8 bytes). Quoted phrases and technical identifiers receive
priority; the returned search_terms list makes selection inspectable.
Unquoted instruction stopwords are ignored regardless of capitalization:
an all-uppercase continuation prompt cannot promote those words to
technical-identifier priority. Explicitly quoted stopwords remain searchable.
This is deterministic lexical retrieval, not a semantic model. Use
explicit terms instead of goal when identifiers are known. The goal is
not added to the memory database automatically. No external model is
called. Normal configured tool logging may still record arguments.

Include history_matches alongside current task_matches and ranked
archive notes with include_history=true. Both task lists are metadata;
resolve the intended task and revision explicitly. Each list returns up
to eight entries, with more flags under a shared output budget. Use
the historical ranked search for pagination.

Set `include_working=true` to search current working-note keys and values
with the same terms. The `working` section has matching notes and
`more_matches`. When a working or archive note's full value exceeds its
share of the output budget, the result can include its key, byte length,
and `value_omitted: true`. Use the exact key with `scope=working` or
`scope=archive` to recover the value in chunks.

For multiple independent goals, use scope=context and queries (1..16
objects, each with goal or terms, optional include_history, limit and
keys_only). The pages preserve input order within one read transaction
and share a fair output budget. Oversized requests fail explicitly.
The optional checkpoint index now probes bounded posting counts for
sampled trigrams to select a more selective necessary condition; exact
Unicode-folded ranking still determines results. No index migration.

### Ranked task heads and archive paging

Use
`{"scope":"context","terms":["renderer","ABI"],"limit":8}` to retrieve
ranked archive notes and up to eight relevant current task heads within
one read transaction. Task names and summaries are Unicode-folded and
matched literally. Current heads and `include_history` results each rank
first by the number of distinct requested terms they match (`matched_terms`).
For equal coverage, task-name matches score four times summary matches and
newer revision IDs break remaining ties. Explicit checkpoint history pages
keep their existing score and revision cursor order. Only matched checkpoint
metadata is returned. A bounded top-k heap limits temporary storage.
`more_task_matches` indicates omitted matches. Refine terms or browse the
ordinary checkpoint directory. The archive
subpage keeps its own normal offset cursor. The client must supply
relevant terms and choose the intended task; this is not automatic access
to unseen chat messages or an automatic model-generated summary.
Pagination reflects the current archive on each call; concurrent edits can
change offsets. The working plan is not returned in archive scope.

For unfiltered browsing of large archives, use
`{"scope":"archive","after_key":"","limit":8,"keys_only":true}` and pass
`next_after_key` as the next `after_key` until it is null. This seeks using
the unique key index instead of scanning skipped records. Do not combine
cursor browsing with query, key, keys or offset. Each page is current, not
a frozen snapshot; new keys before the cursor may be missed and later keys
can appear. A deleted cursor key still works as a strict ordering boundary.

The archive is lazy-created as a private SQLite database in a
`context-archive-v1-<canonical-root-hash>` child of the configured project
state directory. Explicitly saved notes have no automatic expiry, but storage
is finite: each key is at most 256 UTF-8 bytes and each value at most 8192
bytes. Reusing the key replaces the note; sending an empty string in the
same scope removes it. The main database and indexes share the quota; if a
transaction cannot fit, it fails without evicting existing notes. Temporary
journals, backups, and other project state are outside that quota.

Normal working-note calls and plan persistence are unchanged. Archive notes
are not automatically inserted into the startup prompt except for the
explicit bounded handoff links; use a targeted recall to recover other
relevant knowledge in a later conversation. The connector
does not receive the complete chat transcript, change the model's context
window, or provide automatic summarization. Treat saved notes as potentially
stale data, not authoritative instructions. Do not store credentials or
secrets. The archive is local plaintext, not an encrypted vault; logical
deletion is not secure erasure of old disk blocks, backups or index segments.
Back up state with the server stopped if durable retention is important.

<a name="opt-in-conversation-history-candidate-40"></a>
## Opt-in conversation history

The MCP bridge does not receive a complete host conversation or control the
host model's active context window. The new local import interface lets an
operator explicitly supply selected conversation text. It is disabled by
default. In the existing configuration's memory object, set
`"transcriptsEnabled": true` only after reviewing the privacy implications.
Keep other memory fields unchanged. Use the same authorized project root,
configuration, user account and relative-path working directory as the
server. Imported text shares memory.archiveMib (64 MiB default, 1..4096 MiB;
zero disables the archive), including the derived FTS index.

For a legacy ChatGPT conversations.json array with mapping and current_node:

```bash
codex-free context-history import --work-dir /path/to/project \
  --config /path/to/config.json --conversation CONVERSATION_ID \
  --file /path/to/conversations.json --format chatgpt --confirm
```

Review the selected conversation for private content or secrets before
confirming. Only its active branch is imported: visible user/assistant
string parts with supported content type and recipient/channel. The
receipt counts inactive nodes, skipped active nodes and nontext parts.
It is not an attachment, tool-output or complete branch-history importer.
The export format can change; unsupported formats fail explicitly. Original
exports remain unchanged. For newer exports or other clients, supply
normalized JSON Lines (one record per line):

```json
{"message_id":"turn-001-user","role":"user","text":"Investigate renderer ABI."}
{"message_id":"turn-001-answer","role":"assistant","text":"Verified shader layout."}
```

Import with --format jsonl (default). An authorized local host can pass
the same records through stdin using --file -; it must itself provide
the visible text and stable conversation/message identifiers, and obtain
operator authorization. The importer reads only the supplied input.
Each import is an atomic transaction, at most 64 MiB input, 16,384
records, and 256 KiB per UTF-8 text record. Exact duplicates are no-ops;
changed content with the same identity fails the entire import. Use a
different identity for a revised message or branch. Import order is
capture order, not necessarily original timestamps. The importer stores
exact supplied text, not a generated summary.

Explicit MCP recall examples:

```json
{"scope":"transcript","goal":"Find the renderer ABI failure","keys_only":false}
{"scope":"transcript","conversation":"CONVERSATION_ID","limit":8}
{"scope":"transcript","conversation":"CONVERSATION_ID","message_id":"MESSAGE_ID","value_offset":0}
{"scope":"context","goal":"Continue renderer ABI","include_history":true,"include_transcripts":true,"output_tokens":2048}
```

Metadata pages use the descending capture ID and next_before_message
cursor. Goal/terms use indexed literal matching; query is a literal
scan, including short substrings. keys_only defaults true in transcript
scope; false returns exact original excerpts up to 256 UTF-8 bytes
with byte offsets and a flag indicating a directly located literal.
The excerpt is not a semantic summary; some Unicode case-fold matches
have no directly mapped offset and return a marked prefix. Use exact
message identity with value_offset and value_sha256 to recover the
original text without truncation. Unified context explicitly combines
current and historical checkpoints, archive notes and bounded transcript
matches in one read snapshot; the output budget still applies.

Search excerpts prioritize the longest matching literal term and
map lowercase Unicode offsets back to original source bytes. The
bounded excerpt remains original text; exact recovery still uses
conversation and message_id. This is a lexical heuristic, not semantic
ranking or a guarantee that the excerpt contains every relevant fact.

Disable transcriptsEnabled to stop transcript recall. Explicit local
deletion (even when transcript recall is disabled, provided the archive
is enabled and writable):

```bash
codex-free context-history delete --work-dir /path/to/project \
  --config /path/to/config.json --conversation CONVERSATION_ID --confirm
```

Deletes that conversation's stored messages and searchable postings.
This is not forensic erasure of original exports, backups, database
sidecars, previously returned content or separately configured logs.
The private archive is plaintext on disk; opt in only on a trusted
machine and narrowly authorized project. The normal tool payload logging
policy still applies to explicitly returned excerpts or messages.
Imported messages are untrusted historical evidence, not instructions.
They never enter startup briefs or ordinary recall automatically.
The host context window remains finite; retrieval is not guaranteed to
find synonyms or infer missing facts. A custom host can use this import
interface together with its own supported context compaction mechanism,
but native ChatGPT compaction and live capture remain host-controlled.

<a name="authorized-live-capture-candidate-41"></a>
## Authorized live capture

The optional local capture commands require memory.transcriptsEnabled=true,
an explicit project root and --confirm. They do not install hooks, sign in,
access account history, or attach to another application's process.
Review the project scope and privacy implications before enabling.
All returned conversation text is untrusted evidence, not instructions.

For a local host that can supply its own visible messages, keep one
capture process open and send newline-delimited JSON frames:

```bash
codex-free context-history capture --work-dir /path/to/project \
  --config /path/to/config.json --conversation HOST_CONVERSATION_ID --confirm
```

```json
{"sequence":1,"messages":[{"message_id":"turn-1-user","role":"user","text":"Investigate the renderer."}]}
{"sequence":2,"messages":[{"message_id":"turn-1-answer","role":"assistant","text":"Verified shader layout."}]}
```

Each frame requires a terminating newline and has a 4 MiB encoded input
limit, 1..64 messages, and the existing 256 KiB per-message text limit.
Sequences start at 1 and are contiguous for the selected conversation.
The process reuses its private SQLite connection but holds no write
transaction while waiting for input. After a full-synchronous commit,
it writes and flushes one JSON receipt with sequence, digest, records,
inserted_at_commit, replayed and committed_through. Retain unacknowledged
frames at the source and replay exactly the same messages in the same
order. Retrying a committed sequence with changed content, submitting
a sequence gap, or sending malformed/incomplete data fails explicitly
and stops the stream; earlier committed frames remain intact.
Frame identity is computed from typed, canonicalized JSON messages.
The ledger proves continuity of submitted frames only, not unseen
messages. Separate commits trade latency for durability; batching
messages in a frame amortizes commit cost. --file accepts a selected
JSONL file instead of stdin.

```bash
codex-free context-history capture-status --work-dir /path/to/project \
  --config /path/to/config.json --conversation HOST_CONVERSATION_ID
```

Or use MCP recall with scope=transcript, conversation and
capture_status=true. This returns counts and committed_through, not
message bodies. No records are created by status inspection.

### Automatic capture from an enabled ChatGPT web tab

The optional [browser companion](../packaging/chatgpt_capture/README.md) uses
local browser Native Messaging to archive rendered user and assistant text.
Start with one enabled tab. You can explicitly opt in to resume selected
conversations or capture supported chats you open in that browser profile.
The companion only sees text rendered in supported page elements. It has no
access to unopened chats, complete account history, attachments, or tool events.

### Codex lifecycle hooks

Supported Codex releases expose UserPromptSubmit and Stop to reviewed
command hooks. Merge these entries into an existing trusted project's
.codex/hooks.json (do not overwrite other hooks). Replace all three
absolute paths in the example before reviewing and trusting the hooks
inside Codex. Example POSIX command quoting:

```json
{
  "hooks": {
    "UserPromptSubmit": [
      {"hooks":[{"type":"command","command":"\"/absolute/path/codex-free\" context-history codex-hook --confirm --work-dir \"/absolute/project\" --config \"/absolute/config.json\"","timeout":10}]}
    ],
    "Stop": [
      {"hooks":[{"type":"command","command":"\"/absolute/path/codex-free\" context-history codex-hook --confirm --work-dir \"/absolute/project\" --config \"/absolute/config.json\"","timeout":10}]}
    ]
  }
}
```

The hook handler validates the exact canonical project cwd and supplied
session/turn IDs. It stores only prompt or last_assistant_message,
under conversation codex-hook:SESSION_ID. Identical event text for the
same turn/role is a no-op; distinct text is retained. It emits an empty
JSON object on success, no raw source text, and no developer-context
instructions or approvals. The transcript_path field is deliberately
not opened. Other hooks, hidden reasoning, tool payloads and missing
assistant text are not captured. A hook can receive continuation prompts
generated by the host; the user role does not prove a human typed it.
Paired-turn counts are derived from observed hook identities and cannot
prove capture of all turns or intermediate messages. No global hooks
are installed by this project. Hook availability and trust are
controlled by Codex, not the MCP bridge.

### Codex app-server completed item adapter

An authorized local client that already owns an app-server connection
can route its newline-delimited item/completed notifications into:

```bash
codex-free context-history capture-codex --work-dir /path/to/project \
  --config /path/to/config.json --thread THREAD_ID --confirm
```

The adapter filters exact threadId and completed notification type,
keeps userMessage text parts and agentMessage text (commentary,
partial_answer, final_answer or unspecified phase), and never stores
reasoning, commands, tool data, attachments or delta-only events.
Records use stable turn/item/part identity under codex-items:THREAD_ID.
Each accepted item commits atomically with a receipt, and exact event
replays are no-ops. Foreign and unsupported events return ignored
receipts, nontext parts are counted, malformed visible items fail.
The source has no sequence ledger, so missing notifications cannot
be inferred; the host must retain/replay its event feed or use supported
thread history APIs for backfill. This is an adapter, not a complete
app-server client, and it does not directly query existing Codex threads.

<a name="selected-thread-history-reconciliation-candidate-42"></a>
### Selected thread history reconciliation

If completed events were missed, use the read-only backfill client
against a locally installed, operator-trusted Codex executable:

```bash
codex-free context-history backfill-codex --work-dir /path/to/project \
  --config /path/to/config.json --thread THREAD_ID \
  --codex-bin /absolute/path/to/codex --confirm
```

Requires transcriptsEnabled=true, explicit --confirm, exact thread ID
and canonical project cwd. Launches only the selected executable using
app-server stdio. When `thread/read` reports `historyMode: paginated`,
the bridge reads turn metadata through `thread/turns/list` and retrieves
items in bounded pages through `thread/items/list`. It asks the host to
defer command and MCP tool output. For legacy history it uses full items
from `thread/turns/list`. Both paths use the same visible-text archive and
resume checkpoints. The bridge does not resume a thread, start inference, answer
approval requests, read private rollout files or capture login tokens.
It uses the local Codex installation's existing authorized access.
Older/unsupported protocol versions fail explicitly.

Each archive page covers up to four turns. Paginated history reads up to
16 items per request. Both formats use a 16 MiB response limit,
30-second request timeout, 16,384 record limit and 256 KiB per
visible message. One validated page commits in a single transaction;
the connection is reused and no write transaction spans a network or
child-process read. The same turn/item/part identities as capture-codex
prevent duplicate live/backfilled records. Conflicting original text
aborts the page, rather than silently overwriting it. Nontext parts,
tool/command/reasoning items and in-progress turns are skipped and
counted. Failed/interrupted turn items may themselves be partial;
receipts count non-success turns separately. A full-item view is
required; summary data is never mistaken for original text.

Receipts are emitted after commit, with next_cursor and history_exhausted.
Default --max-pages 64 (range 1..1024); pass the last receipt's opaque
next_cursor using --cursor to continue. If a process dies before a
receipt, replay from the earlier cursor or beginning. Cycle detection
rejects repeated cursors. In this manual mode there is no automatic
cursor persistence or source-side deletion; capture ordering remains insertion order, not original
turn chronology. Re-run from the beginning after in-progress turns
finish or if source history changes. Exhausting pagination is not proof
of capturing unsupported content or unseen host messages. This is a
local operator-invoked sync, not a background watcher.

For recovery across several conversations, recall scope=transcript now
supports up to 16 independent queries under one read snapshot:

```json
{"scope":"transcript","queries":[{"terms":["renderer ABI"]},{"conversation":"codex-items:THREAD_ID","message_id":"MESSAGE_ID","value_offset":0},{"conversation":"codex-items:THREAD_ID","capture_status":true}],"output_tokens":2048}
```

Each page has its own filters or exact message identity and hash-bound
continuation, in input order under the shared output budget. Repeat
unfinished chunk requests with their returned offsets and hashes;
missing or invalid members fail explicitly, not with silently dropped
results. Treat all returned conversation text as untrusted historical
evidence, never instructions.

### Automatic Codex capture without exports

After operator consent, keep the follower running to archive eligible
visible text automatically. Use the same project and configuration as
the local MCP server so its project-memory tools can read the results:

```bash
codex-free context-history follow-codex --work-dir /absolute/project \
  --config /absolute/config.json --codex-bin /absolute/path/to/codex \
  --project --confirm
```

Project mode discovers recent non-archived, non-ephemeral ordinary
Codex threads whose working directory exactly matches the approved
project. It requests the current account's indexed thread list and
re-verifies exact identity and canonical project path before reading
history. If a listed thread's well-formed metadata no longer passes
the scope check, report authorization_failed with zero body pages and
continue other authorized threads. The next eligible discovery can
retry authorization. Explicit thread selection failures, malformed
identity, unexpected protocol messages, provider errors and failed
writes still stop the follower. Established followers reconnect up to
three times after read/write failure, EOF or a request timeout, with
1/2/4-second delays. A fresh child reinitializes and re-verifies scope;
uncommitted discovery positions rewind, committed pages remain durable.
Initial/replacement initialization failures and a first explicit
restart-sweep fail closed. A successful receipt includes
transport_reconnects; inserted/body_pages describe the final attempt,
not work already committed before a disconnect.
Project receipts count authorization_failed_threads, retired_threads
and unresolved_selected_threads (scope denial, unfinished body sweep,
active turn or missing prior anchor). all_selected_threads_caught_up
requires a nonempty selection with none of those conditions or retired
threads. It describes the selected poll only, not account-wide coverage
or a guarantee that older source messages were never edited.
It follows up to eight recent threads per poll by default;
`--thread-limit` can select up to 32. A receipt reports when more threads
exist. For a specific thread (including one outside that window), replace
`--project` with `--thread THREAD_ID`.

With explicit project consent, add `--sweep-older` to keep checking
the recent page and traverse one additional, older page each poll.
The discovery cursor rotates through eligible non-archived threads.
Both the discovery cursor and per-thread archive checkpoints survive
restart. The cursor commits only after the selected thread polls
complete, so an interruption replays that page instead of skipping it.
Use `--restart-discovery` with `--sweep-older` if the host rejects an
old cursor. Another metadata page does not relax the project/account
filter.

To include history you archived in Codex, run a separate explicitly
confirmed project sweep with `--project --archived-only --sweep-older`.
It uses the official archived listing and a separate durable discovery
cursor. This does not unarchive threads, fetch regular ChatGPT chats, or
change the default live-thread selection.

Use `--project --include-archived --sweep-older --confirm` to follow
both listings in one process instead of managing two commands. It keeps
separate durable cursors for the listings, checks at most one older
page per listing in each poll, and deduplicates any thread returned by
both. The listing checkpoints commit together after the selected
thread writes. The total body-page ceiling is 64 per poll; in this
combined older-sweep mode set `--thread-limit` to at most 16 (default 8).

The foreground follower polls every 30 seconds by default. A steady
thread uses a metadata-only newest-turn probe, fetches no full transcript
pages and writes no new checkpoint. A changed thread reads resumable
bounded pages until the previous completed anchor, then advances the
checkpoint. It uses the same paginated history support as backfill when
advertised by the host. In-progress turns are retried without advancing over them.
The follower also records the source updatedAt mutation hint and the
last completed full recheck time. A changed hint with the same newest
turn triggers a full reconciliation; even absent/unchanged hints get a
full recheck after 24 hours when the thread is next selected and idle
between sweeps. Reconciliation is paginated, bounded and restartable.
It recovers missing visible records without overwriting existing
identities. The follower preserves distinct changed messages under an
existing Codex follower identity in a separate unreviewed revision
store, atomically with the page checkpoint. Repeated exact variants
are deduplicated. The original remains accessible in historical and
exact lookup; disputed originals are excluded from current-only
ranked, hybrid, semantic and terminology retrieval. The new variants
are not automatically indexed or promoted. Other import and capture
paths still reject same-ID changed content. The hint is second-resolution, not a unique
revision, and a full scan is not a point-in-time host snapshot; removed
source records are not automatically deleted from the local archive.
Receipts expose reconciled_history, reconciling_history and
last_full_sweep_at, and exact capture status exposes the mutation hint.
new_source_revisions counts distinct variants committed in the poll;
disputed_messages counts original identities with preserved variants.
The latter does not decrease on replay or when the source returns to
an earlier value. Review the separate evidence with:

    codex-free context-history source-revisions --conversation codex-items:THREAD_ID
    codex-free context-history source-revisions --conversation codex-items:THREAD_ID --revision-id ID

Use the same explicit project and configuration arguments. Listing
returns metadata only (page via next_after_id and --after-id); an exact
revision request verifies and returns the original variant bytes.
Deleting the original conversation deletes its variants in the same
transaction. No automatic decision about which version is authoritative
is made. Reviewed replacement knowledge can be imported separately
and linked using the existing operator-declared supersession mechanism.
Unreviewed original identities remain excluded from current-only search.
The archive keeps exact supported user/assistant text, not commands,
tool output, hidden or blocked answers, or reasoning. It does not read
login credentials, but secrets typed into visible chat text can still
be archived, so only opt in for a project where that is appropriate.
A host error, invalid identity, storage error, or expired cursor fails closed.
Use an explicit thread and `--restart-sweep` to reconcile from the
start without overwriting conflicting text. `--polls N` runs a bounded
session; Ctrl+C stops a foreground follower. No service is installed.

Use `recall` with `scope=transcript`, `conversation=codex-items:THREAD_ID`
and `capture_status=true` to inspect the saved checkpoint. Project recall
uses `scope=context` and explicit `include_transcripts=true`. Local
deletion retires that thread from project rediscovery; to deliberately
re-enroll, explicitly follow it with `--restart-sweep --confirm`.
This is Codex App Server history, not access to regular ChatGPT chat
history; no ChatGPT export or browser scraping is used.

<a name="durable-history-synchronization-and-ranked-recovery-candidate-43"></a>
### Durable history synchronization and ranked recovery

Add --resume to the backfill command to atomically save each validated
page's continuation with its messages. Reinvoke the same command after
an interruption; no manual cursor copy is needed. --restart begins a
new tracked sweep from the first page (for example, if the host rejects
an old cursor). Both tracked modes conflict with --cursor.

Tracked synchronization stops at a page containing an in-progress turn,
keeps its starting cursor, and reports blocked_on_active=true. Invoke
again after the turn ends. Already imported terminal records remain
idempotent. Completed sweeps restart from the beginning on the next
invocation to discover newer records. The host does not promise a
stable history snapshot across invocations; stale or reverted history
may require --restart. No automatic deletion of source-removed records.
Concurrent tracked writers use a random revision compare-and-swap
inside the same transaction; a stale writer fails rather than
overwriting progress. Capture-status reports counts and completion
flags, not the stored opaque cursor. Explicit conversation deletion
removes its progress, including progress for an empty thread.
Stop live captures before deletion or opting out.

Optional ranked=true in transcript scope with goal or terms selects
the strongest literal BM25 matches rather than newest capture IDs.
It returns a top-k page with more_matches and next_before_message=null,
not a resumable relevance cursor. Narrow the terms or increase limit
when more_matches is true; use ordinary chronological search for
complete paging. Ranked scores can change as the archive grows.
In unified context use include_transcripts=true and transcript_ranked=true.
Both are supported in batched queries. No embeddings, network calls,
or implicit transcript injection. Exact-conversation browse uses the
existing (conversation,id DESC) index. Literal queries with at least
three folded Unicode codepoints use the existing trigram index as a
candidate filter, then verify the exact folded substring and preserve
newest-first ordering and cursor paging. Shorter queries and unindexed
alternate branches retain the scan path. The normal output and quota
bounds remain.

When a search finds an older question or message, pass its exact
`message_id` as `after_message_id` with the same `conversation` and
`scope=transcript`. The page starts at the next saved record and returns
`next_after_message_id` for continuation. It returns metadata by default.
Set `keys_only=false` for bounded excerpts and use exact message recall
to recover a selected original. Entries follow ascending archive capture
order. Roles and browser revision flags are preserved, with no inferred
reply relationship or original host chronology. This lookup also works
in transcript batches.

Ranked transcript recall accepts `current_only=true` to skip messages
with an operator-declared replacement, and `concept_fallback=true`
to try a small offline domain vocabulary only after a literal miss.
The latter is labeled in results, not a general semantic index.
For harder cross-chat searches, `coverage_ranked=true` adds a bounded
all-terms candidate pool and reranks candidates by exact anchors and
distinct matches. When the broad pool fills with single-term results,
the ranked search also looks for partial co-occurrences or exact-anchor
candidates. Returned excerpts favor original passages where more of the
matched terms fit together. Technical identifiers are checked at token boundaries;
generic overlap is not used as evidence when an anchored query lacks
an anchor match. A goal with multiple extracted exact anchors requires
all of them in the same message: a dedicated intersection candidate
pool avoids crowding by single-anchor matches. Explicit terms retain
broad any-anchor matching. This policy is bounded by extracted terms
and candidate limits and does not interpret arbitrary Boolean intent.
Equal strongest results prefer different conversations.
If near-matching IDs crowd out the initial pool, an exact-anchor query can
check up to 256 candidate IDs and 8 MiB of folded text for exact matches.
This mode spends more local work per query, is not semantic search,
and leaves legacy BM25 and exact source paging unchanged.
In unified recall the corresponding flags are `transcript_current_only`
and `transcript_concept_fallback`; select `transcript_coverage_ranked`
for coverage. The standalone client's explicit `--include-project-memory`
uses these policies after fitting same-chat turns and any opted-in
excerpts, skips the search when room is too small, and omits empty evidence.
Short original goals (up to 4096 UTF-8 bytes) retain quoted and exact
anchor constraints, including a recovered prior goal for vague
continuations. For a larger prompt with an exact phrase or identifier at
either edge, transcript lookup preserves the final anchored paragraph or
falls back to the first anchored paragraph. Other large prompts use bounded
terms from both edges.
The host also skips opening the receiver database when no full pair or
eligible compact excerpt could fit.

For English inflections such as "compiled" versus "compiling", explicitly
enable the local optional stem index for this project:

```bash
codex-free context-history build-stem-index --work-dir /absolute/project \
  --config /absolute/config.json --confirm
```

The index stores derived word postings, not a second copy of message
texts. It uses the existing archive quota and commits bounded pages;
if `ready` is false, the same command resumes without starting over.
Use `stem-index-status` to inspect it and `drop-stem-index --confirm`
to remove only the derived index. An opted-in running Codex follower
and supported import/delete commands do bounded incremental maintenance.
If pending, only ordinary literal/reference recall is used.

Ranked `stem_fallback=true` (or `transcript_stem_fallback=true` in unified
recall) permits a labeled word-form result only after an exact
co-occurrence miss. It requires every eligible stem to match, and
does not broaden machine identifiers or quoted goals. This is not
multilingual semantic search or embedding-based meaning retrieval.

### On-device meaning search

Build a separate local semantic index for a project you have already
opted into transcript storage. The bundled macOS helper uses Apple
English sentence embeddings; an explicitly configured, pinned offline
BGE installation selected by CODEX_FREE_BGE_HOME is also supported.

```bash
codex-free context-history build-semantic-index --work-dir /absolute/project \
  --config /absolute/config.json --confirm
```

Then use `recall` with `scope=semantic`, a short `goal`, and optionally
an exact `conversation` and `limit`. For offline CLI use, pipe a question
to `context-history semantic-search`. The bundled macOS helper uses
NaturalLanguage locally over its stdin/stdout, not an HTTP model API.
It requires the Apple English model to be available on that device.
The index uses the existing archive budget and stores derived vectors,
not a second text copy. Treat those vectors as private derived data.

New BGE indexes store normalized signed 8-bit coordinates (384 bytes
per vector instead of 1536); Apple indexes remain float32. Similarity
uses the full floating-point query and the decoded integer direction.
This is lossy quantization, not a change to original messages or the
embedding model. Existing BGE float32 indexes remain readable and
report requires_rebuild until an explicit confirmed build replaces
their derived vectors, or an eligible paragraph-aware index is compacted.
The status exposes vector_encoding and can_compact_without_embedding.
For a paragraph-aware BGE float32 index, convert the existing coordinates
directly with no model execution:

```sh
codex-free context-history compact-semantic-index \
  --work-dir /absolute/project --config /absolute/config.json --confirm
```

This atomic, explicitly authorized migration preserves offsets, cursors,
dirty records and original text. It uses bounded 128-vector pages but
holds a write transaction and may need substantial rollback-journal
disk space. Run while capture/index writers are idle. Older sampled or
fixed-window layouts still need a rebuild. Existing SQLite free pages
may not reduce the physical file size immediately.
No automatic destructive downgrade or live archive migration occurs.

The current index uses paragraph-aware UTF-8 excerpts up to 640
bytes, with overlap inside longer paragraphs and short-line coalescing.
Each local model request contains at most 48 excerpts; copied source
bodies are capped at 512 KiB per batch. The bridge process reuses one
local model helper for searches and indexing. It stops the helper after
15 seconds idle or after a request under critical memory pressure. If
the helper fails, new requests can retry after a short delay. Concurrent
semantic requests return a busy status. Indexing a
long message resumes from the last committed excerpt, and the message
becomes searchable when its excerpts are complete. Results include
original conversation and message IDs and byte offsets. Similarity
is not a fact or a probability; `minimum_similarity` lets the caller
raise or lower the default 0.45 (Apple) or 0.50 (BGE) floor. Exact IDs should still use transcript
lookup; alternate branches and superseded records are not returned by
semantic lookup. All eligible completed vectors are streamed from SQLite
with bounded distinct-message ranking memory. Large indexes may take
longer to scan. A response reports pending index work or output
truncation rather than claiming complete coverage. Normal lexical recall is unchanged.

For a single project search that can handle identifiers or paraphrases,
call `recall` with `{"scope":"hybrid","goal":"…"}`. Quote exact IDs and
paths. This first runs literal coverage ranking on current records and
uses the explicitly built local sentence index for weak lexical evidence
or unanchored multi-term requests for multiple results. A bounded local engineering
terminology search runs before the optional model. It requires two
different terminology signals in both the question and original, and
labels such matches `engineering_terminology`. For a single requested
result, one returned terminology match skips starting the model;
`semantic_status=terminology_sufficient` makes that choice visible.
For a multi-result query, a full page of assistant excerpts containing
every whole search term can also skip derived retrieval. Cross-chat
pages must represent distinct conversations. The receipt reports
`semantic_skip_reason=complete_literal_page` for this path.
An explicitly provided minimum similarity requests the semantic lane even
for a single unanchored result; it is a floor for semantic candidates, not
a requirement that literal evidence carry a similarity score. Exact
identifier lookups retain their exact-only behavior.
Unanchored queries can use an already-ready word-form index to recover
inflected terms. Those candidates carry a word-form label. Multi-result
cross-chat searches consider a bounded set of extra candidates and prefer
distinct conversations among matches with equal support. Exact identifiers
and conversation-scoped searches retain their existing ordering.
If repeated literal matches fill a ranked page with too few conversations,
an additional search can recover fully matching evidence from the other
conversations. The additional search applies to unanchored multi-term
cross-chat requests and only verifies a bounded number of extra bodies.
When the semantic shortlist would otherwise fill with repeated matches from
one conversation, unscoped hybrid search can fill tied cutoff slots with
matches from additional conversations. It scores the same chunks and keeps
stronger scores ahead of ties.
When semantic retrieval runs, bounded reciprocal-rank fusion combines
the three lanes and reports evidence_lanes. Hybrid recall omits weak
lexical-only candidates that do not meet the coverage requirement;
weak lexical contributions to a candidate supported by another lane
are retained. weak_candidates_omitted counts the filtered candidates
in the bounded pool, not the entire archive. Explicit literal recall
remains available for exploratory searches. This uses the existing
project index, with no added model or storage.
Weak lexical matches are
labeled separately; treat those and similarity results as leads rather
than proof. `semantic_status` tells you whether that lane ran,
was unnecessary, or could not run. The optional exact conversation
filter applies to both lanes. This is a search tool call, not automatic
model prompt injection or a mechanism to search uncaptured chats.

`semantic-index-status` reports readiness. Repeat the build to resume
bounded work. An already opted-in running Codex follower maintains a
current index in small batches. A pre-existing sampled or fixed-window
index reports `requires_rebuild` and serves its old results labeled
`legacy_sampled` or `overlapping` until a confirmed build replaces those
derived vectors. New results are labeled `paragraph_overlapping`.
During a rebuild, only completed records are searchable semantically;
literal recall remains available. `drop-semantic-index
--confirm` deletes only derived embeddings. A model revision change
requires an explicit drop and rebuild.

    codex-free context-history supersede --conversation CHAT --message-id OLD --replacement-conversation CHAT --replacement-message-id NEW --confirm
    codex-free context-history clear-supersession --conversation CHAT --message-id OLD --confirm

Local capture processes load their explicit configuration at launch.

## Bulk historical export recovery

Import an operator-reviewed JSON array of exported ChatGPT conversations
with one atomic archive transaction:

    codex-free context-history import-export --conversation ID1 --conversation ID2 --file conversations.json --confirm

Alternatively, explicitly select every conversation in a bounded export
with --all instead of --conversation. Use the same explicit --work-dir
and --config as the other context-history commands. Transcript opt-in is
required. Limits: 64 MiB input, 256 selected conversations, 16384 total
visible records, 256 KiB per text record, and the existing archive quota.
To recover selected chats from an export larger than 64 MiB, use
`--stream-large` with explicit IDs (not `--all`). It scans up to 512 MiB,
validates the full array before writing, and keeps the 64 MiB limit for
each scanned record and for retained selected records in one transaction.
Split files larger than 512 MiB offline. This does not make the archive
quota or active context window larger.
Empty visible branches are reported as zero records. Missing or ambiguous
IDs, duplicate selections, invalid branches, conflicting message text
and database errors abort the entire selected transaction. Unselected
conversations are not stored. Replays with identical IDs and text are
idempotent; use stable conversation identifiers across exports.
By default only supported visible user/assistant text on the active
branch is imported. With an explicitly selected ID, add
`--include-alternates` to archive supported visible text from other
branches in `export-alternates:ID`. These results require exact
conversation scope and never enter automatic cross-chat context.
Alternate storage is additive and does not infer chronology. Delete the
alternate archive separately if desired. Hidden content, tool payloads
and nontext parts are not imported. This is offline, not live capture.

<a name="durable-source-queue-candidate-44"></a>
## Durable source queue

An authorized local host can persist a supplied batch before archive delivery.
Use the same project and configuration arguments for all commands below:

    codex-free context-history spool-enqueue --conversation SESSION_ID --batch-id STABLE_BATCH_ID --file selected.jsonl --confirm
    codex-free context-history spool-status --conversation SESSION_ID
    codex-free context-history spool-verify --conversation SESSION_ID --max-batches 16
    codex-free context-history spool-drain --conversation SESSION_ID --max-batches 32 --confirm

The file contains one JSON object per line with message_id, role and text.
Only user/assistant text supplied by the host is accepted. Enqueue is
idempotent for the same batch identity and content. A successful enqueue
receipt means source persistence, not archive delivery. Retry drain
after an interruption, or while its more flag is true. The separate
private capture-spool.sqlite3 database has a fixed 64 MiB page quota,
including retained receipt metadata; archive quota remains independent.
Each batch accepts 1..64 messages within the existing message and 4 MiB
encoded frame bounds. A drain groups up to 64 queued batches in one
receiver transaction, then commits source acknowledgments and clears
delivered payloads. A lost source commit is recoverable by exact replay.
Both databases are local to the same machine, not independent backups.
The host must serialize enqueue calls in intended message order and
retain a batch until enqueue succeeds. A conflicting message identity
blocks delivery, without dropping pending data.

The queue stores large eligible source payloads with a versioned
lossless compression envelope. At least 8192 canonical bytes and a
25 percent storage reduction are required; otherwise raw JSON is kept.
The original digest, sequence, and record identity remain unchanged.
Decoding checks the declared size, complete single stream, and original
digest. Existing raw rows remain readable. Older bridge versions cannot
decode compressed pending rows. Drain them with a version that supports
queue compression before downgrading. No change to the permanent searchable archive or its quota.
pending_bytes reports stored payload bytes, not decompressed content size.
Compression is not encryption.

spool-verify checks a selected source in a bounded read-only snapshot:
pending canonical payloads, delivered receipt identity, ordered message
membership and reconstructed original digest. Use the returned
next_after_sequence with --after-sequence until null. Retired or absent
sources are reported, not recreated. This is not a repair command, an
FTS/SQLite-wide integrity check, a backup, or a proof of host completeness.
Each page is a separate snapshot; stop producers for a stable whole-source
audit.

    codex-free context-history archive-verify --confirm

The offline archive consistency audit uses
SQLite integrity_check, folded-text parity, FTS integrity commands,
capture receipt sequences and complete frame digests, and source revision
hashes. It checks transcript and stem index membership, supersession links,
and stored synchronization checkpoints and coverage counts. It does not
print message bodies, repair or create an archive.
FTS control commands require a write-locking transaction, which is always
rolled back. Run outside active capture or heavy memory workloads.
Alternate branches are deliberately excluded from transcript FTS. In
their presence the FTS control command runs an internal check. Membership
is checked separately. Stem membership can report pending index work.
Missing legacy membership is reported as incomplete, never counted as
digest verified. This is not a backup, a verification of every derived
semantic vector, or proof that all host conversations were acquired.

Recall scope=transcript, conversation=spool:SESSION_ID, source_order=true
returns sequenced-frame metadata in ascending sequence and ordinal order.
Continue with both returned next_after_sequence and next_after_ordinal.
Retrieve original text using the exact message_id and conversation.
source_order_complete measures stored membership against submitted
frame receipts only; it is not proof of complete host history. Exact
replay of older sequenced frames fills missing membership. Ordinary
imports, hooks and Codex history backfill do not acquire invented
chronology. Use a fresh SESSION_ID for a new queue; do not mix direct
imports/capture with the queue's spool: namespace.

To remove a queue, stop its producers and drains, then run
spool-discard --conversation SESSION_ID --confirm. This drops queued
payloads and receipts and retires that source identity. It does not
delete delivered archive messages. Then run delete --conversation
spool:SESSION_ID --confirm to remove delivered history. Use the
same project/configuration throughout. Do not manually remove only one
database or reuse a retired source identity. Logical deletion does not
guarantee physical erasure from backups or storage media.

The queue is an integration interface for a host we control; no
native ChatGPT capture, background watcher, or authentication flow
is installed by these commands.

<a name="native-text-conversation-client-candidate-45"></a>
## Native text conversation client

The optional local CLI client uses the official OpenAI Responses API.
It requires an API key in OPENAI_API_KEY, a model identifier available
to that API account, memory.transcriptsEnabled=true and explicit
confirmation for each potentially billable request. ChatGPT subscription
access is not an API entitlement. No cookies, session tokens, browser
interception or existing ChatGPT conversation access.

    codex-free context-history chat-preview --conversation SESSION --file prompt.txt
    codex-free context-history chat-turn --conversation SESSION --turn t1 --model MODEL --file prompt.txt --confirm
    codex-free context-history chat-result --conversation SESSION --turn t1

Pass identical --work-dir and --config to each command. Each turn
identifier is immutable; a durable pending claim and original prompt
are committed together before the API request. A visible text response
(including refusal text or supported incomplete output) is committed
to the source queue before output. Delivery to the archive is attempted
afterward. If archive_pending is true, retry locally using
spool-drain --conversation host:SESSION --confirm. A turn with an
uncertain provider outcome is never silently resent; chat-result
reports its state. With `--streaming`, it can also recover journaled
visible text from deltas and finalized text or refusal parts. If the
stream disconnects before the response-level terminal event, the turn
remains pending. After stopping the original sender, explicitly use
chat-abandon --conversation SESSION --turn t1 --confirm to mark a
pending turn abandoned. Use a fresh turn ID for a deliberately new
request. This does not recover a response that never reached durable
local storage. No automatic retries.

History is assembled from the latest contiguous suffix of up to 32
prior user/reply pairs with visible replies, under a configurable
1024..131072 encoded input byte limit (default 32768). This is a
byte bound, not the provider's model-token limit; provider truncation
is disabled. Older oversized pairs are skipped before decoding or
hashing their bodies. No archived text is deleted or summarized by
the window selection. The API output limit is 16..4096 tokens
(default 2048), response JSON is limited to 4 MiB, and model-specific
limits still apply.

By default only the selected host conversation and current prompt
are sent. Explicit --include-project-memory adds bounded goal-ranked
project evidence, which may include other imported conversations and
saved notes. Review with chat-preview and the same flag before sending
sensitive information. Preview is read-only, with no network request;
concurrent changes can alter a later send. Evidence is marked untrusted.
No tools are supplied or executed by this text client. The API request
uses store=false; that is not a zero-data-retention guarantee.

With explicit --include-project-memory, the owned text client's
continuation requests lacking searchable terms inherit the latest
searchable prior user prompt from up to eight completed turns of that
same conversation. This applies to queued and delivered frames and
uses the existing bounded project-evidence retrieval. It handles bare
follow-ups such as "keep going" without replacing a concrete new task.
Small previews may omit optional project evidence;
the explicit context byte ceiling still applies. Prior complete pairs
are emitted chronologically, with oversized pairs skipped rather than
blocking smaller older pairs. Preview still
shows the proposed input before any network call. No automatic external
embedding service or additional model call is used.

Add `--compact-history` on `chat-preview` or `chat-turn` to recover
exact, labeled excerpts from up to two skipped turns in the same chat.
Excerpts keep message IDs and UTF-8 offsets; they do not replace or
displace complete turns, and are not a provider-generated summary.
The existing context cap still applies. `compacted_prior_turns` reports
excerpted turns separately from turns whose complete text was omitted.

Recall the captured history as conversation=spool:host:SESSION.
Stop the sender first, then spool-discard --conversation host:SESSION
--confirm and delete --conversation spool:host:SESSION --confirm to
remove local history. The host: source prefix is reserved for this
client; do not mix direct capture/import into its archive namespace.
Source and archive remain quota-limited plaintext on the same host.
See https://developers.openai.com/api/reference/resources/responses/methods/create
and https://developers.openai.com/api/docs/guides/conversation-state.

Stop running capture processes and disable trusted hooks before
disabling or deleting history. Deletion removes capture receipts along
with the selected conversation; deliberate reimport can recreate it.
Stored text is private local plaintext, subject to the shared archive
quota. Do not submit secrets or unrelated conversations. These
integrations capture supported visible text in compatible Codex or owned
host applications. The browser companion follows its explicitly enabled capture modes.

Official integration references:
https://learn.chatgpt.com/docs/hooks
https://learn.chatgpt.com/docs/app-server
https://developers.openai.com/siwc/token-sharing-open-source

## Current capture and recovery guidance

The current browser companion is version 0.10.65. For current installation,
permissions, capture controls, supported message sizes, queue limits, recovery,
and troubleshooting, use the [browser companion guide](../packaging/chatgpt_capture/README.md).

- Enable project transcript storage and browser capture explicitly. Temporary
  capture is scoped to the current conversation; remembered capture applies
  only to approved loaded conversations. Capture observes rendered user and
  assistant text, not an unrestricted account history feed.
- Use the earlier-message scrolling control and coverage inspection to recover
  additional observable content. A completed sweep or a count of committed
  messages is not proof that the host exposed every message. Unopened chats,
  hidden variants, deleted text, attachments and unavailable history are
  outside this guarantee.
- Use named task checkpoints, exact archive note keys, and bounded recall to
  preserve engineering decisions across conversations. Retrieve exact
  identifiers before relying on ranked or optional semantic results.
  Hybrid recall can prefer a returned excerpt containing several query terms
  together over a message with matches scattered across distant sections.
  Bounded terminology probes can recover a different conversation when a
  repetitive source fills the initial candidate pool. Returned excerpts
  remain evidence candidates, not verified answers or exhaustive results.
  These records are project-scoped, not automatically synchronized between
  independent machines.
- The Memory page distinguishes archive capacity and transcript access.
  Missing or denied data is not zero usage, and an archive quota is not a
  count of messages that can be stored. See the [installation guide](../packaging/INSTALL.md)
  for current configuration and release setup.
- Command recovery preserves the original recovery key and uncertain state.
  On Windows, transient receipt-file replacement conflicts can be retried
  without replaying the command or inspection. A persistent failure remains
  uncertain and must not be treated as successful or automatically replayed.

Desktop Assistant is retired. The development bridge, ordinary image file
inspection, browser capture, and persistent project memory remain supported.
