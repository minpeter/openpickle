![OpenPickle cover](.github/assets/cover.png)

<h1 align="center">openpickle</h1>

<p align="center">
  An unofficial, native desktop app for <a href="https://pickle.com">Pickle</a>.<br />
  Written in Rust, drawn on the GPU, and built from the phone app's own network traffic.
</p>

<p align="center">
  <img src="docs/screenshots/chat.png" alt="The chat with your Pickle: a question and its answer in bubbles" height="540" />
  <img src="docs/screenshots/activity.png" alt="A reply in progress: the character says it is searching the web" height="540" />
  <img src="docs/screenshots/select.png" alt="Text selected across paragraphs, with the Copy menu open" height="540" />
</p>

openpickle is not made by, or affiliated with, the company behind Pickle. It talks to the same
servers the iOS app does, with your own account.

## What it does

- **Chat with your Pickle from your desktop.** Bubbles, cards, timestamps and the composer follow
  the iOS chat screen. Korean lines break between words, and the text field supports Korean input.
- **Send files in chat.** Use **+** to pick files or drag them into the chat, then send them
  with or without text. The app accepts up to 10 files per message and 20 MiB per file.
  These are local limits; Pickle's server limits are unknown.
- **Live.** Your message, the character's replies and what it is doing right now ("Searching
  Web…") arrive over the server's event stream as they happen.
- **Archive.** The third tab collects pictures and files as conversation history loads. It
  groups them by day and lists documents by name, kind and size.
- **Explore.** The second tab lists what your Pickle offers to do for you, in sections and by
  area. An offer shows how it would go about it, and Start asks for it in the chat.
- **Phone calls.** A call Pickle placed shows in the chat as a card with the end of its
  transcript. Open it to read the whole call as it goes, and request an end only after
  confirmation. Opening a call or the call list does not dial a number.
- **Tasks.** A task Pickle takes on shows in the chat as a card with what it is doing now and
  for how long, and the chat's header names it while it runs. Open the card to read the
  task's plan and the log of its steps. The app only reads a task: it cannot cancel one.
- **My Pickle.** The fourth tab shows account, usage, reset-ticket holdings and connected-service
  information. The usage card opens the detailed, read-only Usage screen.
- **Friends and invites.** The menu leads to your friends, and Invite to your invite link, how
  many invites are left and who joined with it.
- **Search.** Cmd-F (Ctrl-F on Windows), or the search button in the menu, searches your
  messages on Pickle's server. Select a result to jump to it; if it is not cached, the app
  first loads the nearby messages.
- **Select and copy.** Drag across messages to select text, or right-click for Copy, Copy Message
  and Select All. Select All includes loaded messages beyond what is on screen.
- **Cached chat.** For a returning session, the app can show cached messages before the
  network refresh. See [what the gallery benchmark measures](#speed).
- **Its own sign-in.** Sign in with your phone number and a texted code. On macOS and Linux,
  the app also offers [Continue with Kakao](crates/openpickle-desktop/README.md#kakao-sign-in-on-macos)
  (with a redirect URL paste fallback). The app gets a separate login session, so your phone stays
  signed in.
- **Linux & Omarchy support.** Native Wayland (`app_id = "openpickle"`), automatic dark & light
  [Omarchy](https://omarchy.org) `colors.toml` live theme sync, single-instance Kakao OAuth
  callback handoff over a private Unix socket, and Arch/Omarchy packaging. See
  [`crates/openpickle-desktop/linux/README.md`](crates/openpickle-desktop/linux/README.md).
- **ACP server for coding agents (`openpickle-acp`).** Native Rust
  [Agent Client Protocol (ACP v1)](https://agentclientprotocol.com) adapter for T3 Code, Zed, and
  other ACP clients, with an isolated login session, SSE streaming, interactive request-card
  permissions, image attachments, and slash commands. See
  [`crates/openpickle-acp/README.md`](crates/openpickle-acp/README.md).

<p align="center">
  <img src="docs/screenshots/phone-card.png" alt="A call Pickle placed for you: its card in the chat, over the end of the transcript" height="540" />
  <img src="docs/screenshots/phone-call.png" alt="The transcript of a call in progress, with the keys Pickle pressed and the End call button" height="540" />
</p>

<p align="center">
  <img src="docs/screenshots/explore.png" alt="The Explore tab: what your Pickle offers to do" height="380" />
  <img src="docs/screenshots/search.png" alt="Search results with the matching text in blue" height="380" />
  <img src="docs/screenshots/sign-in.png" alt="Sign-in with a phone number" height="380" />
</p>

Right-click a confirmed text bubble and choose **Reply** to attach a quote to your next
message. Clear it with the × in the composer or Escape. Mixed-content messages do not offer
Reply because their part numbering is not established. Outbound reply compatibility is
inferred from saved history and has not been verified against the live service. The app also
shows reactions on received messages. It does not send reactions or request-card answers,
share files through other apps, generate website previews, or manage friends, tickets, or
account settings. Direct microphone chat is not implemented. See the
[desktop README](crates/openpickle-desktop/README.md) for details.

## Searching your chat from coding agents

[`skills/pickle-sessions`](skills/pickle-sessions/SKILL.md) is an agent skill that searches and
reads the primary conversation the desktop app keeps on disk (on macOS, under
`~/Library/Application Support/openpickle/cache/`). It finds messages by text, role and date, shows
the messages around a hit, and says how old the cache is. It only reads, needs nothing but the
Python standard library, and never opens the login session or the network:

```sh
python3 skills/pickle-sessions/scripts/pickle-sessions search "dinner" --since 2026-11-01
```

## Get it

Download the app from [GitHub Releases](https://github.com/junhoyeo/openpickle/releases).
Match the release version to the filename. For v1.1.0, the packaging scripts produce:

| Platform | File |
| --- | --- |
| Apple Silicon Mac | `OpenPickle-1.1.0-arm64.dmg` |
| Intel Mac | `OpenPickle-1.1.0-x86_64.dmg` |
| Windows 10 or 11 on an x86-64 PC | `OpenPickle-1.1.0-windows-x86_64.zip` |
| Linux x86-64 (Arch / Omarchy / Wayland) | `OpenPickle-1.1.0-linux-x86_64.tar.gz` |

The Windows release check opens a window from the unpacked executable. It does not test
sign-in, Korean input or other in-app workflows. The [v1.0.0](https://github.com/junhoyeo/openpickle/releases/tag/v1.0.0)
Intel build was launched under Rosetta, not on Intel hardware. The release workflow does not
build Windows ARM64 or Linux ARM64 packages.

On macOS, drag OpenPickle to Applications. The app is ad hoc signed and is not notarized. On its
first launch, Control-click OpenPickle in Finder, choose **Open**, then confirm **Open**. If macOS
still blocks it, use **System Settings > Privacy & Security > Open Anyway**.

On Windows, extract the zip and run `OpenPickle.exe`. The app is not code-signed. If SmartScreen
blocks it, choose **More info > Run anyway** after verifying that you trust the download.

To run it from source, use `cargo run --release -p openpickle-desktop`. Building needs a recent
stable Rust (1.98 was used). To build a package from the repository root:

- **macOS:** Run `./crates/openpickle-desktop/macos/package.sh` to build a DMG in `target/macos/`.
  It builds for this Mac by default. Pass `aarch64-apple-darwin` or `x86_64-apple-darwin` to
  select a target. The release build needs the macOS build tools.
- **Windows:** In PowerShell, run `.\crates\openpickle-desktop\windows\package.ps1` to build an
  x86-64 zip in `target/windows/`. The build uses the MSVC Rust target and needs `fxc.exe` from
  the Windows SDK.
- **Linux / Omarchy:** Run `./crates/openpickle-desktop/linux/package.sh` to build a tarball in
  `target/linux/`, or run `./crates/openpickle-desktop/linux/install-omarchy.sh` to install the
  binary, `.desktop` entry, Kakao URL scheme handler, and Omarchy `theme-set` hook in one step.

## Speed

The message list only lays out rows near the viewport. The `gallery` example measures how long
it takes to open a chat window and draw its first frame from prebuilt sample messages:

| Sample conversation | First frame after the gallery timer starts |
| --- | --- |
| 8 messages | about 146 ms |
| 2,000 messages | about 153 ms |

These are historical medians of six release-build runs on an Apple Silicon Mac. The timer
starts after creating the sample messages and, for the larger sample, cloning them. It does
not measure production startup, including reading and converting the on-disk chat history, or
waiting for the network. These numbers do not establish startup times on other platforms or
with larger histories.

## How it was built

The API is not documented. The initial API work came from seven [Proxyman](https://proxyman.com)
captures of the iOS app. The Rust and TypeScript replay tools check supported requests offline
by comparing the method, path, raw query string, JSON body and headers with the capture.
Unsupported requests are reported separately. Replay does not verify that the live service still
accepts a request.

```sh
cargo run -p openpickle-api --example verify_capture -- path/to/capture.proxymanlogv2
cd ts && bun run verify:capture path/to/capture.proxymanlogv2
```

The notes on the API (endpoints, phone sign-in, login sessions, the event stream) are in
[`ts/README.md`](ts/README.md).

## What is in the repository

| Path | What it is |
| --- | --- |
| [`crates/openpickle-desktop`](crates/openpickle-desktop/README.md) | The native app: GPUI views, a backend thread for network and disk work, live Omarchy theming, and macOS, Windows, and Linux packaging. |
| [`crates/openpickle-acp`](crates/openpickle-acp/README.md) | Native Rust ACP v1 server & CLI (`openpickle-acp`) for T3 Code, Zed, and other ACP clients. |
| [`crates/openpickle-api`](crates/openpickle-api/) | The Rust SDK used by the desktop app and ACP server, including SMS, Kakao, Apple/Google, and Passkey login, session refresh, chat and events, request-card answers, attachments, task handoffs, and phone-call transcript and end-call requests. |
| [`ts/`](ts/README.md) | The TypeScript SDK, a smaller Bun CLI with SMS-only login, and the API notes. |
| [`skills/pickle-sessions`](skills/pickle-sessions/SKILL.md) | A read-only agent skill for searching the desktop app's local conversation cache. |

## Chat links and attachment previews

- Room cards and `pickle://chat?room_id=…` links open a conversation listed by the
  signed-in account's `sync()` response. The menu's **Other chats** lists those rooms;
  **Chat** returns to your own character. Observer rooms have no send composer.
- Room history, pending messages, drafts, read cursors and live updates stay scoped to
  their room. Unscoped character events are not inserted into a peer conversation.
- Generated file links are resolved through the message's attachment map. Clicking a
  file card or its linked name opens a **thumbnail preview**. For a PDF this is its
  **first page**, not the original document. Loading failures show a retry action.
- **Download** saves the original to Downloads even if it has no thumbnail. The app chooses a
  free filename (such as `report (1).pdf`) rather than overwriting a file. A transfer can be
  canceled from its file panel. Open a downloaded image at full size, or use **Show in Finder**
  or **Show in folder** to find the saved file.

## Your data

- The app stores a login session and a copy of your conversation under
  `~/Library/Application Support/openpickle` on macOS, readable by you only, or
  `%APPDATA%\openpickle` on Windows, inside your user profile. In v1.1.0, choose
  **My Pickle → Sign out** to remove this desktop login and its local chat cache. This does not
  sign your phone out. Files you saved to Downloads are separate and are not removed.
- The login session holds a single-use refresh token that changes on every refresh. Only one
  copy of the app can use that data directory at a time. Do not copy the session file to
  another tool.
- Captures, exported messages and session files hold bearer tokens and personal data. In this
  repository they belong in `.capture/`, which git ignores.

## License

OpenPickle is released under the [MIT License](LICENSE). The icons are from
[Lucide](https://lucide.dev) under the ISC License; its notice is in
[`crates/openpickle-desktop/assets/icons/LICENSE`](crates/openpickle-desktop/assets/icons/LICENSE).

OpenPickle is an unofficial client. Pickle does not make, endorse or support it.
