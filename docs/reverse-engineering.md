# Teams Web API & Runtime Investigation

These findings document observed Microsoft Teams web client APIs, token caches,
and browser/app runtime behavior. Teams' private APIs and cache formats are not
a supported Microsoft integration contract.

## Managed headless architecture

The user explicitly permitted a headless browser after trying a pure-HTTP design.
The final runtime therefore uses the existing isolated-world bridge with a small
Rust Chrome supervisor. It removes Playwright/Node and the separate OAuth/token
store experiment. Chrome owns the persistent sign-in and normal MSAL renewal;
credentials are not exported to Rust, a plaintext cache or an MCP client.

One dedicated profile and one managed Chrome instance are shared across Codex and
Claude, with inter-process startup locking and idle shutdown. Initial sign-in is
an explicit headed setup command. Existing browser and App sessions remain
separate, explicitly selected transports. No automatic source/account fallback
occurs. This lifecycle is a reconstruction choice, not a claim that the installed
package uses an identical supervisor.

[Chrome documents](https://developer.chrome.com/docs/automation-and-testing/headless)
that its unified headless mode runs the browser without displaying platform
windows. The connector uses the already installed binary and its normal sandbox.

The earlier device-code experiment was denied with AADSTS53003 (Conditional
Access) and an unregistered-device diagnostic. No credential was issued or saved.
The device-code path is removed; normal browser sign-in still has to satisfy
Microsoft's access checks. Request/correlation IDs and other personal diagnostics
are intentionally not retained here.

Public Teams web bundles corroborate normal MSAL silent acquisition with
interactive fallback and tenant-specific authorities. REA parent
`ev_55145099eabc21f25b3e1eb0dc6b47b8eea9d082aabbc6e3dedcc2e3132f1135`
analyzed three selected scripts, zero parse failures; two other files were
unselected. The semantic graph is partial. Root SHA-256:
`e668549edb0242351c7f805c915e8d902664f119c92d02cd62905046f75a1001`.
This establishes shipped behavior, not live authentication success.

Two restart failures were isolated during the managed-browser checks:

- A generic Microsoft account picker did not recognize the invited email. The
  same browser reached the expected email-OTP flow when Teams received the
  resource tenant and login hint. The public `async-entry` bundle reads the
  `tenantid` and `login_hint` query values (observed byte offset 4,705,474 in the
  retained 8 MiB partial download, SHA-256
  `27e4e52f694457a756f3ce366818c53d2339aa19e8e5109777d130808f918276`).
  This is a direct observation of retained bytes, not a complete bundle analysis.
  The connector now remembers only the selected email and tenant after setup and
  binds subsequent bridge calls to them.
- An isolated Chrome 156.0.8078.80 experiment with a synthetic localhost cookie
  showed that a normal clean restart discarded the session cookie, while
  `--restore-last-session` preserved it across repeated restarts. Adding an
  explicit startup URL alongside that flag produced two tabs; restoration without
  a URL produced one. Managed headless startup therefore restores the session
  without appending a duplicate Teams tab. No cookie lifetime, credential,
  browser policy or real account data was changed by that experiment.

These fixes preserve normal browser behavior; they do not extend a Microsoft
session past its own expiry or remove an interactive sign-in requirement.

## Browser adapter

The new adapter attaches to an explicitly approved, existing Chrome/Chromium CDP
session. It selects an exact Teams origin and runs its fixed JavaScript bridge in
an isolated world. Tokens and HTTP authorization stay in the page. The MCP client
receives only normalized tool results and sanitized errors.

Observed formats:

- MSAL entries: HKDF-SHA256 with nonce salt and client-ID context, then AES-GCM.
  The cache encryption cookie belongs to the same origin/session.
- Teams resource cache: AES-256-CBC with an exported browser key and per-entry IV.
- Teams discovery provides regional chat, channel and profile service roots.
- Chat/profile requests exchange the existing Spaces access token at Teams'
  authz service for a Skype token. No refresh token is read or exported.
- Substrate search requires correlation IDs. The observed guest account cannot
  use the people-suggestions provider; it receives `FEATURE_UNAVAILABLE`.

Sources: [MSAL cache documentation](https://github.com/AzureAD/microsoft-authentication-library-for-js/blob/dev/lib/msal-browser/docs/caching.md),
[MSAL browser crypto implementation](https://github.com/AzureAD/microsoft-authentication-library-for-js/blob/dev/lib/msal-browser/src/crypto/BrowserCrypto.ts),
[Chrome's existing-session debugging workflow](https://developer.chrome.com/blog/chrome-devtools-mcp-debug-your-browser-session).
Chrome's approval mode requires consent for each new debugging connection. Reusing
a connected socket preserves the approved session for subsequent tool calls.

The installed browser's loaded Teams bundles corroborated the CBC resource-cache
format and native encryption-key bridge. These are public shipped assets fetched
without cookies; retained only under `.private/web-assets/`.

## Native Teams app

Target: `/Applications/Microsoft Teams.app`, bundle `com.microsoft.teams2`, version
`26289.204.5281.6363`. The actual running WebView profile is
`EBWebView/WV2Profile_tfw`, not the nearly empty `Default` profile.

Schema-only investigation found encrypted resource tokens, empty plaintext token
fields, and no browser-style exported key. The active identity is recorded in
`tmp.auth.v1.GLOBAL.User.User`; it takes precedence over other clients' MSAL state.
Expired credentials never cause a switch to another cached identity, including
when only a tenant constraint is supplied. A different identity requires both an
explicit account and tenant. The earlier cache-reader prototype was removed:
the final connector performs no direct cache-file or Keychain reads.

Native static analysis located the actual encryption path:
`acquireEncryptionKey` → `AuthEncryptionManager::GetEncryptionKeyForBridgeId` →
`TeamsCloudManager::GetCloudOriginForBridgeId` → `CredentialVault::Get` →
`SecItemCopyMatching`. The matching setter uses `SecItemAdd`/`SecItemUpdate`.
Static disassembly established a generic-password Keychain query using cloud
origin as `kSecAttrAccount`, `kSecUseDataProtectionKeychain=true`, and
`kSecReturnData=true`. Metadata-only probes for the observed origin returned
`-25300` (not found), including a separate legacy-query probe. This does not
establish that a standalone connector can access the App's item. No key was
returned or saved, and no process was attached or memory read.

The shipped `Resources/client-bindings/bundle.js` exposes
`nativeModules.Auth.acquireEncryptionKey`, which invokes
`auth.acquireEncryptionKey` and returns a `result` field. The final design calls
this bridge inside the App, where the key and HTTPS credentials remain. It can
run through macOS Apple Events or an explicitly configured App CDP endpoint.
Synthetic tests verify this contract; they do not establish live App access.

Runtime checks after explicit owner approval established the current blocker:

- **Apple Events:** the WebView's JavaScript setting exists but its menu item is
  disabled. Normal UI activation did not enable it. The working Rust adapter,
  directed at an existing numeric window ID, returned `APP_AUTOMATION_DISABLED`.
- **App CDP:** Teams was gracefully restarted with its built-in
  `--remote-debugging-port=9223` argument. The new main process contained that
  argument, but no endpoint appeared. Its new startup log contained
  `shell_remote_debugging_port_blocked` in one failure record (the event name
  appears twice within that record). Static code in
  `ReportRemoteDebuggingPortBlocked` connects that event to a startup port
  request; it does not establish the underlying blocking predicate. The absence
  of a listener alone would not have established App-side blocking.

These observations block live native authentication on the tested installation.
They do not prove that every Teams build rejects automation, identify an
administrator setting that permits it, or justify bypassing the restriction.
No preferences, enterprise policy, executable signatures or Keychain permissions
were changed. The App was left running with its existing signed-in profile.

Native executable arm64 SHA-256:
`8b533bee873352a22aceee2874849b1903b265f5edb9bbf645be50e7a9665006`.
WebView framework evidence `ev_c784f91fc0f7eb1a39297bd0ce881bc4f58d5924212b76fdae52a5e0dbca8f29`
proves an additional-browser-arguments selector, not a supported environment flag.
Bounded misses for guessed flags are not proof that all debug options are absent.

Native REA exports are retained under `.private/native-rea.json` and
`.private/native-auth-rea.json`. The exact Keychain query and startup-gate findings
also use focused static LLDB disassembly, distinguished from runtime observations
above. Private logs and cache content are not copied into this report.

## Read-only endpoint observations (2026-11-04)

A metadata-only probe ran inside the managed page's isolated world with the
existing bridge's token handling. It returned key names, types, counts and HTTP
status codes only; no values, tokens or message content were retained.

- The Skype token exchange (`authsvc.teams.microsoft.com/v1.0/authz`) returns
  `tokens.expiresIn` (2,203 seconds observed) and `regionGtms`, whose
  `chatServiceAfd`, `chatSvcAggAfd` and `middleTier` values equal the cached
  discovery roots. The bridge reuses the token until shortly before expiry and uses
  those roots only as a validated fallback.
- System conversations exist for `48:notifications` (activity feed:
  `reaction`, `mention`, `reactionInChat`, `mentionInChat`, `replyToReply`),
  `48:mentions`, `48:threads` (followed threads), `48:calllogs`, `48:notes`,
  `48:annotations` and `48:tagmentions`. Their messages carry an `activity`
  property with source thread, message, reply-chain, sender and preview fields.
  `48:saved` returned HTTP 404, so saved messages are not offered.
- CSA `/api/v1/teams/users/me/conversationFolders` returns folders including
  `Favorites` with conversation IDs.
- Chat messages accept a `startTime` (epoch milliseconds) filter: all returned
  messages were at or after it and matched the unfiltered count in that window.
  Message properties include `emotions`, `mentions`, `files`, `links`, `cards`,
  `qtdMsgs`, `subject` and `edittime`, some as JSON strings.
- `/v1/threads/{id}/consumptionhorizons` returned HTTP 403 for a channel and an
  empty list for meeting and 1:1 chats, so it cannot resolve unknown read
  positions. 16 of 23 previously unknown conversations were empty conversations.
- Middle-tier `calendarView` paths returned HTTP 400/404 and `meetingInfo` held
  only an RSVP status, so meetings are not offered. The Exchange search source
  returned zero results for the guest account and is not offered.
- Substrate search honours `from:` and `sent>=`/`sent<=` filters (result totals
  changed accordingly).
- In the headless page, `document.visibilityState` was `visible` and
  `document.hasFocus()` was `true`. Freezing the idle page
  (`Page.setWebLifecycleState`) cut its CPU from about 2–5% to 0.5%; the next call
  made it active again in tens of milliseconds.

## Token lifetimes and renewal (2026-11-04)

A metadata-only probe read token expiry claims inside the managed page; no token
values were returned. Access tokens for chat (Spaces), search (Substrate) and
channels (CSA) had 85, 78 and 92 minute lifetimes without long-lived (CAE) claims.
The Skype token's `expiresIn` matched the remaining Spaces token lifetime. The single
MSAL refresh token carried an expiry with about 16 hours remaining, consistent with
the 24-hour limit for browser (SPA) refresh tokens, so exporting it could not remove
the browser anyway.

Teams did not renew still-valid tokens at boot: a later cold start held the same
tokens. After the search token had expired, the next cold start obtained a new one
within about two seconds. The lease transport therefore uses the same five-minute
margin as MSAL's renewal window and, when a needed token is inside it, re-reads the
session for up to 30 seconds while Teams renews it.

## Expanded API, media, write and draft observations (2026-12-21)

Metadata-only probes and a controlled self-chat (`48:notes`) CRUD validation on
the guest account established the following contracts without requiring workspace
administrator approval:

- **Optional cached tokens:** The active Teams browser session already caches
  short-lived access tokens for `https://graph.microsoft.com` (carrying
  `Files.ReadWrite.All`, `Sites.ReadWrite.All`, `ChatMessage.Send`, etc.) and
  `https://presence.teams.microsoft.com/`. Exposing them optionally in `lease`
  and `status.capabilities` (`files`, `presence`) preserves compatibility when a
  tenant omits them (missing optional tokens fail fast with `FEATURE_UNAVAILABLE`).
- **Inline AMS images:** `*.asm.skype.com` and `*.asyncgw.teams.microsoft.com`
  `/v1/[{tenant}/]objects/{id}/views/{imgo|imgpsh_fullsize}` return HTTP 200 with
  `Authorization: skype_token {skypeToken}` and `credentials: 'omit'`.
- **SharePoint/OneDrive files via Graph:** `GET /v1.0/shares/u!{base64url}/driveItem`
  with `Prefer: redeemSharingLink` returns HTTP 200 with `@microsoft.graph.downloadUrl`,
  `size`, `file.mimeType`, and `currentUserRole.blocksDownload` even on guest-shared
  `-my.sharepoint.com` URLs; `GET .../driveItem/thumbnails` returns HTTP 200 with
  preview thumbnails. Pre-authenticated download URLs do not take an `Authorization` header.
- **Substrate `AllFiles`:** `GET https://substrate.office.com/AllFiles/api/users('OID%3A{oid}%40{tid}')/AllShared`
  returns HTTP 200 with indexed `Items` (`FileData` / `LinkData`) and `SkipToken`.
- **Write endpoints (`chatsvc`):** `POST /v1/users/ME/conversations/{id}/messages`
  (201, ID in `Location` header last segment and `OriginalArrivalTime`), `PUT` edit (200
  empty body), `DELETE ?behavior=softDelete` (200 empty body), `PUT`/`DELETE`
  `.../properties?name=emotions` (200 empty body), `PUT .../properties?name=consumptionhorizon`
  (200 empty body), `PUT .../rcmetadata/{rootOrMsgId}` (200 empty body; lazily materializes
  `48:saved`), and `POST /v1/threads` (group chat / 1:1 thread materialization).
- **Native drafts (`chatsvc`):** `GET /v1/users/ME/drafts` returns 404 before the
  first draft ever exists (normalized to empty list) and retains deleted draft
  tombstones with `properties.deletetime` (filtered out). `POST /v1/users/ME/drafts`
  (201, ID in `Location`), `PUT /v1/users/ME/drafts/{id}` (200 empty body), and
  `DELETE /v1/users/ME/drafts/{id}` (200 empty body, no `softDelete` query) work for
  both `RegularDraft` and `ScheduledDraft`. Note: `innerThreadId: "48:notes"` returns
  `404 ThreadNotFound`; mapping `48:notes` to `19:teamsstream_notes_{oid}@thread.v2`
  succeeds with 201/200.
- **Presence:** `GET https://presence.teams.microsoft.com/v1/me/presence` returns HTTP 200.
- **Confirmed guest limitations (not exposed):** `GET /v1.0/me/drive` returns HTTP 403
  `notAllowed` (no personal OneDrive license → no local file upload tool);
  `middleTier` `calendarView` returns HTTP 400 (no Exchange mailbox → no calendar tool).

## Design and protocol

This server uses [the official Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk)
and [newline-delimited stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports).
Initialization and tool discovery do not access Teams. Authentication failures
are tool errors, so clients can still discover and diagnose the connector.

All requests remain strictly allowlisted to verified Teams, Substrate, Microsoft
Graph, Presence, and AMS/SharePoint endpoints. Arbitrary URLs, arbitrary
JavaScript execution, and token export are not exposed. Channel discovery covers
joined teams; pagination and unread uncertainty are explicit in normalized
results.

## Acceptance and verification

| Requirement | Evidence and result |
| --- | --- |
| Rust standalone binary | Release binary built from this repository; no Node dependency at runtime. |
| Headless normal operation | Authenticated restart and actual API calls passed with the managed browser hidden; details in `verification.md`. |
| Reuse browser authentication | Live Teams API checks passed without a second login or token export. |
| Codex, Claude Code, and Antigravity CLI compatibility | Protocol/error checks and authenticated status/search passed across clients. |
| Reuse native App authentication | Implemented and covered with synthetic tests; live access blocked by both App automation interfaces. Requirement remains unverified. |

Independent review found and reproduced an AppleScript stdin/EOF timeout, a
native-error redaction gap, a tenant-only account-selection gap, and an MCP
cancellation gap that retained a pending connection until timeout. Focused tests
failed before each fix and passed afterward. Authentication remains lazy, so
missing or blocked sessions do not prevent MCP initialization and tool discovery.
