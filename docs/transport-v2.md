# TodeX transport v2

Status: normative. Implemented by `TodeX_backend` (`src/transport_crypto/`,
`src/server/ws/`, `src/server/sealed.rs`), `TodeX_protocol` (TypeScript,
`secureChannel.ts` / `secureTransport.ts`, used by desktop and web) and
`Todex_mobile` (Swift). All three pass the shared vectors in
`tests/fixtures/transport-v2.json` (a verbatim copy of the file
`TodeX_protocol/scripts/generate-transport-v2-vectors.cjs` generates; do not
edit it by hand).

Transport v2 replaces the `todex.crypto.v1` WebSocket frames and adds
encryption for REST.

## Goals

- REST and WebSocket share one key schedule and one AEAD construction.
- Every session key in the server-to-client direction mixes in fresh server
  randomness, so replaying a WebSocket handshake or a tunnel request never
  reproduces a response key or nonce, even across daemon restarts. REST has
  no round trip for a server nonce, so the server sends its randomness in
  front of the response instead (sealed revision 2, see "Key schedule").
- Non-loopback peers can only talk to the API through v2. Loopback peers may
  still use plaintext.
- Encryption is invisible to business code: handlers and UI see plain
  requests, responses and JSON messages.
- Historical E2E encryption is unaffected: transport never sees history keys.

## Primitives

- AEAD: XChaCha20-Poly1305 (24-byte nonce, 16-byte tag).
- KDF: HKDF-SHA256. Hash: SHA-256.
- Key agreement, unchanged from v1 and chosen by the server's
  `pairing_encryption` (`x25519` or `ml-kem-768`):
  - `x25519`: the client makes a fresh ephemeral key pair per handshake.
    `shared = X25519(client_secret, server_static_public)`; reject an all-zero
    result. `client_material = client_public` (32 bytes).
  - `ml-kem-768`: `(ciphertext, shared) = Encapsulate(server_static_public)`.
    `client_material = ciphertext` (1088 bytes).
- `server_static_public` is the public key pinned at pairing (the same bytes
  as the v1 pairing public key for that protocol).
- base64url without padding for every value in a header, query string or
  JSON field.
- `LP(x) = u32_be(len(x)) || x`. `u64_be(n)` is an 8-byte big-endian integer.
- Every key, shared secret and transcript is zeroized when dropped.

## Key schedule (shared by WebSocket and REST)

```
th   = SHA256(LP(label) || LP(protocol) || LP(device_id) ||
              LP(server_static_public) || LP(client_material) ||
              LP(client_nonce) || LP(server_nonce))
prk  = HKDF-Extract(salt = th, ikm = shared)
k_up   = HKDF-Expand(prk, label || "/up",   32)   // client -> server
k_down = HKDF-Expand(prk, label || "/down", 32)   // server -> client (WebSocket)
k_down = HKDF-Expand(prk, "todex.transport.v2/rest/down" || response_nonce, 32)
                                                  // server -> client (REST, sealed revision 2)
```

- `protocol` is the ASCII protocol id (`x25519` | `ml-kem-768`).
- WebSocket: `label = "todex.transport.v2/ws"`, `device_id` = the device id in
  the signed upgrade credential (empty string when auth is disabled),
  `client_nonce` = 32 random bytes from the client, `server_nonce` = 32 random
  bytes from the server.
- REST: `label = "todex.transport.v2/rest"`, `device_id` = empty string (the
  inner request carries its own signature), `client_nonce` = 32 random bytes
  per request, `server_nonce` = empty (zero-length). `response_nonce` is 32
  bytes from the server's CSPRNG, generated for every tunnel response
  (sealed inner errors included) and sent in front of the response records.
  The upstream direction can be replayed: a captured tunnel request opens to
  the same `k_up`. But every response is sealed under a `k_down` that only
  that response's fresh nonce selects, so a replay never reproduces a
  response key or record nonce. The replayed inner request itself is
  refused by the device-auth signature's single-use nonce (and its
  timestamp window); requests to unsigned public routes (`/health`,
  `/v2/version`, `/v2/transport-policy`, `/v2/device-pairing/*`) may run
  again, exactly as if sent directly. A client keeps `prk` only until it has
  read the first 32 response bytes, derives `k_down` and wipes `prk`.

## Sealed records

A message or stream is a sequence of records. Record `i` (starting at 0 per
direction and per key) is:

```
nonce_i = 16 zero bytes || u64_be(i)
aad_i   = th || direction || final
```

- `direction` is one byte: `0x02` up (client → server), `0x01` down.
- `final` is one byte: `0x01` for the last record of a REST stream, `0x00`
  otherwise. WebSocket frames always use `0x00`.
- Receivers require `i` to equal the next expected counter exactly; any
  mismatch, authentication failure, or exhausted counter is fatal for the
  connection/request.

## WebSocket

1. The client opens `/v2/ws` with the usual signed query plus
   `tv=2`, `enc=<protocol>`, `client_nonce=<b64url 32B>` and either
   `client_key=<b64url>` (x25519) or `ciphertext=<b64url>` (ml-kem-768).
2. After the upgrade the server sends exactly one **text** message:
   `{"type":"todex.transport.hello","version":2,"serverNonce":"<b64url 32B>"}`.
   The client must not send anything before it arrives.
3. Every later message in both directions is a **binary** message:
   `u64_be(i) || ciphertext`, where `ciphertext = AEAD(k, nonce_i, aad_i,
   utf8(json_message))`. The JSON messages are exactly the v1 plaintext
   protocol messages.
4. On any crypto failure the receiver closes with code `4400` and reason
   `transport crypto failure`. No internal detail is sent.
5. A text message after the hello, an unexpected `tv`, or a v1 `enc=` upgrade
   without `tv=2` is rejected: before upgrade with HTTP 426 and the error code
   `PROTOCOL_UPGRADE_REQUIRED`.

## REST tunnel

`POST /v2/sealed` carries one complete inner HTTP request.

Outer request headers:

- `Content-Type: application/vnd.todex.sealed`
- `X-Todex-Transport: 2`
- `X-Todex-Encryption: <protocol>`
- `X-Todex-Client-Key` (x25519) or `X-Todex-Kem-Ciphertext` (ml-kem-768)
- `X-Todex-Request-Nonce: <b64url 32B>`
- `X-Todex-Sealed-Revision: 2`

An outer request without `X-Todex-Sealed-Revision: 2` (missing or another
value) is answered with a plain `426 PROTOCOL_UPGRADE_REQUIRED` before its
body is read.

Outer body: a record stream sealed with `k_up`. On the wire each record is
`u32_be(len(ciphertext)) || ciphertext`. Each record's plaintext is at most
65536 bytes. There is at least one record. Exactly the last record has
`final = 0x01`, and no bytes may follow it.

The concatenated plaintext is the inner request:

```
u32_be(len(head)) || head || body
head = UTF-8 JSON {"method": "GET", "path": "/v2/...", "query": "a=b" (optional,
       raw, without "?"), "headers": {"<lowercase name>": "<value>", ...}}
```

- `path` must start with `/` and must not be `/v2/sealed` (no nesting).
- `headers` carries `content-type`, `accept`, `accept-encoding`, `if-none-match`
  and the device-auth credential headers. The server drops every other header,
  including hop-by-hop headers and any `x-todex-transport*` header.
- When the inner request carries `accept-encoding: gzip`, compressible inner
  responses over 1 KiB are gzip-compressed before sealing (carrying inner
  `content-encoding: gzip`).
- The inner request then runs through the normal router and middleware,
  including device auth (which signs the inner method, path, query and body)
  and per-route body limits.

Outer response: status `200`, `Content-Type: application/vnd.todex.sealed; r=2`,
body is `response_nonce` (32 raw bytes) followed by a record stream sealed
with that response's `k_down`, whose plaintext is:

```
u32_be(len(head)) || head || body
head = UTF-8 JSON {"status": 200, "headers": {"content-type": "...", ...}}
```

The server streams records as the inner body is produced. When the outer
request itself cannot be opened (bad header, bad material, AEAD failure,
truncation, an inner head that does not arrive in time), the server answers
a plain `400` with
`{"code":"TRANSPORT_CRYPTO_FAILED","message":"transport crypto failure"}`
and no further detail.

Clients decrypt only a `200` whose content type is the sealed type with
`r=2`. The nonce may span several body chunks; a body that ends before 32
bytes is truncation (a crypto failure). Any other status or content type is
an unauthenticated plain API error. A sealed content type without `r=2`
comes from an older backend and is reported as "the backend needs an
update".

Admission (sealed inner answers carry the error envelope as the inner
response):

- The inner head must be decrypted within 30 s of the request start; else a
  plain `400 TRANSPORT_CRYPTO_FAILED`.
- The outer body may pause at most 30 s between chunks. Before the inner
  head: plain `400`; after it: sealed inner `408 REQUEST_TIMEOUT`. The whole
  inner body must also arrive within 60 s of admission (sealed inner `408`),
  however steadily it trickles in.
- One device id may hold at most 8 of the credentialed permits at once; a
  further request for it is answered at once with the sealed inner `503
  TRANSPORT_BUSY` below, whatever the pool has free.
- Admitted requests wait at most 10 s for a permit (32 for routes that need
  a device credential, a separate 4 for the public routes). Past that:
  sealed inner `503` `{"code":"TRANSPORT_BUSY",...}` with inner header
  `retry-after: 1`. The request was not run and its signature nonce was not
  claimed; a client may retry it once with a fresh signature, whatever the
  method.

## Enforcement

- `/v2/transport-policy` adds `"transportVersion": 2` and
  `"sealedRevision": 2`. Clients check the revision while connecting and
  refuse (no fallback) when it is missing or different.
- A non-loopback listener with `pairing_encryption = "none"` is a startup
  error. Loopback listeners may keep `none`.
- For a non-loopback peer, only these routes are reachable directly:
  `/health`, `/v2/transport-policy`, `/v2/version`, `/v2/device-pairing/*`,
  `/v2/sealed`, and `/v2/ws` with `tv=2`. Everything else answers `426`
  `PROTOCOL_UPGRADE_REQUIRED`. Inner requests from the tunnel are treated as
  arriving through v2.
- Loopback peers may use plaintext WebSocket and direct REST, and may also use
  v2.

## Client rules

- The protocol and key come only from device pairing v3 (below); no manual,
  QR or pairing-link path can set them. A profile pins them together with
  `transportVerified = true` in one write.
- If the profile pins an encryption protocol and key, the client always uses
  v2 for the WebSocket and the tunnel for every REST call, including loopback.
- A pinned key without `transportVerified` (profiles from before transport
  binding) is refused on every host, loopback included, with a re-pair error;
  it never falls back to plaintext.
- If the profile has no pinned key and the host is not loopback, the client
  refuses to connect and asks the user to pair with encryption. It never
  falls back to plaintext because of a policy answer.
- If the server policy requires a different protocol than the pinned one, the
  client shows a re-pair error.
- Clients pick the size limit on the plaintext before sealing; a frame that
  is too large is rejected without consuming a counter.

## Device pairing v3 (commit, then reveal)

v2 let a man in the middle grind its own public key against a 40-bit code.
v3 makes the client commit first.

Pairing also delivers the transport key: the static public key the v2
handshake uses for the server's `pairing_encryption`, bound into the
transcript so the verification code authenticates it.

```
commit     = SHA256(LP("todex.device-pairing.v3/commit") || client_public || client_nonce)
transcript = "todex.device-pairing.v3/transcript\0" || request_id || 0x00 ||
             client_public || server_public || 0x00 || device_public || client_nonce ||
             LP(transport_protocol_ascii) || LP(transport_public_key_raw) ||
             LP(utf8(device_name))
LP(x)      = u32_be(len(x)) || x        (for none: LP("none") || 00 00 00 00)
```

1. `POST /v2/device-pairing/create`
   `{clientCommitment, transportBinding: 1, deviceNameBinding: 1, deviceName,
   devicePublicKey}` →
   `{requestId, serverPublicKey, expiresAt, pollIntervalMs, transportProtocol,
   transportPublicKey}`. `transportProtocol` is `none`, `x25519` or
   `ml-kem-768`; `transportPublicKey` is base64url without padding (32 bytes
   for x25519, 1184 for ml-kem-768, the empty string for `none`). A body with
   `clientPublicKey` (v2), or without `transportBinding` and
   `deviceNameBinding` both equal to the JSON integer `1`, answers
   `426 PROTOCOL_UPGRADE_REQUIRED`. `deviceName` is bound into the transcript
   byte for byte. Clients trim surrounding whitespace and fill in a default
   name when it is empty; the server never trims or substitutes and answers
   `400 INVALID_REQUEST` unless the name has 1–80 Unicode scalars, no Cc
   control characters, no bidirectional formatting characters (U+200E,
   U+200F, U+202A–U+202E, U+2066–U+2069) and no leading or trailing
   whitespace (Unicode `White_Space`). A small-order (weak) Ed25519
   `devicePublicKey` is a `400` too. Before deriving
   anything the client validates the protocol and key (length, canonical
   base64url, a throwaway handshake; `none` only for a loopback server).
2. `POST /v2/device-pairing/reveal` `{requestId, clientPublicKey, clientNonce}`.
   The server checks the commitment in constant time, derives the pairing
   material from the v3 transcript (same HKDF salt/info pattern as v2 with v3
   labels: `todex.device-pairing.v3/wrap-key`, `/poll-proof`, `/cancel-proof`),
   and only then shows the verification code. Answers `{"status":"pending"}`.
   A second reveal for the same request fails. A reveal that does not open
   the commitment answers `401` and leaves the request in place.
3. `poll` and `cancel` are unchanged apart from using v3 material. The
   approval credential (XChaCha20-Poly1305 under the wrap key, AAD = the full
   transcript) is the JSON
   `{"deviceId", "transportProtocol", "transportPublicKey"}`. The client
   checks that `deviceId` matches its device key and that both transport
   fields equal the create response exactly; otherwise it pins nothing.

Admission (all of it unauthenticated): limits count per source, an IPv4
address or an IPv6 /64 (IPv4-mapped addresses count as IPv4). `create`
allows 4 per source and 24 overall per minute; a request must be revealed
within 30 s or it is dropped; a source may have at most 2 unfinished
(unrevealed or undecided) requests, else `429 PAIRING_BUSY`; when 16 requests
are active, the oldest unrevealed one is dropped to make room, and only when
every one is revealed does `create` answer `429 PAIRING_BUSY`. Each request
takes 8 reveals per minute and 4 poll/cancel calls per second, with a
global backstop of 1024 reveal/poll/cancel calls per second; over a limit
the answer is `429 RATE_LIMITED` with `Retry-After`. Until `expiresAt`,
clients keep polling through `429`, `5xx` and network errors with a backoff
that doubles up to 5 s, and stop only on `404`, `expired`, `rejected`,
`401` or a user cancel.

The verification code is still the first 5 bytes of `SHA256(transcript)`,
formatted `XXXXX-XXXXX`. The key fingerprint shown next to it (backend TUI)
and in client settings is `upper-hex(SHA256(transport_public_key_raw))[0..16]`,
grouped `XXXX-XXXX-XXXX-XXXX` (`none` for plaintext).

## Pairing link

The backend's pairing QR/link is address only:
`{"kind":"todex-pairing-link","version":2,"serverUrl":"http://host:port"}`.
There are no chunks. Clients that parse links accept version 1 or 2, use only
`serverUrl` and ignore every other field; importing a link fills the address
and starts device verification.

## Test vectors

`TodeX_protocol/tests/fixtures/transport-v2.json` contains, for each
protocol: the server static key pair, the client material (and, for
ml-kem-768, the ciphertext with its expected shared secret, because not every
library supports deterministic encapsulation), nonces, `th`, `k_up`, `k_down`,
WebSocket frames for a few messages in both directions, a REST request and
response stream including a multi-record case, and failure cases (wrong
counter, flipped tag bit, truncated stream, extra trailing bytes). REST adds
`prk`, a fixed `responseNonce` with its `kDown`, `kDownWithoutNonce` (the
pre-revision key, which must not open anything), a second response to the
same request under another nonce, the nonce-prefixed response streams, and
prefix failures (short prefix, prefix only, missing prefix, records under
the nonce-less key, swapped nonces). It also contains a pairing v3 vector
(commitment, transport binding, device name, transcript hash, code, the
three derived keys, the credential plaintext and ciphertext for a fixed
nonce, the fingerprint, a tampered-key case, the `none` case, a non-ASCII
name, a tampered name, and valid and invalid device names).

## Clarifications (normative)

1. Counters: the value `2^64 - 1` is never used. A sender or receiver that
   would need it treats the counter as exhausted (fatal).
2. Final record detection: a streaming receiver cannot know whether more bytes
   follow, so it tries to open each record with `final = 0x00` and, if that
   fails, with `final = 0x01`. The counter only advances on success. Any byte
   after a final record is fatal; end of stream without a final record is
   truncation.
3. The inner `head` JSON is at most 65536 bytes.
4. An empty plaintext REST stream is one empty final record (in practice the
   inner message is always at least 4 bytes).
5. The head JSON byte form is not normative. Vectors give the full plaintext;
   implementations seal that plaintext and compare. They do not re-serialize.
6. Pairing v3 `client_nonce` is 32 bytes. HKDF is as in v2:
   `salt = SHA256(transcript)`, `ikm = X25519 shared`, `info` = the v3 labels.
7. Hello: unknown fields are ignored. `type`, `version = 2` and a 32-byte
   `serverNonce` must match exactly.
8. WebSocket size limits apply to the binary frame; the plaintext limit is the
   frame limit minus 24 bytes (8-byte counter + 16-byte tag).
9. The `device_id` in the key schedule is the one in the signed upgrade
   credential; a client whose signer has a different id refuses to connect.
10. A tunnel response that is not `200` with the sealed content type and
    `r=2` is not authenticated and is reported as a plain API error (for
    example `400 TRANSPORT_CRYPTO_FAILED` or `426 PROTOCOL_UPGRADE_REQUIRED`).

## Backend implementation notes

- Module layout: `transport_crypto::handshake` (key agreement and key
  schedule), `transport_crypto::channel` (`RecordCipher`, WebSocket frames),
  `transport_crypto::envelope` (REST record streams, inner head),
  `server::ws` (handshake negotiation, the plaintext / v1 / v2 frame codecs
  and the socket loops) and `server::sealed` (the tunnel). Business handlers
  only see JSON text and plain HTTP requests.
- Keys live inside the AEAD (wiped on drop); transcripts, shared secrets,
  `prk` and derived keys are `Zeroizing`. The tunnel derives `k_down` as soon
  as it has drawn the response nonce, at the start of the request, and wipes
  `prk` right away (hkdf 0.12 keeps an HMAC state for the expansion that it
  does not zeroize; it lives only for that call). ML-KEM-768 is RustCrypto
  `ml-kem`: its decapsulation key wipes itself on drop, and the backend
  wipes the returned shared key after copying it out. `pairing_keys.json`
  stores the FIPS 203 expanded decapsulation key (2400 bytes, the format
  earlier pqcrypto-mlkem builds wrote), so existing keys load unchanged; the
  loader rejects a key whose embedded public key hash or stored public key
  does not match.
- WebSocket: protocol problems answer before the upgrade (`tv` other than
  `2` is `426 PROTOCOL_UPGRADE_REQUIRED`; a protocol other than the server's
  `pairing_encryption` is `403`). Malformed handshake material (bad base64,
  wrong length, an all-zero X25519 result) is a crypto failure: the server
  upgrades and closes with `4400` without sending the hello. Sealing or
  opening failures, a text frame after the hello and counter exhaustion all
  close with `4400 transport crypto failure`. The frame limit is 8 MiB, so
  the plaintext limit is 8 MiB − 24 bytes.
- REST tunnel:
  - The outer body limit is the record-stream size of a 32 MiB inner body
    plus a 64 KiB head (`4 + 65536 + 32 MiB` plaintext plus 20 bytes per
    record). Outer failures, including an oversized body or a protocol other
    than the server's `pairing_encryption`, answer `400` with the usual error
    envelope `{"code":"TRANSPORT_CRYPTO_FAILED","message":"transport crypto failure"}`.
  - The inner head is checked as soon as it is decrypted, before the rest of
    the outer body is read. Public routes (`/health`, `/v2/version`,
    `/v2/transport-policy`, `/v2/device-pairing/*`) need no credential but
    their inner body is capped at 64 KiB (more is an outer `400`). Every
    other inner path, unknown ones included, needs the device-auth headers
    of a registered device with a fresh timestamp (anonymous deployments:
    the loopback `Host`/`Origin` check); otherwise the tunnel stops reading
    and answers a sealed inner `401` (`403` for the anonymous check). The
    full signature over the body is still verified by the router's device
    auth. Requests that pass this check share 32 permits for buffering and
    handling the inner request, public routes a separate 4; extra ones wait
    up to 10 s (then `503 TRANSPORT_BUSY`). A permit is released once the
    inner handler has produced its response head. The 30 s head deadline,
    the 30 s gap limit between outer body chunks and the 60 s limit for the
    whole inner body bound how long a slow peer holds a connection or a
    permit; at most 8 of the 32 go to one device id, which is known to be
    registered but not yet verified here.
  - Inner headers kept: `content-type`, `accept`, `accept-encoding`,
    `if-none-match`, `x-todex-device-id`,
    `x-todex-auth-ts`, `x-todex-auth-nonce`, `x-todex-auth-sig`,
    `x-todex-content-sha256` (names are
    matched case-insensitively). `Host` and `Origin` are taken from the outer
    request, because anonymous (`enable_auth = false`) deployments check them.
    The peer address (`ConnectInfo`) carries over; no other outer request
    extension does.
  - Inner responses pass through the same gzip compression layer as direct
    requests before sealing, so clients sending inner `accept-encoding: gzip`
    receive compressed inner bodies (`content-encoding: gzip`).
  - Every inner request carries the server-only `ArrivedViaTransportV2`
    request extension, which the enforcement layer treats as "arrived through
    v2".
  - The inner request runs through the router without the tunnel route, so
    nesting cannot be routed even apart from the path check.
  - Inner response headers are copied except hop-by-hop headers; repeated
    headers are joined with `, `. Records follow the inner body's chunks (the
    latest chunk is held back until the next one or the end, so exactly the
    last record is final). A streaming inner body therefore reaches the
    client one chunk late: each chunk is sent when the next one is produced
    (or the body ends). Long-lived streams that need every chunk at once
    should use the WebSocket instead. If the inner body fails mid-stream the outer body
    ends with an error and no final record, which clients report as
    truncation. The tunnel response is never gzip-compressed.
- Device pairing v3 is implemented in `src/device_pairing.rs`; the
  approval credential wrap is unchanged from v2 (XChaCha20-Poly1305 under the
  wrap key, AAD = the full v3 transcript). The transport binding is captured
  at `create` from `PairingKeyStore`, the same in-memory keys the WS and REST
  handshakes read, and the daemon's configured `pairing_encryption`. The
  store stats `pairing_keys.json` on every access and reloads it when its
  mtime, size or (Unix) inode changes, so a TUI reset switches pairing and
  the handshake together; a missing or invalid file fails closed. An approved
  request whose bound key no longer matches (reset after `create`) is
  answered `expired` without registering the device. The verification code reaches the
  local approver (TUI) only after `reveal`. A reveal that does not open the
  commitment answers `401` and keeps the request; a second reveal answers
  `409 CONFLICT`. `poll` and `cancel` before `reveal` answer `401`. The
  approval summary file carries the `deviceId` the request would enroll and
  the canonical peer address for the TUI.

## Enforcement in the backend

- `server::enforcement` runs inside CORS (so browsers can read the 426)
  for every route, including unknown ones. The peer is the served
  connection's address; a request without one is treated as remote.
  IPv4-mapped loopback addresses count as loopback.
- Inner tunnel requests carry `ArrivedViaTransportV2` and the outer peer
  address; they run through the router without the enforcement layer.
- `/v2/device-pairing/*` stays direct: clients pair before they have a
  pinned key and never call it through the tunnel.
- Startup (`Config::ensure_listener_matches_auth`, also used by the TUI host
  and encryption editors) refuses a non-loopback listener with
  `pairing_encryption = "none"`.
- Transport v1 is removed: an `enc=<protocol>` upgrade without `tv` (or an
  `x-todex-encryption` header other than `none`) answers `426`. A loopback
  plaintext upgrade still needs `pairing_encryption = "none"`, as before.
