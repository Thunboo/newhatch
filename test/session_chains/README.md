# Session-Chain Verification

The agreed behavior and API limits are in
[session chains](../../docs/session-chains.md). Tests use temporary data and
mocked browser API responses; production `.env` and traffic data are untouched.

## Rust And Frontend Checks

With Rust 1.85 and Node/npm available, run from the repository root:

```bash
cargo fmt --all --check
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
npm --prefix frontend ci
npm --prefix frontend run lint
npm --prefix frontend run build
```

Rust tests cover analyzer-owned capture timestamps, retransmissions/empty
directions, collector identity, additive legacy migration, payload-pointer
preservation, slow responses followed by prompt requests, exact twelve-second
response-end idle boundaries, overlapping/pipelined response endings and bounded
expiry indexes, independent parallel-chain adjacency, TCP generations,
exact optional Cookie/Authorization evidence, response cookie issuance across
connections, language exclusion, scope, expiry, ambiguous issuance, latest-head selection without union,
100/101-step boundaries (including equal timestamps), all key components,
equal-time ordering, filtered full context, list/member pagination, late merging,
retention, continuation across capped chains after 2,000 payload candidates and
SQL interruption. Legacy credential-indexing checks cover bounded fingerprints,
resumable failures, repeated startup without payload rereads and unchanged segment
bytes/pointers. A bounded active-head check verifies observable budget exhaustion.
Budget checks cover positive timeout/VM-step configuration, raised defaults,
per-reader cumulative SQL work, independent timeout/VM interruption and HTTP 503
from chain list/member reads and session classification under a custom budget.
Authentication integration tests cover both chain routes and invalid cursors/filters.
Payload filtering checks cover shared limits, 128/129 Unicode code points,
duplicate terms, literal case-sensitive AND across both directions, rejection of
cross-direction boundary matches and terms split across chain members. The API
fixture searches beyond 2,000 candidates with a continuation cursor and verifies
full chain context. Combined flag/payload checks include non-flag registration
context with a later flagged member, flag-free exclusion of mixed chains,
unchanged standalone flag predicates and rejection of payload terms split across
members.

## Browser Checks Without Docker

Install the browser test runner outside the repository, then run the dedicated
configuration from the repository root:

The complete suite also requires Python 3 with `requests` to execute generated
scripts against a temporary loopback-only HTTP receiver. A temporary virtual
environment keeps these test dependencies outside the repository.

```bash
CHAIN_TEST_TOOLS="$(mktemp -d)"
npm install --prefix "$CHAIN_TEST_TOOLS" --no-audit --no-fund @playwright/test@1.51.1
"$CHAIN_TEST_TOOLS/node_modules/.bin/playwright" install chromium
python3 -m venv "$CHAIN_TEST_TOOLS/python"
"$CHAIN_TEST_TOOLS/python/bin/pip" install requests
NEWHATCH_TEST_RESULTS="$CHAIN_TEST_TOOLS/results" NEWHATCH_TEST_PYTHON="$CHAIN_TEST_TOOLS/python/bin/python3" NODE_PATH="$CHAIN_TEST_TOOLS/node_modules" "$CHAIN_TEST_TOOLS/node_modules/.bin/playwright" test --config=test/session_chains/playwright.config.cjs
```

The configuration starts and stops a temporary Vite server on port 4173 and runs
auth/localization/feed, chain UI, session filtering and framing/Python replay checks.
The command sets a temporary results directory for all screenshots, including
the shared auth/feed tests whose standalone fallback is `/results`. Overrides:
`NEWHATCH_TEST_RESULTS`, `NEWHATCH_TEST_NODE`, `NEWHATCH_TEST_CHROMIUM`,
`NEWHATCH_TEST_PYTHON`.

Chain browser coverage verifies the default checkbox, active filters, whole-pair
order and timestamps, C2S-only per-window cURL/Python actions, clipboard/Hex behavior,
progressive metadata/payload loading, fixed window heights, independent inner
and outer scroll with no background movement, mobile layout, Escape and removal
of stale rows after a late bridge merges chains.
Accumulated-payload checks cover native browser find across offscreen C2S/S2C,
no repeated reads on scrolling back, completion after scrolling away, abort on
close, three-second cache reuse/expiry, fresh outer/inner scroll positions on
every reopening, snapshot isolation and cache clearing on filter changes.
S2C header-badge coverage checks per-window unique counts and occurrence tooltips,
C2S exclusion, zero hiding, exact byte identity before display decoding, long
matches, Text/Hex/JSON stability without extra reads and EN/RU mobile layout.
`test/auth/payload-highlighting.spec.cjs` covers applied-term highlights in both
directions and chain context, drafts/pending removals, green/yellow intersections,
literal/case-sensitive/overlapping matches, raw-to-visible provenance through
UTF-8/escapes/JSON, embedded depth, unchanged formatting/copy, a large loaded
stream and display-mode changes without new payload requests.

Payload display checks in `test/auth/frontend.spec.cjs` and
`test/auth/session-chains.spec.cjs` verify readable embedded Unicode with
Format JSON off/on, preserved string fields in compact mode and expanded
objects/arrays in formatted mode. Coverage includes standalone and HTTP bodies
with CRLF/LF separators, C2S/S2C session and chain windows, Cyrillic, surrogate
pairs, literal backslashes/quotes/control escapes, percent decoding, malformed
input, the four-level embedded-JSON limit and byte-identical Hex round trips.

`test/auth/session-filtering.spec.cjs` exercises both list modes: draft input,
Enter/Add, duplicates, pending chip removal, Refresh, blank submissions including
an in-flight request, Source/Protocol/Flags-only application, polling eligibility,
failed application, stale first-page/history replies, backend-driven count limits
and Unicode length. A raised advertised limit permits eleven chips without UI
changes; Russian mobile layout and pending copy are checked too. Delayed
responses and DOM mutation tracking verify that Enter/Add never briefly renders
the Refresh notice; current failures restore it and obsolete failures do not.

The chain-card scenario also verifies that the small scroll hint appears below
Text/Hex in chain detail and is absent in ordinary session detail.

The additional responsive strip scenario checks 26% width with a 100 px minimum and outer-scroll routing over C2S and S2C
without moving payload offsets, Python/raw copy controls above the layer,
right-edge scroll routing and background isolation at the chain end
on both desktop and mobile viewports.

Whole-chain export coverage includes all 30 paginated members without scrolling,
multiple requests inside one C2S, Unicode/JSON display transforms, contextual
offscreen failures without partial copy, retry, abort on close, retention changes
and Russian mobile clipboard fallback. The toolbar action is absent from ordinary
session detail and stays centered on mobile.

`replay.spec.cjs` executes generated Python against a temporary HTTP receiver,
checking request order, byte-accurate Unicode bodies, cookie replacement/deletion
and initial cookies under DNS, single-label, IPv4 and IPv6 Host headers. HTTP 500
does not skip later requests and 302 does not introduce an uncaptured redirect.
Framing tests reject incomplete, binary, chunked, compressed, Upgrade and invalid
header inputs with the failing request index.
Individual and chain replay checks verify case-insensitive Authorization omission,
unchanged unrelated headers, and explicitly configured session authentication
across requests in one captured payload and later chain members.
Delay checks execute real sleeps at both 0.5/1.5-second bounds, using a controlled
random draw to verify independent pauses after printed responses, within one C2S
and across members. Individual exports and one-request chains perform no sleeps;
the first and last requests have no leading/trailing pause.

Conditional-helper checks verify helper/import
omission without initial cookies, for a single request, for first-only cookies,
and when later cookie names or hosts differ. The first captured Cookie header
still reaches the receiver, and Session continues to process response cookies
without the helper. Reused-cookie initialization covers DNS, single-label, IPv4 and IPv6 Host cases.

## Python Replay Destination And Flush (Issue #20)

The [Python replay contract](../../docs/python-replay.md) is verified through
executed individual and chain scripts: captured defaults, IPv4/FQDN/IPv6 argv,
unchanged captured ports, original Host without argv and adaptive existing Host
with argv, absent Host in explicit headers, query/body
preservation and argument rejection before any request. Fixture FQDN resolution
is redirected to loopback in the test process, with an assertion on the hostname
passed to DNS. Actual IPv6 servers listen on `::1`.

Cookie checks cover replacement/deletion with argv, no Host and mixed
captured/absent Host, including runtime-dependent reuse and different captured
Host values converging under argv across ports with IPv4/IPv6. Buffered stdout checks
hold a later HTTP response open until the preceding flag is visible in the pipe;
they run without Python's unbuffered mode. Transport failure stops later requests
while preserving prior printed bodies; HTTP 500/302 bodies remain visible.

## User-Run Docker Checks

Agents must not invoke Docker or OrbStack. If verification is performed through
the existing isolated images, the user can run these exact commands:

```bash
docker run --rm -v "${PWD}:/workspace" -v newhatch-cargo-registry:/usr/local/cargo/registry -v newhatch-cargo-target:/workspace/target -w /workspace rust:1.85-bookworm cargo test --workspace
docker build -f test/auth/frontend.Dockerfile -t newhatch-auth-ui-test .
docker run --rm --shm-size=256m -v /tmp/newhatch-auth-ui:/results newhatch-auth-ui-test
```

The browser image already includes `test/auth/*.spec.cjs`, including chain tests.
For live target-host validation, use local capture and then the collector split:
send successive requests on one connection, independent connections without
credentials, connections sharing an explicit Cookie/Authorization value, a gap
over twelve seconds after the previous response, 101 requests and traffic to a different Source. Check grouping and
full-context flag filtering, then inspect both scroll levels with long streams.
Legacy data should remain separately inspectable with unknown times. These
checks require the user's actual Linux capture topology.
