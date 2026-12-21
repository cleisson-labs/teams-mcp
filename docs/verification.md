# Verification record

## Media, files, native drafts, messaging writes, and repository cleanup

2026-12-21, macOS. Added 16 new MCP tools (35 total), multimodal MCP image blocks
for `teams_get_file`, inline AMS image extraction, Substrate `AllFiles` indexing
on `teams_get_shared_files`, Markdown → `RichText/Html` rendering with mentions
and quote-replies, native `RegularDraft` and `ScheduledDraft` CRUD, messaging
CRUD, reactions, saved messages, mark-read, group chats, and presence.

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 162 Rust tests (including `tests/media.rs`, `tests/write_and_drafts.rs`, multimodal server orchestration, write-dispatch regression, and 2xx ack handling). |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed. |
| `node --test tests/bridge.cjs` | Passed: 33 bridge tests (optional Graph/Presence tokens, allowlisted write/draft/AllFiles/Graph/Presence endpoints, binary download allowlists & 8 MiB cap, 2xx acks). |
| `python3 -m unittest discover -s tests -p 'test_*.py'` | Passed: 11 tests (including exact `release-files.txt` ↔ `Cargo.toml` parity). |
| `python3 scripts/package-release.py` | Passed (reproducible source archive). |
| `cargo build --release --locked` | Passed: **3,291,136 bytes**, SHA-256 `74ecf930ec92b7586152ad9721cec857e006a87ec66eb2dc0d2c510415dc960e`. |

Observed Red failures before their fixes: missing optional `graph`/`presence`
capabilities and `download` action in `bridge.js`/`lease.rs`; missing `media`,
`markdown`, `write_ops`, and `normalize::all_files` modules; non-profile write
operations falling through an old wildcard match in `Operation::requests()`
instead of unified dispatch; `teams_get_message` omitting
`view=msnp24Equivalent|supportsMessageProperties` and numeric `edittime`; and
HTTP 200 non-object ack bodies on `PUT`/`DELETE` returning `INVALID_RESPONSE`.

Controlled live verification on the owner's guest browser session (`lease`
transport, metadata-only output; all writes/drafts strictly restricted to
`48:notes` self-chat and deleted afterward):

- `teams_status`: `authenticated: true`, `capabilities: {search, chat, channels, files, presence}` all `true`; `tools/list`: 35 tools.
- `teams_get_presence`: succeeded (`availability` and `activity` present).
- `teams_get_shared_files` (`indexed: true`): succeeded via Substrate `AllFiles`.
- `teams_get_file` (AMS inline image): `auto` returned native MCP `image/png` block (72,111 bytes), `preview` returned `imgo` (9,132 bytes), `download` wrote a mode-`0600` private temp file (deleted after check).
- `teams_get_file` (SharePoint binary document): `metadata`, `auto`, `preview` (Graph thumbnail → native MCP image block), and `download` (25,113 bytes, mode `0600`, deleted after check) all succeeded.
- `48:notes` message lifecycle: `teams_send_message` → `teams_update_message` (`edited: true`) → `teams_add_reaction` (`like: 1`) → `teams_remove_reaction` (`like: 0`) → `teams_save_message` / `teams_list_saved` / `teams_unsave_message` → `teams_mark_read` → `teams_delete_message` (`gone: true`); `0` remaining test messages.
- `48:notes` draft lifecycle: `RegularDraft` (`create` → `update` with auto-resolved target → `delete`, `gone: true`) and `ScheduledDraft` (`create` → `update` preserving schedule → `delete`, `gone: true`); `0` remaining active drafts.

Not live-tested: `teams_create_group_chat` (skipped to avoid contacting other
people; covered synthetically), Windows/Linux runtime, `TEAMS_TRANSPORT=page`
live write cycle, and native App mode. `biome` and `clang-format-18` are not
installed locally and will run in GitHub Actions CI.

## Authentication recovery and existing-browser default

2026-11-05, macOS. Existing-browser authentication is now the default; lease
transport remains the default. Managed profiles require `--auth-source headless`.

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 131 Rust tests. |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed. |
| `node --test tests/bridge.cjs` | Passed: 28 bridge tests. |
| `python3 -m unittest discover -s tests -p 'test_*.py'` | Passed: 9 tests, including release-manifest parity and private-error reporting. |
| `cargo build --release --locked` | Passed. |
| `python3 scripts/smoke-clients.py --protocol-only` | Passed in installed Codex and Claude Code clients using temporary MCP configurations. Both received the expected error code, source, setup arguments, verification tool and single-retry guidance. |

Observed Red failures before their fixes: missing recovery metadata and structured
MCP content; the old headless default; browser/App login entering managed setup;
`BROWSER_BUSY` when switching an owned headless browser to setup; a setup-blocked
read recommending another login; hidden-target closure during concurrent reads;
missing recovery on partial unread results; and account changes accepted after
expiry, including the first failed page read and an internal readiness retry.

Regression coverage includes source-specific CLI setup, local setup versus verified
session status, permission denials, successful setup followed by the original read,
SIGINT/SIGTERM cancellation, active and queued reads across processes, and account
and tenant preservation. Existing input schemas and error codes remain intact.
Cancellation during managed browser startup waits for the owned startup transition
to settle before closing setup. Independent review findings were fixed and reviewed
again without outstanding findings.

No interactive Microsoft sign-in was completed or live Teams API reads verified
for this change. Before the CLI source fix, an initial regression test briefly
opened the existing managed setup profile; its connector-owned worker was stopped
without saving a selection. The test was corrected to use an isolated missing
profile and nonexistent browser executable. Subsequent verification uses synthetic
sessions; the client smoke test intentionally has no authentication. Linux/Windows
runtime behavior and organization-specific sign-in policies were not live-tested.

## Lease transport (branch `perf/token-lease`)

2026-11-04, same Mac and account; read-only calls, metadata-only reports. Lease is
now the default transport; `TEAMS_TRANSPORT=page` selects the previous one.

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 103 Rust tests (lease HTTP client against a local peer, allowlist, hidden-tab CDP fixtures, lazy lease handshake). |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed. |
| `node --test tests/bridge.cjs` | Passed: 26 tests, including the lease action excluding refresh tokens and other accounts. |
| `python3 -m unittest discover -s tests -p 'test_*.py'` | Passed: 8 tests. |
| `cargo build --release --locked` | Passed: 2,596,272 bytes. |

Live: all 19 tools succeeded with `TEAMS_TRANSPORT=lease` (people search still returns
`FEATURE_UNAVAILABLE` for the guest account). The managed browser stopped about 20
seconds after minting, and later calls ran over HTTPS with Chrome stopped. Lease
minting also worked against an already running browser through `--auth-source browser`,
and with `TEAMS_HIDDEN_TAB=1` through a hidden target that was closed afterwards while
the visible Teams tab was never used.

A 10-minute simulated agent session per transport (8 bursts of 4 calls, then 3 idle
minutes, memory sampled every 2 seconds): average memory 1,042 MiB (page) vs 80 MiB
(lease); Chrome running 578 s vs 22 s; Chrome CPU 28.4 s vs 16.2 s; median warm call
697 ms vs 711 ms; zero failed calls in both. Peak memory was the same (about 2 GB,
during the cold start); the MCP server grew from 8.0 to 11.9 MiB with the HTTPS client,
and the first call took 5.4 s instead of 2.9 s. The session runs used the lease build
before the hidden-tab option was added; the managed lease path is otherwise unchanged.

Renewal soak with the default transport: one MCP session ran list, unread and search
every three minutes for 31 minutes (11 cycles, 33 calls, zero failures). The first
mint left the search token 29 minutes; when it entered the five-minute window, the
next call started the browser, saw 4 minutes left, waited two seconds while Teams
renewed it to 68 minutes, and succeeded in 4.5 s. Warm calls had an 841 ms median.

Not run: the hidden-tab mode against the owner's own Chrome (it needs the owner's
debugging approval and a Teams sign-in in that browser).

## Lightweight runtime update (branch `perf/lightweight-runtime`)

2026-11-04, same Mac and account. Every call was read-only; reports kept metadata
only (timings, byte counts, item counts and error codes).

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 94 Rust tests. |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed. |
| `node --test tests/bridge.cjs` | Passed: 25 bridge tests. |
| `python3 -m unittest discover -s tests -p 'test_*.py'` | Passed: 8 tests. |
| `cargo build --release --locked` | Passed: **2,045,632 bytes**, SHA-256 `7e1d74127ed743ca65c1fb0e9924d5852493caca00246e8868e18612b922931e`. |

Red evidence: the seven new bridge tests failed against the previous `bridge.js`
and pass now; the restore-navigation readiness test failed without its fix. CDP,
cancellation and readiness fixtures were updated deliberately for the new protocol
(one attachment and bridge install per page, input passed to `callFunctionOn`).

Live checks with the managed headless browser:

- All 19 tools ran through one MCP session. `teams_search_people` still returns
  `FEATURE_UNAVAILABLE` for the guest account.
- The idle page froze after 15 seconds; the next call made it active again
  (64 ms including a fresh CLI connection). Two cold restarts succeeded on their
  first call after the restore-navigation fix.
- `auth compact` reduced the profile from 974 MiB to 245 MiB (Service Worker
  cache 727 MiB to 0); after one cold start it was 260 MiB. Sign-in was retained.
- `auth status` reported state without starting Chrome. `TEAMS_PREWARM=1` started
  the browser after initialization (initialize itself took 5 ms). `TEAMS_MCP_LOG=1`
  wrote sanitized timing lines and worker events. `TEAMS_BROWSER_LEAN=1` worked;
  one sample showed no clear resource gain, so it remains experimental.
- An observer on the page and the reachable Teams workers saw zero
  consumption-horizon (read position) writes during the benchmark run.

Before/after benchmark (medians of five warm calls each, same account): idle Chrome
CPU 1.28% → 0.60%; Skype token exchanges 36 per 46 calls → 2 per 64 calls; six
concurrent calls 2,716 ms → 616 ms; `teams_get_thread` with 50 messages about
7,143 → 3,973 tokens and its default page 7,143 → 1,618 tokens; binary 4.65 MB →
2.05 MB; dependency crates 129 → 97. Idle Chrome memory showed no measurable
change: an A/B on one binary gave 1,177 vs 1,211 MiB medians with freezing off and
on, and single runs ranged from 599 to 1,537 MiB. The tool catalog grew from
5,135 to about 9,578 bytes with eight new tools.

Not rerun: `scripts/smoke-clients.py` (it uses real model clients). The Windows CI
job and the tagged release workflow have not run on hosted CI.

## Previous record

2026-11-04, macOS. These are observed results on the owner's invited Teams
account, not a guarantee against future Teams changes or other tenant policies.
All connector operations exercised were read-only.

## Runtime verification and automated checks

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 71 Rust tests. |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed. |
| `node --test tests/bridge.cjs` | Passed: 18 bridge tests. |
| `cargo build --release --locked` | Passed. |
| `python3 scripts/smoke-clients.py --protocol-only` | Passed in actual Codex and Claude Code. Both discovered the tools and returned the expected `AUTH_SETUP_REQUIRED` without launching Chrome. |
| `python3 scripts/smoke-clients.py` | Passed in actual Codex and Claude Code. Both completed authenticated headless status and a unique negative message search. |

Binary used for these live checks: `target/release/teams-mcp`,
**4,646,208 bytes** (4.43 MiB).
SHA-256: `dbca2c980820316cd53e72f1de00543485ca810e603130e839dbf8eda9c06886`.
All six example JSON/TOML configurations parsed successfully.

Tested versions: Rust 1.99.1, Codex CLI 0.166.0, Claude Code 2.1.318,
Google Chrome 156.0.8078.80. Node and Python are verification tools only;
normal MCP operation uses Rust and the installed Chrome binary.

## Public source archive

The public release uses the 48-file allowlist in `release-files.txt`. A fresh
extraction passed `cargo test --locked` (71 tests),
`cargo clippy --locked --all-targets -- -D warnings`,
`node --test tests/bridge.cjs` (18 tests),
`python3 -m unittest discover -s tests -p 'test_*.py'` (7 tests), and
`cargo build --release --locked`. `cargo fmt --check` also passed.

The packaging tests first reproduced missing implementation and unsafe artifact
acceptance, then passed with the release packager. Independent review verified
the manifest, archive CRC, source-byte equality and portable examples. Gitleaks 8.30.1 reported no leaks in the extracted public
source. This is supporting evidence, not a guarantee that a scanner detects every
kind of sensitive data; signed-in profiles and private evidence are excluded by
the manifest.

GitHub Actions is configured for macOS and Linux, including source packaging and
secret scanning. Hosted CI has not run yet. The archive contains source only;
build and complete normal Teams sign-in on the destination computer.

## Live managed session

The owner completed normal interactive sign-in in the intended resource
organization. The bridge confirmed that the selected account and tenant matched
the intended identity and that search, chat and channel credentials were present.
`auth stop` saved only the validated email and tenant in a mode-0600 metadata
file, then closed the setup browser normally.

Headless restart retained the authenticated session. The first handoff exposed a
transient target-discovery failure; the final build waits within the existing
readiness deadline without attaching to foreign pages. The final client smoke
started from a stopped managed browser: Codex launched it headlessly and passed,
then Claude Code passed against the shared session. No new sign-in was required.

All eleven tools were exercised directly against the final release:

| Operations | Result |
| --- | --- |
| Status, own profile, login recheck | Passed; correct account and tenant. |
| Message search | Passed; unique query returned zero results. |
| Channel discovery | Passed; one matching joined channel returned. |
| Known-person lookup | Passed for the selected account. |
| Recent conversations | Passed; ten conversations returned. |
| Thread and message retrieval | Passed; three thread messages and one selected message read. |
| Unread state | Passed for the selected conversation; bounded coverage remains explicit. |
| People suggestions | Teams rejected this guest feature; the connector returned `FEATURE_UNAVAILABLE`. This is an account limitation, not a successful people search. |

Live checks printed booleans, counts, timings and sanitized error codes only.
Conversation IDs, message bodies and credentials were not included in reports.

## Regression evidence and review

Observed failures preceded the relevant fixes:

- The original App automation runner left stdin open and timed out on harmless
  `osascript` evaluation. The regression now completes.
- A native exception could leak an untrusted error marker, and an expired active
  identity could select another cached identity under a tenant-only constraint.
  Bridge regressions now reject both behaviors.
- Cancelled MCP work retained a pending CDP socket. Cancellation now closes it
  promptly and a subsequent request succeeds.
- Managed lifecycle tests exposed stale endpoint reuse, unsafe existing profile
  permissions, premature stop completion and abrupt startup termination that
  left a Chromium profile lock. Tests now cover graceful owned-child cleanup,
  concurrent clients, explicit headed setup and private profile handling.
- Saved account/tenant selectors initially were not bound into bridge calls.
  The regression now proves this binding only for managed Headless mode.
- Synthetic Chrome experiments established that normal restart discards session
  cookies; `--restore-last-session` retains them. Combining restore with a startup
  URL duplicates the page, so headless launch omits that URL.
- Early empty targets could create a duplicate restored page. Bootstrap now waits
  before its empty-browser fallback, and navigation checks the current origin
  atomically before touching a blank or Microsoft sign-in page.
- A real cold call returned `TEAMS_TAB_REQUIRED` before restoration finished.
  `cargo test --locked --test cdp readiness::headless_restoration_waits_through_transient_navigation_without_trusting_it -- --exact`
  reproduced the failure before the fix. Discovery now waits boundedly through
  transitional URLs; foreign pages are never attached to or evaluated.

Independent review confirmed the scoped fixes and reran six managed unit tests,
eleven managed integration tests, nineteen CDP tests and the cancellation test.
The reviewer also executed the actual navigation guard against nine synthetic
current-origin cases, including foreign redirects and misleading hosts.

## Resource use and remaining limits

After both client tests, process inspection found **one Rust supervisor and one
headless Chrome browser**, with ten Chrome processes including its helpers.
The supervisor used approximately 2.5 MiB RSS. Two Chrome process-tree samples
summed to approximately 688–941 MiB RSS; this double-counts shared pages and is
not a physical-memory benchmark. The Teams web application dominates resource
use. The connector shares Chrome between clients and stops it after five idle
minutes; no Node/Playwright process is part of its runtime.
The test browser was stopped after verification; its saved profile was retained
and its Chromium lock released. The next normal tool call can start it headlessly.

Existing-browser mode passed authenticated API/client checks in earlier builds.
Its approval-based Chrome connection can require consent after reconnecting;
the final successful client runs above use managed Headless mode.

Native App authentication remains blocked on Teams 26289.204.5281.6363:
Apple Events returned `APP_AUTOMATION_DISABLED`, and the approved debug-port
restart logged `shell_remote_debugging_port_blocked`. Native adapters have
synthetic coverage but no successful live App authentication. The managed
headless mode operates independently of whether the Teams App is open.

Claude Desktop UI, Windows, Linux, consumer accounts and national clouds were
not live-tested. Microsoft can require interactive sign-in again or deny access.
No send or mark-read operation was invoked, and no global MCP registration was
replaced. Runtime credentials remain in the dedicated browser profile outside
this repository.
