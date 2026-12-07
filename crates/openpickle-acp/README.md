# openpickle-acp

Native Rust [Agent Client Protocol (ACP v1)](https://agentclientprotocol.com) server and CLI for
[Pickle](https://pickle.com), built on [`openpickle-api`](../openpickle-api).

Use Pickle directly inside **T3 Code**, **Zed**, or any ACP v1 client without interfering with
your phone or the `openpickle` desktop app.

## Key properties

- **Isolated session store.** Stores its single-use refresh token in
  `$XDG_DATA_HOME/openpickle/acp-session.json` (`0600`) with an exclusive `acp-session.lock`,
  completely separate from the desktop app's `session.json` so both can run side by side.
- **Real-time streaming + safe fallback.** Streams `agent_message_chunk`, tool activity, and
  subagent progress over Pickle's SSE stream, falling back automatically to `history/delta` when
  SSE drops or skips an event.
- **Interactive `agent_request` cards via ACP permissions.**
  - `choice` cards surface every option via `session/request_permission` and submit your selection
    to `/v1/chat/requests/{id}/answer` (with a clean plain-text fallback).
  - High-risk `card` confirmations (payments, external sends, phone calls, account changes) are
    **never** auto-approved and require explicit user approval.
  - `login` cards never collect site passwords in chat; they direct you to Pickle's app vault or
    live browser view.
  - Dead cards already settled in `card_states` are filtered out automatically.
- **Linux / Omarchy Kakao OAuth support.** `openpickle-acp login --method kakao` temporarily
  registers `x-scheme-handler/kakao41aae57a320049f89503212f8452b399` on Linux, captures the
  callback over a private `0600` Unix socket, and also accepts a manually pasted redirect URL or
  code.

## Quick start

```sh
# 1. Build & install (or use crates/openpickle-desktop/linux/install-omarchy.sh)
cargo build --release -p openpickle-acp
install -Dm755 target/release/openpickle-acp ~/.local/bin/openpickle-acp

# 2. Sign in (SMS or Kakao)
openpickle-acp login --method sms
# or:
openpickle-acp login --method kakao

# 3. Register in T3 Code (~/.t3/userdata/settings.json, respects $T3CODE_HOME)
openpickle-acp install-t3

# 4. Verify health
openpickle-acp doctor
```

## CLI commands

| Command | Description |
| --- | --- |
| `openpickle-acp` / `openpickle-acp serve` | Run the ACP v1 JSON-RPC 2.0 server over stdio. |
| `openpickle-acp login --method sms\|kakao\|google` | Authenticate and save an isolated ACP session. |
| `openpickle-acp login --method passkey [--challenge-json <FILE\|JSON>] [--credential-json <FILE\|JSON>]` | Passkey sign-in. Fetches the challenge when the network allows it; the challenge is checked against `rpId` `pickle.com` before anything is signed; see below. |
| `openpickle-acp status` | Show current login, character, room, and usage summary. |
| `openpickle-acp doctor` | Check binary path, session file permissions, lock state, and T3 Code registration. |
| `openpickle-acp install-t3 [--unregister] [--dry-run] [--settings PATH] [--bin-path PATH]` | Register `openpickle-acp` under `providerInstances.pickle-acp` in T3 Code settings (creates a backup first). |
| `openpickle-acp logout` | Remove the local ACP session file. |

## Passkey sign-in (`--method passkey`)

Pickle's iOS app adds passkeys through Pickle's own backend (`api/account/passkeys`) and starts a
sign-in with `api/login-sessions/passkey-options` — not through Stytch. Submitting such a passkey
to Stytch answers `404 webauthn_registration_not_found`, so this client does not route Passkeys
through Stytch.

Pickle's backend refuses automated clients, and its edge decides that **by network**: the same
request that answers `403` with a "NOTICE TO AUTOMATED AGENTS" page from one address answers
`200` from another. So the command fetches the challenge for you, and falls back to one you supply
when the network is refused:

- `--challenge-json` (a JSON file, or the JSON inline) takes precedence and never touches the
  network for the challenge;
- otherwise the command calls `api/login-sessions/passkey-options` once;
- `--no-fetch-challenge` forces the paste prompt even on a network that works;
- a `403` is reported as such, never retried with tuned headers. Move networks, or pass
  `--challenge-json`.

The endpoint requires a JSON body (`{}`) and answers `{"options": …}`. The challenge is checked
before anything is signed:

- the options' `rpId` must be exactly `pickle.com` (a URL, a port, a path, or a lookalike host is
  refused), because the origin the assertion binds to is derived from it — `https://pickle.com`;
  signing a challenge for another relying party is what a phishing prompt asks for;
- a `domain`, `rp_id` or `origin` the response declares must agree with that `rpId`;
- the credential must be a `publicKeyCredential` object with `id` and `response`, or it is refused
  with nothing sent.

The live options ask for `userVerification: "required"` with a 60-second timeout, so the phone
must be unlocked and ready before the QR is scanned.

```sh
# Fetch the options and sign with the helper
openpickle-acp login --method passkey

# Options from a capture you made yourself (a JSON file, or the JSON inline)
openpickle-acp login --method passkey --challenge-json challenge.json

# Or paste the credential produced elsewhere instead of running the helper
openpickle-acp login --method passkey --challenge-json challenge.json --credential-json cred.json
```

Without `--credential-json`, the `openpickle-passkey` helper (found on `PATH`, next to
`openpickle-acp`, or via `OPENPICKLE_PASSKEY_BIN`) shows an iPhone caBLE QR code or drives a USB
FIDO2 key. Its `--check` runs first, and a machine with neither Bluetooth nor a USB key is called
out before it waits. The helper receives `--origin` and `--expected-rp-id` and fails closed if
either disagrees with the challenge.

Registration is still out of scope: adding a new passkey on Linux needs `MakeCredential` plus
attestation against Apple's App Attest policy. Add the passkey in the iOS app (계정 보호 → 패스키
추가) and sign in here.

The sign-in ends in the ordinary `ls_…` session chain, so refresh rotation, the 120 s timeout, the
file lock and atomic writes apply unchanged. A Passkey account that still hits the phone-number
wall comes back as `PhoneVerificationRequired`, a normal branch rather than an error.

**Live status (2026-12-07):** the contract is measured and the client is verified end to end up
to Pickle's verifier, but the backend answers `401 invalid_proof` to a textbook-standard
assertion — and the iOS app's own passkey sign-in fails the same way, so this is blocked
server-side, not on anything this client sends. Measured along the way: the completion body is
`{"kind":"passkey","assertion":…}` (a `credential` key is refused with `400 invalid_input`), and
the server accepts a `{}` options request answering `{"options": …}`.

## Apple sign-in (`--method apple --identity-token`)

The browser path for Sign in with Apple is broken upstream: Pickle never registered the Stytch
Return URL on its Apple Services ID, so `appleid.apple.com` refuses with `invalid_request`. The
only working Apple path is the iOS app's native one, which posts an Apple `identityToken` and raw
`nonce` to `POST https://api.stytch.com/sdk/v1/oauth/apple/id_token/authenticate`. This command
does the same with a token you capture from the app's own Apple sign-in:

1. Capture the app's `stytch.com` traffic while it signs in with Apple (pass through Apple's own
   hosts such as `gsa.apple.com`, e.g. `mitmdump --allow-hosts '^([^:]*\.)?stytch\.com(:443)?$'`,
   so Apple's TLS certificate pinning does not block the sign-in; the request body of
   `api.stytch.com/sdk/v1/oauth/apple/id_token/authenticate` carries `id_token` and `nonce`).
2. Hand them over before the token expires:

```sh
openpickle-acp login --method apple --identity-token <JWT> --nonce <NONCE>
openpickle-acp login --method apple --identity-token token.txt --nonce nonce.txt
```

The token is checked locally first: it must be a JWT, unexpired, and aimed at
`com.pickle.client` (a wrong audience only earns a warning, expiry is an error). It is exchanged
for a Stytch `session_jwt`, then the ordinary `login-sessions` flow issues an independent
`ls_…` chain, so the app's own session is untouched. The passkey-style `--debug-log` flag works
here too.

**Registration is out of scope.** Adding a *new* passkey from Linux needs
`MakeCredentialRequest` with attestation, which runs into App Attest policy. Add the passkey in
Pickle iOS first (나의 피클 → 계정 보호 → 패스키 추가).

## Slash commands inside ACP sessions

- `/status` — Show active character, room, and usage counters.
- `/rooms` — List available Pickle chat rooms (`room_id` and role).
- `/handoffs` — Show active and recent Pickle background tasks / phone handoffs.
- `/search <query>` — Search message history on Pickle's server.
- `/history [limit]` — Display recent messages in the active room.
- `/doctor` — Print live ACP driver diagnostics.
