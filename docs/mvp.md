# MVP Scope and UX

Players configure service ports, browse stored sessions, inspect both
directions, search payloads and locate flags. CAPTURE_INTERFACE is configured
through .env; there is no UI interface selector. Manual PCAP creation is not
part of normal operation.

The repository/service name is newhatch; browser/sidebar branding is «Нюхач» with
frontend/src/assets/logo.png. Screens remain operational and Packmate-like.

## Localization and navigation

EN/RU dictionaries select Russian when any browser language starts with ru,
otherwise English. A sidebar switch above Sign out persists newhatch_language,
updates document lang and locale-aware dates/numbers. No credentials enter storage.

Desktop sidebar is fixed; remote mode shows analyzer and aggregate collector
status lights, while local mode omits the collector light. Sources, Sessions, Collectors and
Exports views are available. Authentication states and expired-login behavior
are defined in [authentication](authentication.md).

## Sources and collectors

Choose or enter the collector's exact COLLECTOR_ID and its TCP port when adding a
Source. You can enter the ID before the collector connects. Local capture uses
`local` automatically. Search by name, collector or port, and sort by name or port.
Each collector can have one Source per port. Recreating a deleted pair restores
its Source ID. Port-only Sources from previous versions appear as **All collectors**.
A specific pair takes precedence on its collector, including when disabled.
Deleting that pair exposes the port-only Source again. The API accepts
`collector_id` on POST and PUT. Omitting it on POST retains the port-only behavior,
and omitting it on PUT preserves the current assignment.
Suricata's separate filter is not synchronized.

Collectors exposes remote connection/drop/reconnect counters. Capture remains
independent of the selected browsing screen. Local/split setup is in [README](../README.md).

## Session List

Sessions and chains share **Unsorted** (initial) and **Known** tabs, with Source,
flag, protocol and payload preferences stored separately per tab. Source-scoped
ordered HTTP rules, labels and user ownership are defined in
[session buckets](session-buckets.md).

Show time, source, endpoints, protocol, byte totals, flags and alert count.
Merge unique sessions by ID in descending ID order; loaded count is the number
of unique frontend rows. Capture-time ordering under high RPS remains an open
follow-up because workers may finalize in a different order.

Newest-page polling runs every five seconds at the live edge, pauses in history
or during active payload search, and resumes near the top. Upward movement
performs one anchored catch-up refresh. An observer sentinel loads older cursor
pages. Requests/results remain bounded; stale generations cannot replace a new feed.

Flag-bearing rows are visually prominent and Flags-only narrows results.
Metadata already supplies contains_flag, flag_direction and flag_count; the UI
must not rescan every payload to decide row flags. Detail highlights matched ranges.
Suricata alert count is a placeholder until backend enrichment is implemented.

## Session Detail

Opening detail gives its row a black inner outline. Close with the button or
Escape; show “Esc to close” beside the button. Wheel input over detail cannot
scroll the background list, including at boundaries; exposed list space can scroll.

Show C2S and S2C, each with ordinary copy. Text follows the shared
[readable-v1 contract](session-filtering-v2.md#canonical-payload-text);
HTTP path labels use the same readable escape decoding.
Format JSON off keeps HTTP/standalone JSON compact; on pretty-prints and expands
JSON object/array string fields. Embedded JSON strings decode Unicode in both
modes, up to four embedded levels; compact mode keeps them as strings, while
Format JSON expands them into objects/arrays. Escaped literal backslashes remain
literal, and malformed embedded JSON stays a string. Hex and stored bytes remain raw.
Unrecognized protocols retain raw visibility. Session values are raw_tcp,
http and websocket; only WebSocket Upgrade classification is currently implemented.

S2C headers show a gold flag icon and the number of unique flags beside the window
title; flagged response headers also use a gold tint. Hide the badge at zero.
Its localized tooltip reports unique flags and total occurrences, with correct
EN/RU plural forms. This applies to standalone details and chain windows in Text
and Hex, independently of Format JSON. Count unique canonical full matched values
within that window's S2C only, using backend-provided matches;
the frontend neither reruns FLAG_REGEX nor makes additional API requests.
Do not deduplicate across sessions. C2S has no header badge. Encoded spellings of
the same decoded flag share one unique value; occurrence counts still include
each match. See [#24](https://github.com/Thunboo/newhatch/issues/24).

New HTTP detail and chain windows follow [Atomic HTTP Sessions](http-sessions.md).
Unrecognized TCP remains inspectable; ambiguous HTTP associations are suppressed.

## Individual HTTP Export

C2S headers place cURL and Python logo actions before ordinary copy, with localized
tooltips and cUrl/python text fallback when assets fail. Export is frontend-only
and uses displayed UTF-8 text plus Format JSON; captured bytes validate framing.

Accept one complete, uncompressed UTF-8 HTTP/1.x request with origin-form target
and no body or Content-Length framing. Hex, partial/multiple requests,
binary/compressed/chunked bodies, Upgrade and unsupported/repeated headers disable
export with a reason. An incomplete TCP session may still hold one complete
exportable request. Ordinary copy remains available.

Use captured server IP/port by default and keep Host separately.
Decode query arguments into readable cURL options/Python params while preserving
repeated names; retain path escaping. Send displayed UTF-8 bodies with recalculated
Content-Length. Omit connection-specific headers and Accept-Encoding.
cURL requires 7.87+ for --url-query; Python requires Python 3 and requests.
Timeouts, redirects, destination overrides, authentication and response printing
are defined in [Python replay](python-replay.md). Runnable execution checks are in
[test/flag_test](../test/flag_test/README.md).

## Source traffic exports

Open **Exports**, choose a Source and enter a positive number of minutes (default
5). **Entire available period** disables the minutes field and preserves its
value. Creating an export snapshots the IDs already stored for the Source
across collectors, protocols and both buckets. A timed selection includes both
boundaries and uses capture end time. The entire-period selection includes all
retained sessions. Sessions committed later stay out even if their capture
timestamps fall inside the interval.

Each UTF-8 JSONL line contains one whole stored session, ordered by capture end
time and then session ID. Records carry capture timestamps in Unix microseconds,
source, collector, endpoints, protocol, HTTP and flag metadata. Each direction
has an `encoding` and `data` field. Readable UTF-8 (including tabs and line
breaks) round-trips through JSON strings. Other bytes use standard Base64.
Flag values, cookies and authorization headers remain as captured, subject to
the analyzer's existing capture and retention limits.

The analyzer writes files in the background. The list shows the source, period,
bytes and completed/total sessions. Active pages poll over HTTP every second.
Above 20 MiB the UI shows a warning and writing continues in the same file.
An empty selection produces an empty JSONL file. Missing sessions, segment
errors and write failures produce a failed entry with a reason and the last
completed count. Downloads become available on successful completion.

The protected API accepts `POST /api/exports` with `source_id` and `minutes`
(null for the entire period, 5 if omitted). `GET /api/exports` accepts a
`before` cursor and returns 50 entries per page. Use
`GET /api/exports/{id}/download` for a streamed attachment and
`DELETE /api/exports/{id}` for a finished or failed entry.
Files and their index live under `DATA_DIR/exports`. Closing the browser
leaves jobs running. Ready files survive analyzer restarts and segment retention
until manually deleted. Interrupted jobs are marked failed on startup.

## Session Chains

“Group into chains” switches to related whole-session pairs; it is off by default.
The card retains full filtered context, orders C2S before S2C and provides fixed
payload windows within outer scrolling, lazy payload loading, C2S-only individual
export and a whole-chain Python action. Correlation, the right-side scroll strip,
snapshots, complete-export preparation and query budgets are defined once in
[session chains](session-chains.md).

## Search and Filtering

UI exposes Source, Protocol, Flags-only and accumulated literal AND payload chips.
[Session filtering](session-filtering-v2.md) owns matching, edited/applied state,
Enter/Add/Refresh/polling behavior, notices, backend limits, the array API and
green Text highlighting of applied terms alongside yellow flag highlighting.
Planned personal Known/Unsorted rules and folders persist in the browser;
their [#29 specification](session-filtering-v2.md#planned-personal-classification-29)
is separate from the currently implemented search controls.

Endpoint IP/port and started_after are API-only; there is no upper/end-time bound.
Session pages cap at 200 and a payload request scans at most 2,000 prefiltered
candidates. Keep cursor pagination and bounded rendering.

## Runtime and scope

.env.example owns runtime defaults; [README](../README.md) owns local/split
deployment. Source ports are managed through UI/API, not a second static list.
Compose packages analyzer/frontend, optional passive Suricata and collector,
plus an opt-in test-flag fixture on port 18080. Payloads/SQLite belong only to analyzer.
Use minimum capture capabilities rather than generic privileged containers.

The performance direction is responsive sustained traffic, bounded memory,
little or no userspace work for unmonitored ports and low vulnbox resource use.
A formal Packmate/Tulip comparison suite is outside MVP, but future measurement
must remain possible.

Prohibited infrastructure, protocol expansion, PCAP retention, enterprise scope,
RBAC and automatic SQLite VACUUM are listed in [fixed decisions](agent-decisions.md).
Per-collector Source assignment and fleet orchestration are outside MVP.
