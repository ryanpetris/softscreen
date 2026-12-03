# Softscreen v1 Protocol

This document specifies version 1 (`v=1`) of the Softscreen local-network
casting protocol used between Softscreen receivers, native/Android senders, and
the embedded browser sender.

## Overview

- **Direct local-network transport**: The receiver serves signaling and browser
  assets over HTTPS on the local network (TCP port `62374` by default, with an
  OS-assigned fallback if occupied). Signaling uses JSON over WebSocket on TLS
  (`wss://`).
- **Encrypted media**: Screen video (VP8) and optional playback audio (Opus)
  stream directly peer-to-peer over WebRTC (DTLS-SRTP/ICE) with no external
  relay or cloud servers.
- **Receiver identity and PIN security**: Each receiver generates a private
  local certificate authority (restricted to IP addresses) and ephemeral leaf
  certificates. Native senders verify the receiver CA and authenticate six-digit
  PINs using OPAQUE PAKE bound to the TLS session so the PIN is never sent in
  plaintext. Browser senders rely on the user-verified receiver CA over HTTPS.
- **Advisory discovery**: Local network discovery via DNS-SD
  (`_softscreen._tcp.local.`) is advisory only; signaling enforces all version,
  trust, and access rules.

## Contents

- [1. Transport, Routes, and Version Bootstrap](#1-transport-routes-and-version-bootstrap)
- [2. Framing, Schema Rules, Encodings, and Extensibility](#2-framing-schema-rules-encodings-and-extensibility)
- [3. Messages (v1) and Canonical Examples](#3-messages-v1-and-canonical-examples)
- [4. Session Flows, Admission, and Access Policy](#4-session-flows-admission-and-access-policy)
- [5. Transport Trust, Cryptography, and Test Vectors](#5-transport-trust-cryptography-and-test-vectors)
- [6. Capabilities and Advisory DNS-SD](#6-capabilities-and-advisory-dns-sd)
- [7. Media, SDP Validation, and ICE](#7-media-sdp-validation-and-ice)
- [8. Keepalive, Timers, Recovery, Authority, and Teardown](#8-keepalive-timers-recovery-authority-and-teardown)

## 1. Transport, Routes, and Version Bootstrap

The receiver binds one LAN IP on TCP port `62374` (OS-assigned fallback if
occupied) and serves HTTPS (`https://<authority>`, `<ipv4>:<port>` or
`[<ipv6>]:<port>`) with ALPN `http/1.1`. Plain HTTP requests on the same port
redirect to the receiver's HTTPS page. The receiver serves signaling and
browser assets only over HTTPS.

| Method and path | Purpose | Cache-Control |
| --- | --- | --- |
| `GET /session?v=<N>` | Browser signaling WebSocket | N/A (upgrade) |
| `GET /native-session?v=<N>` | Native and Android signaling WebSocket | N/A (upgrade) |
| `GET /` | Embedded browser HTML (`text/html; charset=utf-8`) | `no-cache` |
| `GET /assets/<file>` | Hashed browser assets (JS, CSS, font) | `public, max-age=31536000, immutable` |
| Other paths | HTTP `404` | N/A |

### Pre-Upgrade Checks

Header checks run before query checks and reject failures with HTTP `403`:

- Both signaling routes require exactly one `Host` header matching `<authority>`
  byte-for-byte.
- `/session` requires exactly one `Origin` header matching `https://<authority>`
  byte-for-byte; `/native-session` forbids `Origin`.

Query checks then require the raw query string to be exactly `v=<N>`, where
`<N>` is a canonical positive ASCII decimal integer in `1..=65535` (digits
`0`-`9` only; no leading zero, sign, percent-escape, extra/repeated keys, empty
query, or overflow). Invalid queries return HTTP `400` before upgrade.

### Bootstrap Invariants and Version Selection

Stable across protocol versions: (1) `/session` and `/native-session` routes,
(2) `?v=<N>` query grammar, and (3) first receiver WebSocket frame is either
`policy` with selected integer `version` or bootstrap `error` with
`code == "unsupported_version"`.

- Fresh connections offer the sender's highest version (`?v=1`). The receiver
  selects the highest supported version `<= offer` (`1` in this v1 receiver) and
  sends `policy` with `"version":1`.
- A future receiver with no supported overlap completes the upgrade, sends
  first-frame `error` with `code == "unsupported_version"`, and runs the
  terminal close handshake (Section 8).
- Follow-up sockets (native PIN verification, native `begin`, and both routes'
  `resume`) offer `?v=<selected>` and require `policy.version == selected`.
- Before sending credentials (`open`, `pake_start`, `pair`, `begin`, `resume`),
  senders validate unambiguous top-level `type` and integer `version` first,
  then the full v1 schema:
  - **Native**: on `policy`, requires a single `u16` `version` matching
    `version == 1 && version <= offered && (!pinned || version == offered)`
    before validating remaining fields (so unsupported versions with unfamiliar
    fields still classify as version mismatch). On first connect, PIN
    verification, and `begin`, a valid version mismatch, bootstrap
    `unsupported_version`, or HTTP `400` shows update guidance. An invalid
    first frame shows an invalid-message error. Both failures close without
    sending credentials. During redial either failure prompts Pair Again and
    keeps capture (Section 8).
  - **Browser**: accepts `policy` with a single `u16` `version == offered` (`1`)
    or bootstrap `unsupported_version` `error`. Version mismatch (even with
    unfamiliar `policy` fields) or `unsupported_version` closes without sending
    credentials and shows a reload hint; pre-policy transport errors, malformed
    `policy`, or other first frames close without sending credentials and show a
    generic connect hint without blaming version mismatch. Never auto-reloads.
- Senders never fall back or retry at another version after HTTP `400`/`403`,
  TLS, transport, version, auth, schema, or media failure.

## 2. Framing, Schema Rules, Encodings, and Extensibility

- **Framing**: one complete WebSocket UTF-8 text message per JSON object
  (`{...}`), capped at `131072` UTF-8 bytes (`128 KiB`) for frame and message
  size in both directions. Binary frames, over-limit messages, and invalid UTF-8
  fail senders with a protocol error and terminate receiver sockets with
  best-effort `generic` errors (`Expected a JSON text message.` for binary;
  `Invalid signaling message.` for over-limit/UTF-8). An oversized frame can
  be rejected from its header, leaving payload unread and preventing delivery
  of the reply and Close. Browser also rejects lone UTF-16 surrogates
  (`\uD800`-`\uDFFF`) in JSON keys or strings.
- **Strict JSON**: top-level object only; closed v1 `type` and field sets
  (including fieldless messages and `policy.receive_codecs`); absent optional
  fields (`pair.pin`, `policy.max_video_side_px`, `policy.challenge`,
  `offer.proof`, `answer.proof`) must be omitted (`null` rejected); `policy`
  valid only as first frame.
- **Duplicate keys and integers**: senders emit unique keys. Native peers reject
  duplicate keys anywhere (including Unicode escapes like `"t\u0079pe"` or
  `"versio\u006e"`); the browser sender rejects duplicate top-level `type` on
  every frame and duplicate top-level `version` on the first `policy` frame
  (including escapes). Integer fields (`policy.version`,
  `policy.max_video_side_px`, `ice.mline`) must be JSON unsigned integer
  literals (`0` or `[1-9][0-9]*`, no `.` or exponent).

### Field Encodings

| Token | Format and bounds |
| --- | --- |
| `digits6` | 6 ASCII digits (`^[0-9]{6}$`, leading zeros preserved). |
| `hex64` | 64 lowercase ASCII hex chars (`^[0-9a-f]{64}$`), 32 bytes. |
| `b64u` | Unpadded base64url (`A-Z`, `a-z`, `0-9`, `-`, `_`, no `=`), exact OPAQUE length: `pake_start` 96 B (128 chars), `pake_response` 320 B (427 chars), `pake_finish` 64 B (86 chars). |
| `sdp` | Valid UTF-8 string (no lone surrogates; SDP rules in Section 7). |
| `u16` | Unsigned integer literal `1..=65535` (`policy.version`). |
| `u32+` | Unsigned integer literal `1..=4294967295` (`policy.max_video_side_px`). |
| `u32` | Unsigned integer literal `0..=4294967295` at schema layer (`ice.mline`). |
| `codec_id` | Lowercase ASCII `^[a-z0-9][a-z0-9._-]*$`, unique within its array. |
| `nonblank` | Non-empty string with at least one character outside Unicode `White_Space` and `U+FEFF` (`error.message`). |

### Extensible Value Sets

Unrecognized valid strings in these three sets remain schema-valid:

1. **`error.code`**:
   - `generic`: displays receiver `error.message`. See Section 8 for the v1
     `pair-again` recovery-timeout special case matching decoded
     `code == "generic"` and exact decoded
     `message == "Lost the connection to the sender."` (no separate error code).
   - `incompatible_format`: terminal; senders show local format copy and release
     capture.
   - `invalid_admission`: native `begin` only (not used on `/session`); native
     keeps capture and prompts re-pairing (local copy if formatted directly).
   - `unsupported_version`: local update guidance (native) or reload hint
     (browser).
   - Unknown string: generic terminal failure with local fallback copy, hiding
     receiver text and parser diagnostics.
2. **`busy.reason`**: `active_session` (`request`, `begin`),
   `request_queue_full` (`request`, `begin`, `resume` when the queue is full and
   open), `admission_table_full` (`open`, `pake_finish`). Unknown string behaves
   like ordinary `busy` (refuses pairing/initial cast; retries on `resume`
   within recovery deadline).
3. **`policy.receive_codecs` IDs**: `"vp8"` (`video`), `"opus"` (`audio`).
   Unrecognized valid `codec_id` strings are ignored; SDP is authoritative.

## 3. Messages (v1) and Canonical Examples

Optional keys marked `?` must be omitted when absent.

| `type` | Direction | Route and legal phase | Exact JSON shape |
| --- | --- | --- | --- |
| `policy` | Receiver -> Sender | First frame on both routes (`challenge` required on `/session`, forbidden on `/native-session`) | `{"type":"policy","version":1,"require_pin":bool,"receive_codecs":{"video":[codec_id],"audio":[codec_id]},"max_video_side_px":u32+?,"challenge":hex64?}` |
| `open` | Native -> Receiver | First client frame on `/native-session` when pairing without PIN | `{"type":"open"}` |
| `pake_start` | Native -> Receiver | First client frame on `/native-session` to start PIN PAKE | `{"type":"pake_start","message":b64u}` |
| `pake_response` | Receiver -> Native | Reply to `pake_start` on `/native-session` | `{"type":"pake_response","message":b64u}` |
| `pake_finish` | Native -> Receiver | Reply to `pake_response` on `/native-session` | `{"type":"pake_finish","message":b64u}` |
| `admitted` | Receiver -> Native | Reply to `open` or `pake_finish` on `/native-session`; socket stays open as lease | `{"type":"admitted","admission":hex64}` |
| `begin` | Native -> Receiver | First client frame on fresh `/native-session` socket to start cast | `{"type":"begin","admission":hex64}` |
| `pair` | Browser -> Receiver | Pairing on `/session` before `paired`; retried on same socket after `pin_required`/`wrong_pin` | `{"type":"pair","pin":digits6?}` |
| `paired` | Receiver -> Browser | Pairing complete on `/session` | `{"type":"paired","require_pin":bool}` |
| `request` | Browser -> Receiver | Initial cast request after `paired` on `/session`; always carries initial SDP offer | `{"type":"request","sdp":sdp}` |
| `granted` | Receiver -> Sender | Cast granted after `request` (`/session`) or `begin` (`/native-session`) | `{"type":"granted","resume_key":hex64}` |
| `resume` | Sender -> Receiver | First client frame on fresh socket on either route to reattach cast | `{"type":"resume","proof":hex64}` |
| `resumed` | Receiver -> Sender | Reattach accepted on either route | `{"type":"resumed","proof":hex64}` |
| `offer` | Sender -> Receiver | Native after `granted`/`resumed` (`proof` forbidden); browser only after `resumed` (`proof` required) | `{"type":"offer","sdp":sdp,"proof":hex64?}` |
| `answer` | Receiver -> Sender | Initial answer on either route or native reattach (`proof` omitted); browser post-`resumed` (`proof` present) | `{"type":"answer","sdp":sdp,"proof":hex64?}` |
| `ice` | Both directions | Active signaling after `granted` or reattach `offer`/`answer`; empty `candidate` is end-of-candidates | `{"type":"ice","mline":u32,"candidate":str}` |
| `stop` | Sender -> Receiver | Teardown (browser after `request` sent or on in-flight `resume`; native after `begin`/grant or on in-flight `resume`) | `{"type":"stop"}` |
| `stopped` | Receiver -> Sender | Terminal cast end on both routes | `{"type":"stopped"}` |
| `wrong_pin` | Receiver -> Sender | Wrong PIN (non-terminal on `/session`, terminal on `/native-session`) | `{"type":"wrong_pin"}` |
| `pin_required` | Receiver -> Sender | PIN required (non-terminal on `/session`, terminal on `/native-session`) | `{"type":"pin_required"}` |
| `access_changed` | Receiver -> Sender | Terminal stale access revision before playback on both routes | `{"type":"access_changed"}` |
| `busy` | Receiver -> Sender | Terminal capacity refusal on `open`, `pake_finish`, `request`, `begin`, or `resume` | `{"type":"busy","reason":str}` |
| `error` | Receiver -> Sender | Terminal failure (`unsupported_version` may be first frame in place of `policy`) | `{"type":"error","code":str,"message":nonblank}` |

### Canonical Message Examples

- **Accepted bootstrap error** (`Receiver -> Sender`, both routes, first frame):

```json
{"type":"error","code":"unsupported_version","message":"Use v2."}
```

- **Accepted browser policy** (`Receiver -> Sender`, `/session`, first frame;
  note that `challenge` is valid only on `/session` and rejected on
  `/native-session`):

```json
{"type":"policy","version":1,"require_pin":false,"receive_codecs":{"video":["av1","vp8"],"audio":[]},"max_video_side_px":4294967295,"challenge":"abababababababababababababababababababababababababababababababab"}
```

- **Invalid receiver frames** (`Receiver -> Sender`, both routes, any frame;
  rejected by all senders):

```json
{"type":"stopped","extra":true}
{"type":"answer","sdp":"","proof":null}
{"type":"ice","mline":0.0,"candidate":""}
```

- **Invalid first policy with escaped duplicate `version`** (`Receiver ->
  Sender`, both routes, first frame; rejected without sending credentials):

```json
{"type":"policy","version":2,"versio\u006e":2,"require_pin":false,"receive_codecs":{"video":[],"audio":[]},"challenge":"abababababababababababababababababababababababababababababababab"}
```

- **Invalid client frame** (`Browser -> Receiver`, `/session`, pairing;
  rejected by receiver):

```json
{"type":"pair","pin":null}
```

## 4. Session Flows, Admission, and Access Policy

### Route Sequences

```text
Browser (/session?v=1):
  Initial: <- policy(challenge) -> pair[pin] (retry on pin_required/wrong_pin)
           <- paired -> request(sdp) <- granted(resume_key) <- answer <-> ice
  Resume:  <- policy(challenge) -> resume(0x00) <- resumed(0x01)
           -> offer(sdp, 0x02) <- answer(sdp, 0x03) <-> ice

Native and Android (/native-session?v=1):
  Open:    <- policy -> open <- admitted(admission) [socket held as lease]
  PIN:     <- policy [close]; new socket -> <- policy -> pake_start
           <- pake_response -> pake_finish <- admitted(admission) [lease]
  Cast:    new socket -> <- policy -> begin(admission) <- granted(resume_key)
           -> offer(sdp) <- answer(sdp) <-> ice
  Resume:  new socket -> <- policy -> resume(0x00) <- resumed(0x01)
           -> offer(sdp) <- answer(sdp) <-> ice
```

### Access Policy Revisions and PIN Pacing

Monotonic `revision` increments when `require_pin` or the PIN digits change
(`max_video_side_px` updates do not change `revision`).

- **No bound revision while waiting to pair**: unpaired sockets waiting for
  `pair`, `open`, or `pake_start` (including browser retries after `wrong_pin`
  or `pin_required`) are not bound to the initial `policy` revision; the next
  attempt evaluates live policy.
- **Pre-playback binding**: binding starts at native PAKE start, browser
  `paired`, or admission issuance, and holds across queued requests and active
  casts until WebRTC reaches `Connected` (playback enabled). A revision change
  before `Connected` sends `access_changed` (or closes an admission lease).
  After `Connected`, later PIN changes do not interrupt the cast or recovery.
- **PIN pacing**: `pake_start`, and browser `pair` with `pin` when PIN is
  required, serialize per canonical peer IP at a 2 s interval. A signaling
  message, framing or schema error, or closed connection interrupts pacing
  with terminal `generic` error `PIN verification was interrupted.`. Ping and
  Pong follow the keepalive rules in Section 8.

### Browser Flow (`/session`)

- Sending any `pair` disables `resume` on that socket; `paired` reflects live
  `require_pin`.
- Browser creates one `RTCPeerConnection` (`iceServers: []`,
  `bundlePolicy: "max-bundle"`, `sendonly` VP8 + optional Opus), runs
  `createOffer`/`setLocalDescription` while holding outbound ICE, and sends
  `request` with that SDP (no empty `request`, no initial standalone `offer`).
- Receiver validates `request` in strict order:
  1. Schema (`generic` error).
  2. `revision` at enqueue and again at admission after retiring any stale
     unestablished incumbent (`access_changed`).
  3. Request queue cap (`busy` `request_queue_full`) and active slot (`busy`
     `active_session`) before peeking queued frames or parsing SDP (so busy
     never shows an incompatible-cast notice).
  4. Non-blocking check for queued input: EOF or Close aborts silently,
     `stop` replies `stopped`, and another valid signaling message replies
     `generic` `Unexpected signaling message before the grant.`. Malformed
     messages get their framing or schema error. The slot stays free.
  5. Receiver media init availability (`generic` error if failed).
  6. Structural SDP checks (`generic` error), then codec compatibility
     (`incompatible_format` + passive receiver notice, slot stays free).
  7. Generate `resume_key`, claim slot, write `granted` (releasing slot if write
     fails), enter `Connecting`, and start media from the parsed offer, queueing
     `answer` (no `proof`) and local `ice` behind `granted`.

### Native and Android Flow (`/native-session`)

- **Pairing and admission lease**: on `open` or verified `pake_finish`, receiver
  inserts a single-use 32-byte token (indexed by `SHA-256(token)`, table cap in
  Section 8 -> `busy` `admission_table_full`), sends `admitted`, and holds the
  issuing socket open as the lease. Leases have no fixed TTL and bind to
  `(issuer, native=true, version, revision)`. A lease ends and drops its token
  on: matching `begin` redemption (receiver closes issuing socket), `revision`
  change (receiver closes issuing socket), silent peer close, keepalive
  failure (Section 8), or listener shutdown. An inbound signaling message on
  the lease ends it with the terminal `generic` error
  `Begin the cast on a fresh signaling connection.`. Invalid messages end the
  lease with their framing or schema error. Ping and Pong follow the keepalive
  rules in Section 8.
- **Redemption (`begin`)** on a fresh socket verifying pinned `issuer` and exact
  `policy.version`:
  - Malformed `admission` hex -> `generic` error.
  - Missing, expired, replayed, or wrong-peer (`issuer`, route, or `version`) ->
    `invalid_admission` without consuming another peer's lease or distinguishing
    causes.
  - Live matching lease with stale `revision` -> `access_changed` (after access
    change closes/drops the lease, later `begin` returns `invalid_admission`;
    both keep native capture and prompt re-pairing).
  - Valid match atomically consumes the token and closes the issuing socket
    before queue/slot checks (so a following `busy` still spends the token).
  - After revision, slot, pre-grant peek, and media init checks pass, receiver
    generates `resume_key`, claims the slot and starts the 30 s initial offer
    timeout **before** writing `granted` (releasing the slot if write fails).
- **Media**: native builds an SDP offer (`max-bundle`, `sendonly` VP8 + optional
  Opus with explicit SSRCs), sends standalone `offer` (no `proof`), receives
  `answer` (no `proof`), and exchanges `ice`.

## 5. Transport Trust, Cryptography, and Test Vectors

### TLS Identity, Exporter, and Version Encoding

- **Receiver CA**: persisted self-signed X.509 CA (`CN=Softscreen receiver CA`,
  `BasicConstraints(CA=true, pathlen=0)`, `KeyUsage=keyCertSign`,
  `ExtendedKeyUsage=serverAuth`, critical `NameConstraints` excluding all DNS
  names: `excludedSubtrees=[dNSName("")]`, DER `30 06 a1 04 30 02 82 00`,
  3650-day validity; rotated at `<= 90` days remaining or if unconstrained).
- **Receiver leaf**: ephemeral per-IP cert (`CN=Softscreen`,
  `SAN=IP:<listener_ip>`, `KeyUsage=digitalSignature`,
  `ExtendedKeyUsage=serverAuth`, `AuthorityKeyIdentifier`, 90-day validity,
  renewed 7 days before expiry).
- **Verification**: receiver serves `[leaf, issuer_ca]` over TLS 1.2/1.3.
  Browsers use standard WebPKI against the imported CA PEM (matched by 64-hex
  SHA-256 DER fingerprint; see
  [usage.md](usage.md#2-verify-and-trust-the-certificate-in-chrome-or-brave)).
  Native enforces TLS 1.3 only, requires `[leaf, ca]`, checks `ca` (self-signed,
  valid, `CA=true`, `keyCertSign`, `serverAuth`, valid self-signature),
  validates `leaf` against `ca` via WebPKI for `serverAuth` and the requested
  IP, and pins `issuer` = raw DER `SubjectPublicKeyInfo` of `ca`
  (`IdentityChanged` on mismatch).
- **TLS exporter** (RFC 5705 / RFC 8446, native PAKE and resume): 32 bytes,
  label `EXPORTER-Softscreen-Pairing-v1` (30 ASCII bytes, fixed domain label
  independent of protocol version), context = `issuer` SPKI DER.
- **Version encoding**: unsigned 16-bit big-endian (`version_be16`, 2 bytes;
  v1 = `0x00 0x01`).

### Native PIN PAKE (OPAQUE)

- Suite: `opaque-ke` `5.0.0-pre.0`, `OprfCs = Ristretto255`,
  `KeyExchange = TripleDh<Ristretto255, SHA-512>`, `Ksf = Identity`.
- Password: exact 6 ASCII PIN digit bytes (`^[0-9]{6}$`).
- Client and server OPAQUE identities: unset (`None`) in registration and login.
- Credential identifier (22 ASCII bytes): `Softscreen room PIN v1` (fixed domain
  label, independent of protocol version).
- Login `context` (34 bytes): `version_be16 || tls_exporter`, passed to **both**
  server login steps (login start and login finish) and client login finish.
  Receiver caches one verifier per access `revision`.

### Resume and Reattach SDP Proofs (HMAC-SHA256)

32-byte `HMAC-SHA256` keyed by 32-byte `resume_key` from `granted`, encoded as
`hex64`:

```text
input = version_be16 (2 B) || binding_context (32 B) || direction (1 B) || sdp_utf8 (0 or N B)
```

- `binding_context`: 32-byte TLS exporter (`/native-session`) or decoded
  `policy.challenge` (`/session`).
- `direction` and `sdp_utf8`: `0x00` = `resume.proof` (empty SDP, 35 B),
  `0x01` = `resumed.proof` (empty SDP, 35 B), `0x02` = browser reattach
  `offer.proof`, `0x03` = receiver reattach `answer.proof`. For `0x02`/`0x03`,
  `sdp_utf8` is the exact UTF-8 bytes of JSON-decoded `sdp` with original line
  endings intact.

### Proof Test Vectors

Shared inputs: `version = 1` (`0001`),
`resume_key` (bytes `32..=63`) =
`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f`,
`binding_context` (bytes `0..=31`) =
`000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f`, and `sdp`
(for `0x02`, `0x03`) = `"v=0\r\n"` (`76 3d 30 0d 0a`).

| Direction | Message | `sdp` | Expected `proof` (`hex64`, `version = 1`) |
| --- | --- | --- | --- |
| `0x00` | `resume` | `""` | `f22f932334792ad478ae5db7ac3f3680d347173507e29c878d61cf9fd47bde69` |
| `0x01` | `resumed` | `""` | `7d1fac83f4b3bb68968075e699b9fc60b9a62c10ce1ed2769c0c7f1810779753` |
| `0x02` | `offer` | `"v=0\r\n"` | `5c2e2b8e10d3f8677e0803e67b21d8bd600b6dee77885779d4ea964b562303f6` |
| `0x03` | `answer` | `"v=0\r\n"` | `3b57c74dcf2241557ad7a8b7b0b10e7a3f2b9d085fff4e43367b7492b1cbe8c1` |

Negative verification cases using the positive tags above:

- **Wrong version (`version = 2`, bytes `0002`)**: verifying each `version = 1`
  tag (`0x00`..`0x03`) under `version = 2` must fail (and a `version = 2` tag
  must fail `version = 1` verification).
- **Changed SDP line endings (`"v=0\n"`, `76 3d 30 0a`)**: verifying the `0x02`
  and `0x03` `"v=0\r\n"` tags against `"v=0\n"` must fail (and a `"v=0\n"` tag
  must fail `"v=0\r\n"` verification).

## 6. Capabilities and Advisory DNS-SD

- **`policy.receive_codecs`**: unordered unique `codec_id` arrays; emits
  `{"video":["vp8"],"audio":["opus"]}` when media init succeeded, or empty
  arrays on init failure (cast attempts fail with terminal `generic` init
  error). Unrecognized valid IDs are ignored; SDP is authoritative.
- **`policy.max_video_side_px`**: optional positive `u32` snapshot of the active
  graphics device's `max_texture_dimension_2d` (the longest video side the
  receiver can display, matching decoded-frame `max(width, height)`
  enforcement). The receiver omits the limit when the graphics device has not
  reported it. The bundled browser and native senders fit oversized shares
  within the latest limit and keep their proportions. Smaller shares stay at
  capture resolution unless reduced for other reasons. Chromium cannot transmit
  a 1-by-1 VP8 frame, so the browser sender reports an incompatible size for a
  one-pixel limit. The native sender accepts it.
- **Advisory DNS-SD**: receiver advertises `_softscreen._tcp.local.` on its
  listener interface and port (instance name stripped of control/bidi chars,
  trimmed, `<= 63` UTF-8 bytes, defaulting to `Softscreen`) with TXT keys
  `pin=0`/`pin=1` and `v=1` (highest supported version in canonical positive
  decimal grammar) on every registration and PIN update. Both keys are advisory:
  missing, malformed, or stale `v` never hides receivers or alters WebSocket
  `?v=` negotiation. Publishing omits unusable addresses (loopback, unspecified,
  multicast, broadcast, IPv4-mapped IPv6, IPv6 link-local); browsing skips
  unusable endpoints, and on Linux IPv4-mapped IPv6 addresses are canonicalized
  to IPv4 before that check.

## 7. Media, SDP Validation, and ICE

### Receiver SDP Offer Validation

Incoming offers (browser `request` and standalone `offer`) run two stages:

1. **Structural and transport checks** (failure -> terminal `generic`
   `The sender provided an invalid media offer.`):
   - Lines match `<a-z>=<value>`, no `\0` or embedded `\r`; value length after
     `a=` is `<= 8192` UTF-8 bytes for `a=candidate:` (including `candidate:`)
     and `< 8192` UTF-8 bytes after `<k>=` for all other lines.
   - At least one `t=<digits> <digits>` line before the first `m=` line; valid
     GStreamer SDP parse; at most one session-level `a=ice-ufrag` and
     `a=ice-pwd`.
   - `v=0`, non-empty `o=` address, present `s=`, no non-empty `k=`, 1-2 `m=`
     sections (`video` required once, `audio` optional once).
   - Any `ice-ufrag` is `4..=256` bytes `[A-Za-z0-9+/]`, `ice-pwd` is `22..=256`
     bytes `[A-Za-z0-9+/]`, `setup` is `actpass`/`active`/`passive`.
   - `a=mid` unique per section and across sections; any `a=group:BUNDLE ...`
     must be the first `a=group`, every media section must have a valid SDP
     token `mid`, and BUNDLE tags must be single-space-separated with no empty,
     unknown, or duplicate mids.
   - Each media section has: `UDP/TLS/RTP/SAVPF`; one valueless media-level
     `sendonly` or `sendrecv`; `a=bundle-only` iff `port == 0` with non-zero
     BUNDLE transport port; complete media-level or session-level ICE pair;
     valid effective `setup` and `fingerprint` (`sha-1` 20 B, `sha-224` 28,
     `sha-256` 32, `sha-384` 48, `sha-512` 64 as colon-separated ASCII hex
     pairs); and at least one format where **every** listed payload type is a
     unique integer in `0..=127` with `clock-rate > 0` and a non-empty
     `encoding-name` (`a=rtpmap`) for dynamic types `96..=127`.
2. **Codec compatibility** (only after Stage 1 passes for all sections; failure
   -> terminal `incompatible_format` + passive `Incompatible Cast` notice, slot
   stays free, sender releases capture):
   - Each offered media section must include **at least one** supported format:
     `VP8` at `90000` Hz (video) and `OPUS` at `48000` Hz (optional audio),
     case-insensitive, first matching listed payload selected. Receiver rewrites
     answer audio `a=fmtp` to include `stereo=1` preserving other parameters.

### Sender Answer Validation and ICE

- **Answers**: both senders reject premature or duplicate `answer` per peer.
  Browser forbids `answer.proof` on initial cast and requires valid `0x03` proof
  on reattach before `setRemoteDescription` (invalid/missing proof sends `stop`
  and enters `pair-again` keeping capture), rejecting `\0` or `a=candidate:`
  values `> 8192` UTF-8 bytes after `a=`. Native forbids `answer.proof`, applies
  the same SDP line/`\0`/`8192`-byte checks plus `medias_len == offer_media_lines`,
  and enforces the 10 s WebRTC op timeout.
- **ICE candidates**: all peers enforce `mline < media_lines`, candidate length
  `<= 8192` UTF-8 bytes (including `candidate:` when present, `0` for `""`), and
  no `\0`.
- **End-of-candidates** (`ice` with `candidate: ""`): senders emit at most one
  per peer and ignore later gathering events on that peer. Native emits
  `mline: 0` on gathering `Complete`. Browser preserves `candidate.sdpMLineIndex`
  (defaulting to `0` if absent) on an empty-candidate event
  (`candidate.candidate === ""`), and uses `mline: 0` on a null candidate or
  `iceGatheringState === "complete"`.
- **Receiver BUNDLE and `.local` deferral**: receiver maps `ice.mline` to its
  negotiated BUNDLE transport index. If any remote candidate (offer or trickled)
  uses a `.local` host address, receiver defers forwarding `""` until WebRTC
  reaches `Connected` and ignores interim ICE-only `Failed` states before the
  setup/recovery deadline.
- **Ordered ICE queues (256-entry cap, Section 8)**:
  - **Receiver**: inbound queue overflows with `generic` error; ICE ignored in
    `Recovering`, fails with `ICE requires an accepted offer.` in
    `AwaitingOffer`.
  - **Native**: early inbound queue before `set-remote-description` overflows
    with protocol error; outbound sends only after `offer` and stops after `""`.
  - **Browser**: separate per-peer outbound and inbound queues, each capped at
    256 **including** `""` (overflow aborts with `stop`). Outbound holds until
    `granted` or signed reattach `offer` (after verified `resumed`); inbound
    rejects pre-grant/pre-offer candidates and holds until `answer` (with proof
    on reattach) and `setRemoteDescription` complete. Closing or replacing a
    peer clears both queues and drops stale callbacks.

### Video Color

The bundled native sender converts video to limited-range BT.601 before VP8
encoding. The receiver uses known color coefficients when supplied and defaults
to BT.601 otherwise. Playback continues with missing or unrecognized tags.

## 8. Keepalive, Timers, Recovery, Authority, and Teardown

### Timers and Limits

| Parameter | Value | Scope |
| --- | --- | --- |
| Complete signaling message cap | `131072` UTF-8 bytes (`128 KiB`) | Both directions, frame and message |
| ICE candidate cap | `8192` UTF-8 bytes | `ice.candidate` and SDP `a=candidate:` (including `candidate:`) |
| ICE queue cap | `256` ordered entries | Receiver inbound; native early inbound; browser outbound and inbound separately (including `""`) |
| Admission table cap | `256` live leases | Native `/native-session` |
| Incoming request queue cap | `8` pending items | Receiver listener channel (`request`, `begin`, `resume`) |
| TLS accept / native connect / WebRTC op | `10 s` each | Receiver TLS accept; native resolve+TLS+WS+`policy`; native `create-offer`/`set-*-description` |
| Per-IP PIN pacing interval | `2 s` | Receiver PIN check pacing |
| Native `pake_finish` timeout | `30 s` | Receiver wait after `pake_response` |
| Receiver Ping interval | `15 s` | From socket creation or last empty Pong (independent of app traffic) |
| Receiver empty-Pong deadline | `45 s` | After empty Ping |
| Receiver normal write / native write, Pong flush, close | `2 s` | Per operation |
| Native read timeout | `65 s` | Native sender wait for the next complete WebSocket message or control frame |
| Offer timeout | `30 s` | Native initial `AwaitingOffer` (starts at slot claim before `granted`; reattach uses remaining recovery deadline) |
| Connection timeout | `30 s` | From browser `granted` write or start of native `offer` processing until WebRTC `Connected` (reattach uses remaining recovery deadline) |
| Recovery deadline | `30 s` | Endpoint-local window from first loss until WebRTC `Connected` |
| Redial retry delay | `500 ms` (native), `1000 ms` (browser) | After a failed redial or `busy` resume; browser also delays after loss on a reattached socket |
| Terminal close handshake budget | `2 s` total | Best-effort final text + Close `1000` (empty reason) + drain |

### Keepalive

The receiver's 15 s Ping timer starts at socket creation and resets only when an
**empty** WebSocket Pong arrives while awaiting Pong; application text frames,
Pings, and non-empty Pongs do not reset it. When it fires during a read, the
receiver writes an empty Ping and arms the 45 s empty-Pong deadline; Ping write
failure or deadline expiry treats the socket as closed (ending an admission
lease or entering cast recovery).

### Recovery Deadlines, Redial, and Socket Authority

- **Endpoint-local deadlines**: receiver and sender track independent 30 s
  recovery deadlines from first signaling/WebRTC loss (receiver clamps to any
  earlier setup deadline). Repeated losses, `busy` resume replies, and reattach
  handshakes never extend it; only WebRTC `Connected` clears it.
- **Receiver authority and timeout delivery**: receiver may accept a verified
  `resume` even while the incumbent cast socket and media remain healthy,
  detaching the incumbent and starting/clamping the recovery deadline only after
  `(issuer, route, version)`, the `0x00` proof, and the deadline all verify
  (after retiring any stale unestablished incumbent). Rejected or `busy`
  candidates receive their terminal reply (`generic`
  `The previous cast cannot be resumed.` or `busy` `request_queue_full`) on the
  candidate socket only without touching the incumbent. Unauthenticated `stop`
  never stops an incumbent; bare close of a lease, superseded socket, or
  listener rebind does not stop unrelated casts. On recovery timeout, receiver
  frees the slot and sends `error` (`code: "generic"`, exact
  `message: "Lost the connection to the sender."`) **only if it still holds a
  socket** (otherwise it frees the slot silently).
- **Sender redial and expiry**:
  - Redial usually starts immediately. The delay in the table above also
    applies to the browser after loss on a reattached socket. Retries use the
    same 30 s deadline.
  - On sender-local expiry: **native ends the cast and releases capture**;
    **browser sends best-effort `stop` if `resume` was sent or the active socket
    is the original request socket, then enters `pair-again` keeping capture**.
  - On redial protocol/bootstrap failure or rejected `resume`: **native enters
    `SessionLost` with Pair Again keeping capture** (version update copy applies
    only on first connect, PIN verification, and `begin`); **browser enters
    `pair-again` keeping capture** (reload hint on version
    mismatch/`unsupported_version`, connect hint on malformed first frame, or
    verification failure post-policy).
- **Sender authority and local `stop`**: the original cast socket stays
  authoritative for terminal replies (`stopped`, `error`, `access_changed`)
  until a candidate's `resumed` proof (`0x01`) verifies (including while async
  verification is pending or after candidate rejection); `answer`/`ice` on the
  old socket are ignored during recovery. On local stop/abort, both browser and
  native send best-effort `stop` on the original cast socket (browser once
  `request` was sent, including while `granted` is in flight) and on any
  in-flight `resume` candidate socket (browser once `resume` was sent; native
  while `resume` send or reply is pending). Choosing Pair Again also sends a
  best-effort `stop` on the original socket before closing it.
- **`pair-again` recovery-timeout special case (v1)**: while already in
  `pair-again`, receiving an `error` on the still-open original cast socket
  whose **decoded** `code == "generic"` and exact decoded
  `message == "Lost the connection to the sender."` (independent of JSON key
  order or whitespace) closes that old socket and keeps capture in `pair-again`
  (pinned v1 behavior, no new error code). `access_changed` on that old socket
  closes it, updates the re-pair reason, and keeps capture; `stopped` or any
  other `error` ends the cast and releases capture. Before `pair-again` (while
  reconnecting), `stopped` or any `error` on the original socket ends capture.

### Terminal Close Handshake

Every terminal receiver reply (`stopped`, `access_changed`, `busy`, `error`, and
native `wrong_pin`/`pin_required`) runs a best-effort close exchange under one
2 s total timeout:

1. Cast teardown drops the slot and media first. The receiver loop detaches
   close exchanges for both teardown and request rejections so it can accept
   the next cast immediately. Pairing replies run the exchange in their own
   connection task.
2. Write the final JSON text frame; if writing fails (or exceeds 128 KiB), skip
   Close and drain.
3. Write WebSocket Close with code `1000` and empty reason `""`; if writing
   Close fails, skip drain.
4. Drain inbound frames until peer Close, read error, or EOF arrives (or the
   shared 2 s timeout expires).

Senders process terminal frames on the authoritative socket even if Close
follows immediately or async proof verification is in flight.
