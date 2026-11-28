<div align="center">
  <img src="https://raw.githubusercontent.com/KentoShimizu/zanei/main/docs/public/favicon.svg" width="96" alt="Zanei icon">
  <h1>Zanei</h1>
  <p><strong>Computer context layer for agents</strong></p>
  <p>
    <a href="https://zanei.dev">Documentation</a>
    (<a href="https://zanei.dev/ja/">日本語</a>)
  </p>
  <p>
    <img src="https://github.com/KentoShimizu/zanei/actions/workflows/ci.yml/badge.svg" alt="CI">
    <img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-1e1f22" alt="License: MIT OR Apache-2.0">
    <img src="https://img.shields.io/badge/platform-macOS-1e1f22" alt="Platform: macOS">
  </p>
</div>

Zanei (残映, *zan-ei*) records your computer activity as OS-level events, not screenshots,
into a local SQLite store. AI agents read it back through the CLI or an MCP server as
timelines that are split into sessions and deduplicated. Zanei currently supports macOS
only; Windows and Linux are planned.

Zanei also records which app uses the microphone and when. On macOS 26 or later on Apple
silicon, it can transcribe a call on the Mac, but only a call you accept.

## Privacy by default

- No network egress path: recorded data never leaves the local store.
- Typed and clipboard content is recorded only if you opt in; an interactive background
  `start` asks once while the setting is unset, and the default is no.
- Password fields are dropped at capture time. Chrome Incognito produces no URL events
  and no text bodies (window titles can remain).
- Zanei never stores screenshots or video. When content snapshots are on, Zanei asks once for the macOS Screen Recording permission. If you grant it, Zanei reads a window's text from its pixels whenever Accessibility exposes too little of it: it captures that one window in memory, recognizes the text on this Mac with Apple Vision, keeps only the text and its on-screen layout (position and colors), and discards the image immediately. Images are never written to disk or sent anywhere. Without Screen Recording, this fallback is off.
- Zanei never stores audio. For microphone use it records only which app and when. When an app keeps using the microphone for 5 seconds, Zanei asks whether to transcribe that call, and asks again for every call. Nothing is transcribed until you accept. Zanei then transcribes your microphone and the call's sound on this Mac. The sound stays in memory and is never written to disk or sent anywhere. Only the text is stored, and filters, pause, retention, and encryption apply to it. Calls in a browser are offered only in Chrome and Safari. What you say while muted can be transcribed, and in a browser call the sound of other tabs can be included. You need the other people's consent.
- Events are deleted after 48 hours by default.
- Encrypted at rest: the store is a SQLCipher database; the key lives in your login Keychain.

Full guarantees and limits: [privacy model](https://zanei.dev/guides/privacy).

## Install

```bash
brew install kentoshimizu/tap/zanei
```

Signed and notarized. Building from source: [packaging](packaging/README.md).

## Quickstart

```bash
zanei start
```

Grant the permissions macOS asks for. `zanei doctor --fix` opens the required settings panes.
For missing Accessibility or Input Monitoring, it copies the app/executable path and reveals it
in Finder for manual addition. For Automation, enable the recorder’s `Google Chrome` or `Safari`
toggle; Automation alone does not copy a path or open Finder. On macOS 26 or later on Apple
silicon, Zanei also asks for Microphone and System Audio Recording. Both are optional and used
only for call transcription. Then:

```bash
zanei stop && zanei start   # asks once whether to record typed text; default no
zanei timeline --since 15m
```

`zanei doctor` reports the permission state of the recorder itself, and how to revoke it.

## Agent integration

```bash
zanei setup --agent claude
```

Installs the skill and prints the MCP registration command. See
[agent setup](https://zanei.dev/agents/setup) for Codex, opencode, Hermes Agent, pi, and
Claude Desktop.

## License

Licensed under either the [MIT License](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option. Third-party components compiled into
the binary and their licenses are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
