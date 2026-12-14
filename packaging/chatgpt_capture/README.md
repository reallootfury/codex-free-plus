# ChatGPT web capture

The companion saves rendered user and assistant messages from a ChatGPT
conversation you enable in Chrome, Chromium, or Edge on macOS, Linux, or Windows.
Open the toolbar popup and choose **Start capture**. Temporary capture
stops when you choose **Stop capture**, navigate to another conversation,
reload, or close the tab.

With capture on, choose **Capture earlier by scrolling** to expose older
messages in the current conversation. The extension waits for capture at
each position before moving up. One run makes up to 12 moves in 60 seconds
and leaves the chat at its last position. **Stop scrolling**, interacting
with the page, switching tabs, or navigating ends the run. At the top of
the view, the site may still have older or alternate messages unavailable
to the extension. Even if no scrollable area is found, version 0.10.1
finishes a fresh bounded capture sweep before reporting that result.
Use **Check archive** for the count actually committed.

Version 0.10.71 reuses each message's exact JSON size during batch
validation. A 720,354-byte multilingual fixture needed 359,744 scalar
text reads, down from 719,488. Once a batch crosses its existing frame
limit, the worker skips the remaining messages and rejects the batch.

Version 0.10.70 skips a hidden first message marker when selecting the
scroll container for earlier-message capture. This lets the companion
find the visible transcript inside a scrollable page shell.

Version 0.10.69 rechecks the affected message and any nested messages
after scrolling inside a code block or another message scroller. Scrolling
the transcript still triggers a full sweep. A 641-row fixture reduced
rendered-text reads after an inner scroll from 642 to two.

Version 0.10.68 can confirm a remounted message when a hidden copy with
the same ID appears earlier in the transcript. The collector still
requires two stable observations of rendered text.

Version 0.10.67 reuses a confirmed message's size classification when
preparing its plaintext or packed archive frame. An 870,000-byte Unicode
fixture reduced scalar text reads from 524,290 to 407,145.

Version 0.10.66 avoids rereading the same rendered element when a subtree
scan and a targeted update overlap in one synchronous scan. A digest yield
permits a fresh read, and the later stability check still rereads each
candidate. An eight-row mutation fixture reduced rendered body reads from
16 to 8.

Version 0.10.65 reuses the digest of exact matching role and body text
within a bounded capture cache. Each message still has its own source ID
and must pass the existing pair of rendered observations.

Version 0.10.64 prefers the scrollable transcript inside a page shell when
recovering earlier rendered messages. If the transcript becomes available
during the first capture pass, the extension checks that viewport before
moving it. The earlier-message pass remains limited to the approved tab.

This version also detects class and style changes that may reveal
an independently identified nested message. It coalesces anchor checks
within a mutation batch and queues a bounded subtree walk only when a
nested message anchor exists. Ordinary decorative changes within a message
do not trigger subtree walks. The single-container legacy prompt path
avoids temporary arrays; ownership, visibility and stability checks remain
unchanged.

Version 0.10.63 uses the existing bounded focus walk to recover an already
mounted message when its subtree becomes visible through a change to `hidden`,
`aria-hidden`, or `inert`. The usual rendered-text and stability checks apply.

Version 0.10.62 reduces rendered-message preflight work for simple text
containers, avoids intermediate generator iteration, and reuses a rendered
wrapper visibility check only during the same synchronous observation.
Separate prose nodes and boxless wrappers still require their own visibility
checks. Exact rendered text, source limits, message ownership and capture
permissions are unchanged. The synthetic `capture-visible-prose` and
`capture-visible-scoped-prose` CodSpeed workloads measure extraction logic,
not browser layout performance.

Version 0.10.61 recovers when a previously mounted transcript root is
hidden or inert and masks the active view. The collector selects an eligible
root on the same approved page and applies the usual rendered-text checks.

Version 0.10.58 bounds read-only Settings inspections (archive folder,
health, loaded tabs, and coverage) to eight seconds at the UI boundary.
A stalled reply releases the corresponding controls for explicit retry;
it is not evidence of an empty archive or disabled policy. Mutating
requests retain their separate acknowledgement semantics. No capture
permissions or collection scope have changed.

Version 0.10.60 archive health distinguishes local note-archive permission from transcript
access. When archive access is allowed but transcript access is disabled,
only aggregate page-capacity metadata is displayed; transcript counters
are unavailable. The native helper and service worker filter the report
at their respective boundaries. Working-note metadata and contents are
not forwarded to the browser. Older bridge reports remain compatible.
This does not start a collector or request additional site permission.
The standalone companion packager now validates only its explicit file
inventory rather than enumerating the entire Git checkout twice. It can
package a portable source tree without Git, while retaining the existing
regular-file, canonical-path, private-content and post-write hash checks.
Full developer source packaging still uses Git.

Version 0.10.59 detects possible lost observations when a detached mutation
target is itself a message or its removed/added node is a wrapper containing
elements. It schedules bounded recovery over the live conversation root.
It does not read detached message prose or guarantee recovery of vanished
messages.

Optional remembered mode: right-click the extension toolbar icon and
choose **Automatically capture this conversation**. Grant the optional
ChatGPT site permission when the browser asks. The companion remembers
only explicitly selected conversation IDs (up to 256), and resumes capture
when those conversations are loaded or revisited. **Stop capture** pauses
the current tab. Use **Stop automatic capture of this conversation** in
the icon menu to remove its approval across tabs.
Revoking the optional site permission clears remembered selections. A batch
already sent to the native helper may finish after stopping. One native
import is admitted at a time; other collectors retry their bounded batches.
No automatic navigation, account-wide scraping, or capture of unopened
conversations is performed.

Version 0.5.0 adds an optional, broader consent mode: right-click the
extension icon on a ChatGPT conversation and select **Automatically
capture opened chats in this browser (local disk)**. This authorizes
future supported conversations opened or revisited in this browser
profile, including other ChatGPT accounts used in that profile, and
uses the durable retry queue. It is off by default, even if the
extension already has site permission. Only enable it for a browser
profile whose conversations may be stored in the configured local
project archive. Automatic capture waits for you to open a chat.
Use **Stop automatic capture of this conversation** to exclude a chat,
or **Stop all automatic capture and discard pending batches** to
disable broader and remembered capture, retaining committed archive
records. Removing optional site permission also disables automatic
capture. An already admitted native import may still finish. The
exclusion list is capped at 256; reaching the cap fails closed by
disabling automatic capture rather than forgetting an exclusion.
Reapproval of an excluded conversation removes its exclusion.
Manually started temporary collectors remain separate from automatic
capture and can be stopped from the toolbar popup.

For explicit disk-backed recovery, choose **Automatically capture with
local disk retry buffer** instead. Version 0.4.0 persists up to eight
validated pending batches (768 KiB encoded payload each, 6 MiB total
payload ceiling, plus bounded storage metadata) in restricted
extension-local storage, never Chrome Sync. The storage is not
application-level encrypted. A local staging acknowledgement is not an
archive-commit acknowledgement. The worker retries after a minute and
on startup or worker recovery, and clears each successfully delivered
batch in FIFO order. An existing retry deadline is not postponed by
new batches. During an outage, new batches can be staged without
repeatedly starting the failing native helper. The worker scans slots
one at a time rather than loading the entire queue. Further batches
are backpressured if the queue is full. A closed
tab can still lose messages that never reached the staging slot.
Removing approval or revoking site permission discards uncommitted
pending data for that selection; an already admitted native import may
finish. The source revision ID makes successful replays idempotent.
The first slot is compatible with the previous single-slot buffer.
Do not downgrade the extension while additional slots remain pending.

1. Build the bridge and enable `memory.transcriptsEnabled` in the settings
   file used for your project. Use the same explicit project and settings
   paths for capture and recall.
2. Open your browser's extensions page, enable developer mode, and load
   the [extension directory](extension/) unpacked. Copy its extension ID.
3. From the repository root, register the native helper with the installed
   executable and the destination project.

   ```sh
   python3 packaging/chatgpt_capture/install_native_host.py \
     --browser chrome --extension-id EXTENSION_ID \
     --executable /absolute/path/to/codex-free \
     --project /absolute/path/to/project \
     --config /absolute/path/to/settings.json --confirm
   ```

   Use `chromium` or `edge` in place of `chrome` if applicable. The
   command prints the user-level manifest path. Register a destination
   appropriate for every conversation you enable in that browser.
   Use a release executable outside Cargo's debug cache so cleanup can
   run without disconnecting browser capture.

   On native Windows, build the dependency-free launcher from the repository:

   ```powershell
   cargo build --release --manifest-path packaging/chatgpt_capture/windows-launcher/Cargo.toml
   python packaging/chatgpt_capture/install_native_host.py --browser chrome --extension-id EXTENSION_ID --executable C:\path\to\codex-free.exe --project C:\path\to\project --config C:\path\to\settings.json --windows-launcher C:\path\to\codex-free-plus\packaging\chatgpt_capture\windows-launcher\target\release\codex-free-capture-launcher.exe --confirm
   ```

   This installs a native executable, helper and manifest in the current
   user's local application-data directory and registers only that extension
   ID in HKCU. No administrator access or shell-based browser launcher is
   required. Windows refresh/repoint is not yet supported. Do not enable
   capture until you have reviewed the destination configuration.
4. Open a conversation at `https://chatgpt.com`, open the toolbar popup,
   and choose **Start capture**. **ON** means the tab is watching.
   Use **Check archive** to check the native connection and see how many
   distinct messages were saved for the current conversation. A buffered
   status means the batch is waiting for archive delivery. **!** indicates
   a limit or delivery error.

Open **Capture settings** from the toolbar popup to see the configured
**Archive folder**. On macOS, **Reveal in Finder** opens that directory.
Finder normally hides the `.codex-free` parent. The same local path is
available from `codex-free context-history archive-location --work-dir
/absolute/path/to/project --config /absolute/path/to/settings.json`.
An archive folder lookup does not open the database or create any files.

After updating the bridge binary, rerun the registration command with
`--refresh-helper` and the original settings, then reload the unpacked
extension. Refreshing replaces only the installed helper script. No
browser permission prompt is required for the archive folder action.

To change the registered binary path, pass the new path to `--executable`
and its previous registered path to `--repoint-from`. Use the same Python
interpreter, browser, extension ID, project and configuration. The previous
binary can be missing. On macOS, `macos-app/build.sh --stage-release` takes
the absolute path to a tested executable and prints a staged binary path
that stays outside Cargo's debug cache. The capture archive and extension
approval stay in place when its launcher is updated.

Under **Capture performance**, **Balanced** keeps the usual scan capacity.
**Low impact** scans up to 128 elements per slice and tracks up to 16
candidates at a time. Turn off **Capture in background tabs** to pause
scanning while a chat is hidden. Already buffered archive deliveries can
finish. These options apply to this browser profile and do not change
its capture approvals. **Restore capture defaults** restores Balanced
and background scanning.

Version 0.6.1 adds metadata-only scan diagnostics in the popup: walked
elements, candidate observations, committed and buffered acknowledgements,
and the last failure stage. Observations and acknowledgements are
session counters, not distinct archived messages. Check archive remains
the authoritative local distinct-message count. Boxless message wrappers
are accepted only if their actual prose container is visibly rendered;
the collector also supports role-main and body fallback roots.

Version 0.6.2 accepts a missing permission-dependent Tab.url when the
browser-provided top-frame sender URL identifies the same conversation;
an explicitly conflicting tab URL or inactive document is still rejected.
Empty sweeps retry up to three times (2, 4, and 8 seconds) before going
idle until a mutation or explicit rescan. Check archive requests a rescan
when the archive reports zero messages, without starting inactive capture.
The popup displays its manifest version and counts role markers, IDs
and submissions. Durable recovery snapshots the bounded FIFO order once
and rechecks permission before each delivery. No new permissions are
required. These checks do not prove complete host history capture.

Version 0.7.0 supports three observed ChatGPT message layouts: legacy
role/id attributes, the newer signed-in timeline's role-suffixed
search-unit attributes and explicit message IDs, and the alternate
transcript list. The signed-in adapter scopes extraction to the user
bubble or rendered assistant body, never the shared prompt/answer
wrapper. Repeated identical UUIDs are accepted; multiple distinct IDs,
missing identities and unsupported content are skipped rather than
inventing message identities. The collector prefers the conversation
timeline/list root, classifies each walked element once per observation,
and retains bounded scanning and stable revision acknowledgements.
Popup diagnostics distinguish old role markers, timeline units, timeline
IDs and list items; the popup has a fixed minimum width.
The host's rendered DOM can change again. No extra permissions,
private API, cookie access, automatic navigation or history export
requirement is introduced. Only supported text presently rendered
in approved conversations is available.

Version 0.8.0 exposes automatic capture modes directly in the popup,
alongside a dedicated **Settings & recovery** page. Choose manual-only,
remembered memory-only, remembered disk recovery, or all-opened capture.
In all-opened mode, selecting manual-only excludes the current chat;
selecting all-opened again explicitly includes that excluded chat.
Use Settings to disable all-opened mode without removing individually
remembered approvals, stop all automatic capture, manage remembered
IDs and exclusions, inspect pending slot counts and bytes, retry pending
delivery, or revoke optional site permission. The page reads metadata
only and does not poll when closed. Broader permissions and disk
buffering require explicit consent. **Rescan loaded messages** rechecks
already observed revisions in an active collector; exact archive
replays are idempotent. It does not navigate or load hidden history.
Discarding disk batches while retaining memory-only approval requests
a fresh observation from active collectors. Pending text not still
rendered may be lost on a mode downgrade or stop.

In version 0.10.51, Local recovery shows an in-place checking indicator,
the last successful check time, and a stale/error indication on failure.
A read-only status request times out after eight seconds so another check
can be attempted; mutating requests are not replayed automatically.
Occupied batch keys count stored batches, not reserved capacity units
or committed messages. Refresh does not start capture or drain the queue.
Use Archive health to inspect committed records and Retry pending delivery
to explicitly attempt delivery. If key enumeration is unavailable, status
reads eight bounded storage sizes concurrently, without reading bodies.

Version 0.10.52 uses a neutral light/dark palette and reserves colored ink
for capture status. Settings queue sizes are read independently of approval
and permission metadata. When key enumeration fails and a cold retry queue
is empty, one aggregate size probe avoids eight individual slot lookups;
nonempty queues and failed size probes retain the original bounded validation
path. Archive folder diagnostics accept native absolute Windows paths as
well as POSIX paths, without allowing the page to submit arbitrary paths.

Version 0.10.53 skips per-message size classification when the exact
validated wire size already proves every decoded message is below the
relevant limit. Larger/escaped/packed inputs retain the original checks.
The explicit earlier-message sweep also requests fresh capture when a
short non-scrollable transcript changes geometry during its final quiet
window. Targeted completions cannot certify this new viewport; retry and
time budgets remain bounded. This covers visible layout changes, not
unloaded host history.

Version 0.10.54 uses one aggregate size-only storage lookup for an empty
legacy/failing-key-enumeration queue in Settings. Nonempty or failed
aggregate lookups fall back to the original eight concurrent per-slot
size reads. No message bodies are fetched, no capture permissions change,
and no new capture source is introduced.
An explicit earlier-message viewport scan now also checks scroll position
and geometry before moving away from an interior viewport. If the view
changed during capture, it requests a new scan within the original time
budget rather than certifying the previous view.

Version 0.10.55 also checks geometry while waiting for an automatic
post-scroll traversal. A traversal started before an observed layout
change cannot certify the new viewport, even if it completed afterward.
The stable-geometry path continues to reuse the existing full traversal.
No new capture permissions or host-history access are introduced.

Version 0.8.1 reduces approval metadata reads to one bulk storage
request per fresh authorization check, without caching permissions
across checks. Chrome 130+ uses storage.local.getKeys to avoid reading
empty recovery slots and aggregates settings queue usage without
retrieving text; older versions keep the bounded slot-by-slot path.
Ordinary well-formed UTF-16 messages of at most 87,381 code units can
be validated without allocating a UTF-8 copy. Larger messages still
receive exact UTF-8 size validation and the same 256 KiB limit.
After an actual user scroll ends within the conversation, the active
collector schedules a bounded rescan for newly visible content.
The scroll listener is passive and removed when capture stops. The optional
earlier-message action starts scrolling only after you choose it.

Version 0.8.2 separates durable queue admission from native archive
delivery. While one native write is in flight, other authorized
collectors can fill available recovery slots; only one admission
operation and one native writer run at a time. A reserved in-flight
slot cannot be reused until its previous write finishes, even if a
settings change discards the old batch. Per-worker monotonic sequences
prevent a recovery snapshot from consuming a replacement batch out of
order. Each recovery pass remains bounded; new arrivals during that
pass retain the retry alarm. The eight-slot/6 MiB payload ceiling
remains unchanged. Permission removal invalidates previous approvals
even after immediate regrant, and setting changes are blocked while
revocation cleanup is running. An already admitted native import may
still finish. No additional permissions, dependencies, or history
acquisition mechanisms are introduced.

The collector prioritizes newly mounted and edited message rows and keeps
at most 32 outstanding mutation targets. If a row is remounted while
capture waits for stable text, a rendered row with the same role and
source ID can confirm the observation inside the same conversation root.
Full sweeps still handle broader page changes. The durable queue caches
only slot metadata in the browser worker. It rebuilds that cache from
disk after a restart and reads message bodies when it delivers a batch.

Capture and recall must use the same archive destination. A helper's
separate configuration can enable transcripts while the running bridge's
configuration still disables recall. Verify both configurations and
explicitly opt in to transcript recall before enabling it in the main
bridge. A local chat-preview with --include-project-memory can verify
that archived evidence is available without contacting a model provider.
The compact project-evidence path supports smaller local context
budgets by retrieving up to two ranked transcript excerpts when the
combined evidence budget is too small. It preserves source metadata
and exact serialized input-size checks, and does not replace fitting
recent turns. Other evidence lanes are omitted on this narrow path.

Browser-origin search candidates with multiple structurally recognized
revisions of the same source message ID now carry
`browser_revision_order_unverified: true`. This is a warning that local
arrival order is not necessarily the host's revision order; it is not
an automated declaration that one revision is correct. Both versions
remain available. The lookup uses the existing conversation/message ID
index and runs only on returned lexical and semantic candidates.

For an isolated full-pipeline regression with the actual local bridge:

```sh
CODEX_FREE_CAPTURE_TEST_BINARY="$PWD/target/debug/codex-free" \
  node --test packaging/chatgpt_capture/test_capture_pipeline.mjs
```

The browser DOM and extension API are fixtures; the collector, worker,
native framing, Python helper and Rust archive implementation are real.
The test creates a temporary archive and checks the distinct saved
message count. It does not exercise the signed-in live ChatGPT page.

When upgrading an unpacked extension, reload it from the browser's
extensions page. The archive check requires a native helper installed
from the same version of this directory.

In Balanced mode, large rendered conversations are scanned in slices of up to 512 elements
and 16 eligible messages. A tab can track up to 64 candidate fingerprints
at once so their 1.5-second stability checks can overlap. Each native
request still carries up to 16 messages, and the tab keeps one retry batch
of up to 768 KiB. It stores up to 4,096 recently acknowledged revision IDs in
memory. A revision may be submitted again after its ID is evicted and
the page rescans. The archive treats an exact replay as idempotent.
Repeated DOM copies share one pending confirmation. If a message changes
between observations, the new observation starts its own stability check.
Reloading the extension also resumes eligible loaded chats with existing
automatic capture approval, up to 64 eligible loaded tabs per startup/update,
with at most two resume jobs in flight and a five-second per-job deadline.
Concurrent activation/load events for the same route share an installation.
Frozen, discarded and loading tabs are skipped until a later eligible event.
This does not navigate to unopened chats or establish host history completeness.

From 0.10.3, identical resume preferences do not schedule an idle scan.
Remembered collectors restored from the browser back/forward cache request
fresh worker authorization before restarting; manual capture does not resume
automatically. If a virtualized message disappears before confirmation,
the sweep is marked limited and the popup/settings show the unconfirmed
observation count. This is not a count of distinct missing messages or
proof that all other messages were captured.

From 0.10.4, approved automatic collectors maintain a bounded local
observation ledger (512 conversation IDs, sticky known-gap flags, no prose).
Inspect, page through, clear metadata, or recheck up to eight already-active
approved loaded gap tabs from Settings → Historical capture coverage. This
does not open other chats, resume paused collectors, clear archived text or
prove delivery. Historical metadata remains after stopping capture or revoking
permission until explicitly cleared; queue/capacity/storage failures may omit
observations. Replacing a transcript root preserves pending candidate
identities while releasing detached DOM references and requiring fresh visible
confirmation in the replacement root.

In the same project, use `recall` with `scope=transcript` and
`conversation=web-visible:CONVERSATION_ID`. Use the UUID from the
conversation URL. Captured text stays in the local archive and follows
its quota and privacy settings. An edited rendered message is stored as
a separate revision. Returning to an identical rendered revision is
idempotent.

For metadata-only coverage diagnostics, run the following with the same
project and configuration:

```sh
codex-free context-history capture-status \
  --work-dir /absolute/project --config /absolute/config.json \
  --conversation web-visible:CONVERSATION_ID
```

The web_visible report distinguishes recognized source message IDs
from stored content revisions, counts IDs with multiple revisions and
unrecognized records, and explicitly marks the host message total as
unknown. These counts describe local observations, not full host coverage
or proof of original message order. No transcript text is returned.

ChatGPT's page markup can change. Capture is limited to supported,
rendered message text that stays visible long enough to be observed
twice. A **!** limit badge can indicate unsupported markup or message
size. The collector may skip unusually complex or large message content
before reading its rendered text. A conversation can contain unloaded
messages, other branches, attachments, and output that the observer
never sees. The archive cannot certify account-wide or conversation-wide
completeness.

To stop using the companion, remove the extension, the manifest printed
by registration, and the browser-specific helper directory under
`~/.local/share/codex-free-plus/chatgpt-capture/`. To also remove saved
messages, stop the source and run `codex-free context-history delete`
with the same project and configuration, `--conversation
web-visible:CONVERSATION_ID`, and `--confirm`. Deletion retires the local
conversation. If the browser receives that rejection, it stops capture
in matching tabs and removes that conversation's pending disk batches.
It continues delivery for other chats. To allow capture again, run
`codex-free context-history allow-web-capture` with the same project,
configuration, `--conversation web-visible:CONVERSATION_ID`, and
`--confirm`. Then reenable capture from the toolbar or menu.

From 0.10.5, temporarily missing transcript containers and suspended
observation retain only bounded pending candidate identities and gap state,
not detached DOM nodes. On resumption the collector checks fresh visible
content and reports missing candidates as gaps. This does not make unseen
account history available or guarantee complete capture.

From 0.10.6, coverage ledger updates that receive a transient rejection
retry at most three times, with increasing delay. Exhaustion is displayed
in the popup and loaded-chat settings. Recheck explicitly to retry; a
coverage acknowledgement is still not evidence of complete host history
or committed transcript delivery.

From 0.10.7, read-only loaded-tab inspection uses up to four concurrent
status probes per page. Rechecks have a one-second logical acknowledgement
deadline and continue to subsequent approved tabs when a collector stalls.
Timeouts are reported as unknown outcomes, not proof of inactive capture
or complete history. No additional permissions or periodic polling.

From 0.10.8, the toolbar also bounds collector status and archive-check
rescan acknowledgement waits to one second. An unresponsive collector is
not assumed inactive and the toolbar cannot start capture from an unknown
state. The archive count remains available if a rescan acknowledgement is
missing. These deadlines do not cancel browser IPC or establish completeness.

From 0.10.9, inspecting a historical coverage page also reconciles up to
32 locally observed conversation IDs with the configured archive in one
read-only native request. The page reports distinct committed message IDs
and retirement status; an unavailable helper leaves the observation ledger
visible with unknown archive counts. This does not clear historical gaps
or establish the number of messages on the host. The stop-all operation
removes automatic approvals first, then uses up to four concurrent bounded
collector acknowledgements; the settings page reports unknown stop outcomes.
No additional permissions, automatic navigation or periodic polling.

From 0.10.10, **Inspect visible chat list** in the popup checks already
mounted rendered navigation links in an active captured chat. It examines
up to 4096 elements and 32 distinct chat IDs, then compares them to the local
archive in one metadata-only request. It reports aggregate saved/empty/retired
counts, not titles or transcript text. It does not open chats, search the
host, persist a new inventory, or prove completeness. Known gaps are reported
as soon as detected, using existing bounded retries. Preference changes
notify up to four collectors concurrently with a logical one-second timeout;
the saved preference remains authoritative for later starts. No extra polling
or permissions.

From 0.10.11, an otherwise valid message within the existing 512 KiB UTF-8
limit that exceeds the 768 KiB JSON frame solely due to escaping can use
lossless canonical base64 transport. The native helper restores the original
UTF-8 text and verifies its original content revision digest before import.
The ordinary text path, durable queue limits, and archive quotas are unchanged.
Refresh the installed native helper using the original registration arguments
with `--refresh-helper`, then reload the unpacked extension. A recognized old
helper does not receive the new encoded payload; the collector reports a gap,
continues ordinary capture, and can retry after the helper update using Rescan
loaded messages. Unknown/unreachable helpers still cause bounded retries.
Messages beyond 512 KiB, hidden/unsupported text and unrendered history remain
outside this improvement. Base64 is a wire encoding, not encryption.

From 0.10.12, earlier-message capture can use a completed full scan from
the normal collector if that scan began after the current scroll position
settled and finished without known gaps. Stale, targeted and incomplete
scans still require a fresh pass. The native helper reuses escaped text for
revision verification and bridge import, preserving literal message text and
existing frame limits. Reload the extension and refresh the helper to pick up
both changes.

From 0.10.13, user-requested archive status, health, folder and coverage
diagnostics have a seven-second logical native-message deadline. If the
helper fails to acknowledge, the settings/popup no longer remain locked by
that check; unknown archive counts are not treated as zero and the observed
coverage ledger remains available. A folder reveal timeout is an unknown
outcome, not proof that the reveal did not occur. These deadlines do not
cancel already-issued browser IPC or acknowledge or reorder imports.
No additional permissions, background polling or saved preferences.

From 0.10.14, coverage reports have a five-second acknowledgement deadline
and retry with the existing bounded backoff even when the worker never
responds. A late response to an expired attempt cannot clear the diagnostic
for a newer attempt. Concurrent coverage observations may share a single
ledger read and durable write; each still requires current permission and
approval, and sticky gaps, the 512-record capacity and the 32-outstanding
limit are unchanged. No message bodies are added to coverage metadata.
Reload the extension to use these changes. They do not establish account-wide
capture, cancel issued browser IPC, or increase the message-size ceiling.

[Browser permission](https://developer.chrome.com/docs/extensions/develop/concepts/activeTab)
and [local Native Messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging)
govern tab and helper access.

From 0.10.15, supported browsers use a single-request native port for
imports with a 55-second deadline and disconnect on completion or timeout.
The durable queue retains unacknowledged batches for alarm-driven retry;
disconnect does not prove the import did not commit. The collector also
waits at most 65 seconds for each delivery acknowledgement and retains
pending text after four stalled attempts. Popup and loaded-chat diagnostics
explain the timeout; explicit recheck resumes delivery. Late acknowledgements
cannot overwrite a subsequent result. Closing or stopping the tab can still
lose unstaged pending text. No new permissions or saved settings. The old
sendNativeMessage compatibility fallback remains where native ports are
unavailable. These changes do not increase the 512 KiB message ceiling or
establish full historical account coverage.

From 0.10.16, a coordinated extension, native helper and bridge update
supports one visible message up to 1 MiB of UTF-8 text in an atomic
singleton frame of at most 1.5 MiB. Ordinary messages retain the 512 KiB
record and 768 KiB multi-record frame limits. Escape-heavy text uses the
existing lossless packed representation if needed. A read-only capability
probe checks the installed helper and bridge before an extended frame is
staged. Unsupported capability is reported in the popup and loaded-chat
settings; recheck after upgrading. Extended frames over 768 KiB consume
two of the eight queue reservations, retaining a 6 MiB wire-payload budget
plus bounded local metadata. Do not downgrade the extension with extended
pending batches; first confirm delivery or explicitly manage the queue.
No added permissions, polling, dependencies, or mandatory export. This
is not arbitrary-size segmentation or a complete host-history guarantee.
The source node count, rendering visibility, archive quota, and approval
requirements still apply. Native capability and import verification were
performed on macOS; Windows pipe-based capability lookup remains unverified.

0.10.17 distinguishes transient capability failures from explicit older
helper/bridge incompatibility. Exact durable retry matches and requests
rejected by the reservation budget no longer launch a capability probe.
New extended admissions still require positive capability verification.
Switching to a lower candidate budget immediately records discarded
unconfirmed observations as a historical coverage gap. Existing popup and
loaded-tab coverage diagnostics show these gaps without new permissions,
settings, polling, or persistent data fields. Limits remain unchanged.

0.10.18 makes a best-effort departure retry for already-confirmed pending
text in approved automatic mode when no delivery is in flight or blocked.
It also reports possible loss of unconfirmed/pending observations before
releasing the page. Existing route, permission, digest and queue checks
still apply; a browser may suspend the page before either request reaches
the worker. Manual mode and unstable text are not flushed. The existing
historical coverage UI displays conservative gaps; no additional permission
or setting is required. This does not prove completeness of host history.

0.10.19 bounds the collector acknowledgement wait for pause, explicit rescan,
and earlier-history preflight/start/stop to one second. An unacknowledged
action is not presented as successful or automatically repeated. The popup
clears stale status and disables controls until the existing status poll
confirms the current state. A browser message already issued can still arrive
late; the deadline is not cancellation. No new setting or permission, and no
change to the acquisition limits or scrolling consent requirements.

0.10.20 extends approved automatic departure recovery to same-document
conversation switches. It can retry a previously stable pending batch and
report a possible coverage gap before the old route is replaced. It never
flushes unconfirmed text or intercepts navigation; cancellation can leave a
conservative gap marker, and delivery remains best effort. Query/hash changes
within the same conversation do not trigger recovery. Long, sparsely escaped
messages also use a bounded wire-size fast path with exact UTF-8/JSON accounting
and a dense-input fallback. No new setting, permission or acquisition limit.

0.10.21 reports possible gaps on approved automatic departure even before
the first scan, during an incomplete traversal or while a response is
streaming. It does not flush incomplete messages or expand acquisition
permissions. These are conservative coverage markers, not proof of loss.

0.10.22 also records a possible historical gap if the host replaces the
transcript root before a full or focused traversal finishes. Previously
observed candidate identities are still recovered against fresh visible
content. The existing historical coverage diagnostics surface this state;
no additional setting, permission, polling or automatic navigation.

0.10.23 preserves possible coverage gaps when foreground-only observation
pauses during an unfinished traversal. Hidden observation remains disabled:
the collector retains bounded identities, not detached DOM references, and
rechecks visible content when observation resumes. This is a conservative
gap indicator, not proof of loss. No settings or permissions changed.

0.10.24 uses native byte-array Base64 in browsers that support it and
retains the compatible codec for older browsers. Both paths use the
same strict wire validation. Earlier-message sweeps can find a later
visible transcript when an incomplete or hidden message marker comes
first. The search stays bounded and the existing scroll controls and
capture limits apply.

0.10.25 can confirm a stable message from another rendered copy if the
first copy changes while it is waiting for confirmation. Each changed
revision still gets its own stability check. Large text with only a few
non-ASCII characters also takes a faster UTF-8 size validation path.

0.10.26 can resume an explicitly approved earlier-message sweep when the
transcript or its scroll container is rebuilt and the visible replacement
passes a fresh capture check. The original approval and time limits still
apply, and the extension reports a possible coverage gap. Loaded-chat
inspection skips transcript subtrees so long chats use less of the scan
budget. The first delivery of a newly saved batch can reuse the validated
frame in memory. Retries after a worker restart still read the saved batch
and validate it again.

0.10.27 avoids repeating UTF-8 length and well-formedness checks on
strictly decoded packed messages. Classification of validated text reuses
the bounded size predicate without rescanning for invalid content. The
existing canonical Base64, UTF-8, nonblank, NUL and frame limits remain.
Foreground-only automatic capture marks possible gaps when observation
pauses before its first scan, with unconfirmed candidates or during a
stream. A completed idle traversal does not report a new gap. The hidden
tab is not inspected; no new permission, setting or background poll.

0.10.28 captures independently identified visible messages nested in
newly mounted timeline rows without rescanning an unchanged prefix.
Timeline identity parsing handles common single and repeated UUID markers
with fewer allocations. The native helper validates packed Base64 without
re-encoding the whole message. The existing frame, capture and retry
limits apply.

0.10.29 can confirm a visible replacement when a hidden or edited copy
masks the first match for a known message. The fallback checks the local rendered
area within the scan budget and keeps the original two-observation
stability requirement. If the lookup exhausts its bounds, it reports a
possible coverage gap. Archive checks and capture-capability probes use
one-shot native ports and close them on timeout. A timed-out import stays
eligible for retry.

0.10.30 reports conservative coverage uncertainty when a queued focused
region disappears before it can be inspected, or when its traversal is
interrupted by a detached node. Recovery continues only against the
current visible transcript. No detached text is collected, and the
existing approval, stability, retention and polling limits are unchanged.

0.10.31 also detects an added message element that is already detached
when the mutation callback runs. Detached containers outside an existing
message with descendants are treated conservatively as uncertain.
Only marker metadata is inspected; no detached prose or subtree walk
occurs. The collector requests a bounded fresh scan of the current
rendered root, retaining the original two-observation stability rule.
An irrelevant detached leaf does not report a gap.

0.10.32 additionally reports possible coverage gaps when a mutation
batch, added-element batch, or focused-root queue exceeds its bounded
inspection allowance. The ordinary bounded recovery scan is retained,
but its completion cannot certify that transient, skipped rows were
captured. The flag is conservative: a busy DOM may produce uncertainty
even when no message was actually lost. No polling, permissions, or
unbounded traversal were added.

0.10.33 records a possible coverage gap when generation starts between
assistant confirmation and delivery and the confirmed revision must be
discarded. It keeps the bounded recovery scan and never submits that
discarded revision during generation. A subsequent visible stable answer
can still be captured. The flag is conservative; it does not prove loss.

0.10.34 preserves coverage uncertainty when a foreground-only observer
has pending mutation notifications at the moment a tab becomes hidden.
It checks only whether the notification queue is nonempty before
disconnecting; it never inspects those nodes or their text. A completed
idle scan with no pending work does not report a new gap. No new
polling, permissions or observation scope are introduced.

0.10.35 also checks pending observer notifications on page departure
and same-document conversation navigation. A potentially cancelled
navigation preserves the sticky coverage warning, uses existing
bounded acknowledgement retries, and requests a fresh visible scan.
Actual page departure retains best-effort notification delivery;
closing a browser still cannot guarantee delivery. No new permissions,
hidden DOM access, persistent storage or polling are introduced.

0.10.36 increases the local visible-message ceiling to 2 MiB of
UTF-8 text and the negotiated singleton request ceiling to 3 MiB.
Ordinary 512 KiB records and 768 KiB frames retain their original
limits. Messages fitting the legacy 1 MiB record/1.5 MiB frame
remain compatible. The new extended-capture-capabilities probe
requires a compatible native helper and bridge before a larger
frame can be staged; legacy probes still report the old ceiling.
Each durable frame reserves ceil(wire bytes / 768 KiB) units from
the existing eight-unit budget, so total queued wire payload stays
at most 6 MiB, excluding bounded metadata. A full 2 MiB escape-heavy
record may reserve four units. There are no extra permissions or
workers. Explicit incompatibility is shown separately in the popup
and loaded-chat settings; compatible smaller records continue
and a recheck can recover still-rendered text after upgrading.
Drain pending extended frames before downgrading. Source-node
limits, archive quotas, rendered-content availability, and the
existing approval/retirement checks still apply. Larger singleton
requests may temporarily consume more memory. This is not
arbitrary-size multipart capture or access to unrendered history.
The native helper must be updated separately from the extension
and bridge. A 2,796,315-byte synthetic durable frame was imported
through the real helper/bridge without reading the staged value back,
and its late receipt was found in a separate owned conversation.

Foreground-only capture also reports possible coverage loss when
a mutation callback drains notifications after the visibility state
has changed but before visibilitychange runs. Only the record
count is inspected, never hidden nodes or message text.

0.10.37 consolidates the popup and settings styles into a shared
light/dark palette with keyboard focus, grouped actions and responsive
settings navigation. The collector preserves a confirmed overflow
message when a preceding frame must be delivered first, rather than
requiring its rendered row to remain visible through that delivery.
Root and element attachment are revalidated after actual asynchronous
digest calculation, with a possible coverage gap recorded if the
observed source is no longer current.

0.10.38 avoids asynchronous waits and repeated root lookups for exact
short-message fingerprint cache hits. Newly observed or edited text
still follows the asynchronous digest, route, visibility, root and
element checks. Stability requirements and saved revision IDs are
unchanged. No new permission, polling, worker or preference was added.
The separate capture ZIP in the unified release contains only the
extension, helper installation files, README and license. It needs a
compatible bridge and a separate approved native registration; Windows
native helper registration is not yet supported.

0.10.39 preserves the bounded fingerprint cache when rescanning
conversations larger than its capacity. Already-acknowledged revisions
still undergo exact rendered-text hashing on a miss, but do not evict
other entries when the cache is full. Newly observed and edited
revisions retain normal admission. The existing 128-entry and 64 Ki
UTF-16 code-unit bounds, visibility checks, and stability requirements
are unchanged. In a synthetic 512-message, 64-rescan workload,
8,192 redundant digest calculations were avoided with identical
committed messages and rendered-body reads. No new settings,
permissions, or polling.

0.10.40 retains up to 512 short-message fingerprints within the same
64 Ki UTF-16 text-unit budget, avoiding repeated digest work on larger
loaded conversations. The metadata bound grows, but long text still
respects the existing byte limits, and edited messages still receive
fresh digests. The synthetic 512-row, 64-rescan benchmark reduced
digest computations from 25,088 to 512 with identical commits and body
reads. No new preference, permission, or capture mechanism was added.

0.10.41 reuses validation for exact cached rendered text and fills a
preallocated byte array when native Base64 decoding is unavailable.
Invalid edits still fail validation, and all original stability,
visibility, size and canonical encoding checks remain in force.
The cache retains the same entry and text-unit bounds.

0.10.56 reuses the owner/marker resolution for adjacent mutation records
referring to the same element within a single synchronous observer batch.
The cache does not survive the callback or retain additional DOM nodes.
Detached removed message markers during unfinished traversal mark possible
coverage loss and request a bounded visible-root rescan. Added and inspected
removed nodes share the existing mutation budget. This does not inspect
detached prose or establish completeness of inaccessible host history.

0.10.57 extends the synchronous owner cache to interleaved records,
allocating a temporary map only if multiple elements occur in a callback.
The existing callback record bound also bounds its entries. A child-list
notification whose target is already detached can flag possible missed
message markers within the same node budget. Detached prose remains unread.
In the synthetic interleaved 64-record fixture, owner lookups fall from 64
to two; the replacement visible row is captured and the gap is reported.
