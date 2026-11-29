# 飞花 - PetalDesk 浏览器增强扩展

This directory contains the shared WebExtension implementation used by the
飞花 - PetalDesk browser enhancement. The Firefox build combines the existing
long-capture feature with the password-manager companion, linked local TOTP
flow, and top-level passkey relay to the desktop vault. The extension has no runtime npm dependencies. Release packaging downloads
the pinned `web-ext@10.5.0` tool via `npx` for AMO validation, archives, and
optional signing.

## Build and test

From this directory:

```powershell
npm test
npm run build
npm run package:extensions
npm run package:firefox
```

The build creates two unpacked extensions:

- `dist/chromium`: Chrome and Edge Manifest V3 extension with the same popup,
  long-capture, password, and linked TOTP features as Firefox. Its manifest key
  fixes the unpacked extension ID as `eclmlkbklcpcaijloflmohfpeldcbjkp`.
- `dist/firefox`: Firefox Manifest V3 extension using the stable Gecko ID
  `petaldesk-capture@petaldesk.app`.

`npm run package:firefox` validates the Firefox build and creates a versioned
`dist/artifacts/PetalDesk_Firefox_AMO-upload_*.zip`. This ZIP is for a public AMO
listed upload; it is not a signed, user-installable extension. The same command
also creates `PetalDesk_Firefox_AMO-source_*.zip` with readable source, tests,
build scripts, and reviewer fixtures. API signing is optional and requires an
explicit channel. After setting `AMO_JWT_ISSUER` and
`AMO_JWT_SECRET`, run one of:

```powershell
.\scripts\package-firefox.ps1 -Sign -Channel Listed
.\scripts\package-firefox.ps1 -Sign -Channel Unlisted
```

Unlisted signing downloads an XPI under `dist/signed`. Listed API submission may
not return an XPI until Mozilla makes it available. Without `-Sign`, packaging
never requires AMO credentials or performs an external submission. Chrome/Edge
packaging creates `dist/artifacts/PetalDesk_Chrome_unpacked_*.zip`. The archive
must be extracted and loaded through Chromium developer mode; its presence in a
GitHub Release does not mean it is listed in the Chrome Web Store.

The Firefox manifest declares required `websiteActivity` for scroll geometry
and required `authenticationInfo` for usernames, passwords, and short-lived
linked TOTP filling; both are granted at installation time. The toolbar action
opens a popup with four PetalDesk launchers, login-detection status and controls,
connection diagnostics, and fixed account cards for the active tab. Login
detection starts enabled, but the user can turn only that feature off without
disabling fill, copy, linked MFA, or long screenshots. The Native Messaging host
is on the same machine; the extension does not send data to a remote service.
AMO listing, privacy, permission, and reviewer drafts are in `amo/`.

## Capture protocol

The background process connects to the Native Messaging host
`com.petaldesk.capture`. It opens protocol v1 with an `extension.ready` message.
Native requests use this envelope:

```json
{
  "protocolVersion": 1,
  "type": "command",
  "id": "request-id",
  "command": "prepare",
  "tabId": 123,
  "frameId": 0,
  "payload": {
    "anchor": { "x": 640, "y": 400 }
  }
}
```

Responses use
`{ "protocolVersion": 1, "type": "extension.response", "id": "...", "ok": true }`.
Supported commands are `prepare`, `start`, `step`, `status`, `restore`, and
`cancel`. `ping` is handled directly by the background process. When `tabId`
is omitted, the active tab in the current window is used. `frameId` defaults to
the top frame.

The content script:

1. Locates the nearest vertically scrollable ancestor under the anchor.
2. Saves the original scroll offset and inline `scroll-behavior` value.
3. Pauses CSS animation and transition effects during capture.
4. Leaves fixed and sticky elements visible for the first frame, then hides
   and later restores their inline visibility.
5. Waits for animation frames and a quiet DOM interval after each scroll.
6. Reports actual scroll movement and bottom-of-container state.

`restore` and `cancel` both reverse every page mutation and return the original
scroll position. Browser-restricted pages fail at message delivery so the
desktop application can fall back to its general capture engine.

Native host templates and Windows registration instructions are under
`native-host/`.

## Password protocol

Firefox and Chrome advertise `password-fill`, `password-capture`, and
`second-factor-fill-v1` plus these commands:

- `password.open`
- `password.offerFill`
- `password.offerFillDirect`
- `password.provideCredentials`
- `password.cancelFill`
- `password.requestConsent`
- `password.setCaptureEnabled`
- `password.captureMatch`
- `password.saveResult`
- `password.resolveCapture`
- `password.startTemplateRecording`
- `password.cancelTemplateRecording`
- `password.getStatus`
- `password.updateBadge`
- `password.armSecondFactor`
- `password.offerSecondFactor`
- `password.provideSecondFactor`
- `password.cancelSecondFactor`
- `password.confirmMfaCopy`
- `password.copyMfaResult`
- `password.deleteResult`
- `password.capturePreferenceResult`

`password.requestConsent` is a no-op compatibility probe: authentication
access is a required install-time permission, so it always reports a granted
state. `password.updateBadge` caches up to 16 account summaries
(`entryId`/`username`/`siteName`/`hasMfa`, never an MFA ID or secret) for one
tab, mirrors the count into the toolbar badge, and backs the action popup. The
popup talks to the background over `petaldesk.popup.*` runtime messages
(`getState`, `fill`, `openTool`, the legacy `openManager`, `copySecret`,
`deleteEntry`, `setLoginDetection`, and `reconnectLoginDetection`) that only
accept the extension's own popup sender. `openTool` provides four local
shortcuts: the PetalDesk main window, password manager, MFA authenticator, and a
new standalone note. Account cards expose fixed username, password, and MFA copy
actions; deletion starts from the card's right-click context menu and still
requires confirmation. There is no three-dot action menu. Username and password
copies are written by the desktop.
An MFA copy carries only the selected password entry, tab, and exact origin;
the desktop revalidates the association and writes the code directly to the
system clipboard, so the MFA ID and code never return to extension JavaScript.
Deletion carries a random request ID and resolves only after the desktop sends
`password.deleteResult`; timeout, tab closure, and disconnect reject it.

Password events use
`{ "type": "extension.event", "event": "...", "payload": { ... } }`.
The event names are `tabReady`, `fillConfirm`, `fillResult`,
`captureCandidate`, `capturePreferenceChanged`, `saveDecision`, `originActive`,
`fillRequest`, `openPasswordManager`, `openTool`, `copySecret`, `copyMfaCode`,
`deleteEntry`, `pageClosed`,
`secondFactorOffer`, `secondFactorConfirm`, `secondFactorResult`,
`cancelSecondFactor`, `templateRecordingReady`,
`templateRecordingProgress`, `templateRecordingResult`, and
`templateRecordingCancelled`.
`password.captureMatch` can return `new`, `update`, `same`, `select`,
`username-required`, or `locked`; a `select` or `new` decision with accounts
is completed by a bound `replace` save action, and `locked` dismisses the
candidate with an unlock notice. `password.saveResult` keeps a failed candidate
available until the user retries or explicitly closes/ignores the prompt, and
clears it after a confirmed success.

The two-phase fill protocol is mandatory: `password.offerFill` contains no
password; after the page produces `fillConfirm`, the host sends one
`password.provideCredentials` command. Fill offers carry `direct: true`, so
the content script confirms immediately and fills without showing a success
overlay; overlays remain reserved for errors, required confirmations, and
template recording. `password.offerFillDirect` skips
`password.open` by binding an existing tab and exact origin into a
ready session, then follows the same offer and confirmation steps. The
request is bound to one session, tab, document, and exact origin. Fill offers
prefer a secret-free frame capability snapshot (`hasUsername`/`hasPassword`)
so the background can target the known login frame directly. A broadcast is
used only as a fallback for frames created after the snapshot; its single
Promise response is never treated as the authoritative frame binding. A
frame participates only when it is the offer origin itself or an explicitly
declared login frame (currently `dl.reg.163.com` inside `mail.163.com`) and
contains login fields, and the sender metadata on `fillConfirm` binds that frame as
the sole `fillSecret` target. Login capture follows the same rule: the
background derives the live top-level origin from the sender's tab and keeps
the submitting frame's own `frameOrigin`. This supports Firefox 142-147,
where `Location.ancestorOrigins` is unavailable, while cross-site frames are
discarded.
Content scripts fill fields
and dispatch `input`/`change` events but never submit the form. A submitted
password form, a semantic login control (including anchor-based controls), or
an Enter action is reported as a high-confidence success immediately; the
save prompt does not wait for a post-submit success signal. Login candidates
that still contain a password stay in extension memory for at most 30 seconds
before a save/update prompt is established. Once the candidate is accepted by
the local desktop process, the extension clears its password and keeps only the
password-free prompt metadata needed to restore the prompt after a page
navigation or login-iframe replacement in the same tab. The desktop keeps the
pending candidate only in process memory until the user saves, updates, ignores,
or closes the prompt, or until the tab is really closed, login detection is
disabled, the vault is locked, or the local connection ends. Each tab has at
most one unresolved prompt. A username captured on the first page of a two-step
login can remain in memory for at most two minutes on the same tab and exact
origin. None of these values is written to extension storage.
`password.offerFill.userTemplate` is either `null` or a complete constrained
template object; legacy string template IDs are rejected instead of silently
falling back to generic field detection.

Linked TOTP filling starts with `password.armSecondFactor`, which binds a
five-minute journey to one flow, tab, login origin, and up to eight previously
confirmed exact HTTPS MFA origins. A content frame reports only candidate
count, digit length, and confidence; the background derives connection, tab,
origin, frame, and document identities from trusted browser metadata. One
high-confidence candidate may proceed automatically. Multiple or low-confidence
candidates require the page's one-click confirmation, and a first-use
cross-origin MFA page also requires confirmation of that exact HTTPS origin.
Each field challenge expires after 30 seconds and is single-use. Navigation
clears page field references without ending the journey, while tab closure,
disconnect, user cancellation, or successful filling ends it. The content
script accepts one 6/7/8-digit field or 6/7/8 one-character segments, clears
the code immediately after use, and never clicks, submits, or synthesizes
Enter. Recovery, SMS/email, CAPTCHA, security-key, payment, postal, coupon,
hidden, HTTP, and cross-origin iframe candidates are rejected.

## Passkey protocol

The extension also handles WebAuthn passkeys for top-level pages when the
desktop password vault is available. A MAIN-world script installed at
`document_start` wraps `navigator.credentials.create`/`get`, serializes the
WebAuthn options, and hands them to an isolated content script. The content
script shows a PetalDesk confirmation (and an account picker when several
passkeys match), then the background sends a `passkeyRequest` event over the
same Native Messaging secret pipe:

```json
{
  "type": "extension.event",
  "event": "passkeyRequest",
  "payload": {
    "requestId": "request-id",
    "kind": "create",
    "origin": "https://example.com",
    "tabId": 123,
    "frameId": 0,
    "documentId": "document-id",
    "options": { "rp": { "id": "example.com" }, "challenge": "..." },
    "passkeyId": "optional-account-id"
  }
}
```

The desktop validates that the relying-party ID is a registrable suffix of the
page origin, generates or signs the credential with a P-256 key stored in the
encrypted password vault, and replies with the `password.passkeyResult`
command. For login, the content script first sends `probe: true` so the
desktop can return the matching accounts without signing; the signature is
produced only after the user picks an account. The extension never stores passkey private keys or assertion results.
The hook falls back to the browser's native WebAuthn implementation for
conditional/silent mediation, direct/enterprise attestation, cross-platform
attachment, non-ES256 algorithms, subframes, disconnected state, or when no
matching credential exists. See `docs/passkeys.md` for the full design and the
Windows-native provider roadmap.

## Login-detection connection lifecycle

The saved preference, current page-listener state, desktop-vault availability,
and native connection state are tracked independently. An unexpected disconnect
never rewrites an enabled user preference or presents it as manually switched
off. Reconnection starts immediately and makes three fast attempts with delays
of 0 ms, 350 ms, and 900 ms; each attempt allows up to 2.5 seconds for the
browser password-channel handshake. The popup shows a manual reconnect button
only after all three attempts fail, while the background continues a low-rate
recovery attempt every 30 seconds. A manual reconnect restarts the fast cycle.
