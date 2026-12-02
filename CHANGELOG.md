# Changelog

## 0.8.1 — 2026-12-03

- The window of an `audio_input.start` is now the window the app reports as
  focused through Accessibility, the window the app's other events name.
  Before, it was the app's first window in the on-screen window list, which
  in Chrome can be an invisible 1×1 window. Zanei then found no page for a
  call in Chrome and did not offer to transcribe it. Chrome and Safari
  starts are judged by the page their window shows, so a start in these
  browsers is written only once Zanei identifies the focused window; until
  then the browser gets no `audio_input` events. Without the Accessibility
  permission it is never identified. Other apps' starts are recorded with
  whatever window is read, or none.

## 0.8.0 — 2026-11-29

- Zanei records which app uses audio input, such as the microphone, and when:
  `audio_input.start` when an app begins and `audio_input.stop` when it ends,
  from `macos.coreaudio` on macOS 14 or later. For these events Zanei does not
  open the microphone, records no audio, device names, or input levels, and
  asks for no permission. A helper process, such as a browser's audio helper,
  is attributed to its app, so the bundle identifier matches the app's window
  events. Starts and stops alternate per app: stopping, pausing, sleep, and a
  filter change that excludes the app close an open use, and starting,
  resuming, and waking reopen the uses still running. After the recorder ends
  abnormally, the next start closes the uses that ended meanwhile. The
  `audio_input` source is on by default; app exclusions apply as to every
  other event. For Chrome and Safari, website rules judge a start by the page
  its window shows. A stop is recorded exactly when the start it closes was,
  so starts and stops stay paired under every website and window rule.
- Zanei can turn a call into text on the Mac, on macOS 26 or later on Apple
  silicon. It records `transcript.start`, `transcript.segment`, and
  `transcript.stop` from `macos.speech`. Each segment is one finished
  utterance, from you (`self`) or the other side (`others`). The `transcript`
  source is on by default. On other Macs it does nothing and asks for no
  permission.
- When an app keeps using the microphone for 5 seconds, Zanei asks whether to
  transcribe that call. A recorder started with `--host-events` sends the
  question to the host app, which answers with `zanei meeting record`.
  Without a host, the `zanei-meeting` helper asks in a small window and shows
  a menu bar item with Stop while it transcribes. Nothing is transcribed until
  you accept, and Zanei asks again for every call. Calls in a browser are
  offered only in Chrome and Safari, because Zanei needs the page to apply
  website exclusions and private windows. Excluded apps and sites are never
  offered.
- Zanei transcribes both your microphone and the call app's sound. This needs
  the Microphone and System Audio Recording permissions. The recorder asks
  for the missing ones at startup, as it does for its other permissions, and
  has macOS install the speech model when it is missing. Both permissions are
  optional: without them recording goes on, `start` does not exit with code
  3, and only transcription is unavailable. `zanei status` and
  `zanei doctor` show what is missing.
- The sound stays in memory and is never written to disk or sent anywhere.
  Only the text is stored. Filters, pause, retention, redaction, and
  encryption apply to it as to other events.
- Zanei reads the microphone directly, so in some call apps what you say
  while muted is transcribed too. In a browser call, sound from the browser's
  other tabs and windows can end up in the transcript, including excluded
  sites and private windows. The other people see nothing on their screens.
  Telling them is your responsibility.
- A call ends about 60 seconds after the app stops using the microphone, or
  when the app quits. Pausing or excluding the app or site also stops a
  transcription. When the recorder exits, the transcription stops with reason
  `shutdown`; one the recorder could not close is closed as `interrupted` on
  its next start.
- `zanei meeting record <CALL_ID>` and `zanei meeting stop <CALL_ID>` start
  and stop transcribing a call. `zanei meeting prepare` asks for the
  permissions again and installs the speech model. `status --json` reports
  the call and its transcription as `meeting`. The new `[meeting] locale`
  setting chooses the speech language; without it, Zanei uses the first
  supported language in the macOS preferred languages.
- The microphone use of Zanei's own transcription helper is not recorded as
  `audio_input`.
- A `config.toml` that already lists `capture.sources` keeps its list. Add
  `audio_input` and `transcript` to it to use these features.

## 0.7.0 — 2026-10-12

- Content snapshots can read a window's text from its pixels when Accessibility
  exposes too little of it (macOS 14 or later, with the optional Screen
  Recording permission). Zanei captures that one window in memory, recognizes
  its text on the Mac with Apple Vision, keeps only the text and its on-screen
  layout, and discards the image immediately; images are never written to disk
  or sent anywhere. The decision is made per window from what Accessibility
  exposes, not from a list of apps, and every existing snapshot rule applies:
  scopes, built-in exclusions, Secure Input, pause, size and daily limits,
  redaction, retention, and encryption. When recognition is unavailable or
  fails, the Accessibility text is recorded as before, and an unchanged window
  is not recognized again. Secure and single-line input fields that the app
  exposes to Accessibility are masked; text in a field the app does not expose
  can appear in a recognized snapshot.
- The privacy promise changes accordingly: Zanei never stores screenshots or
  video, and reads pixels only for this fallback.
- While content snapshots are on, the recorder requests Screen Recording once
  at startup, after the Accessibility and Input Monitoring steps. If content
  snapshots were already on, this request appears once on the first start
  after upgrading. The permission is optional: it never affects
  `permissions_ok`, `start`, or exit codes. `zanei status`, `zanei doctor`, and
  the MCP `get_status` tool show the fallback state (`on`, `off`,
  `unavailable`), and `zanei doctor --fix` opens the Screen Recording pane.
- `content.snapshot` events are now `v: 4`. `source` is `macos.ax` or
  `macos.ocr`, and recognized snapshots add `data.lines` with each line's
  text, window-relative position and size, and colors. Retained v3 rows read
  back as v4 `macos.ax` with an identical payload, and v2 rows are unchanged.
  Releases before 0.7.0 cannot read v4 rows, so downgrading after recording
  with this release is not supported.
- Focus, typed-text, and click events from apps whose elements do not report
  their window are attributed to the app's window instead of being dropped.
  Such a window is used only to say where the event happened, never to decide
  whether content may be read.
- `zanei start` no longer reports a failure while the recorder is still
  opening the store. The first start after an upgrade can migrate a large
  store for longer than the 10-second startup wait, and `start` used to give
  up while the recorder was still working. It now waits up to 3 minutes
  while the recorder holds the store, and says once that it is waiting. A
  recorder that never takes the store, is still opening it after 3 minutes,
  or exits before it is alive still fails the start.
- Content snapshots follow changes made inside one window. Clicking,
  scrolling, or typing in the frontmost window considers a new snapshot once
  that input has paused for 2 seconds (`trigger: settle`), so switching
  conversations or scrolling a document no longer waits for the next refresh.
  Clicks count while `capture.sources` includes `ui`, scrolling and typing
  while it includes `input`. The existing limits still apply: one snapshot
  every 5 seconds at most, unchanged text is not stored again, and nothing is
  taken while Secure Input is active.
- A content snapshot held back only because another window was saved less
  than 5 seconds earlier is now taken once those 5 seconds have passed,
  instead of being dropped. Switching apps no longer leaves the new window
  unrecorded until the next click or keystroke, and a window you leave right
  after another window was saved is still recorded a few seconds later. Each
  held-back snapshot is retried once, after all the usual checks run again;
  it is discarded if you move to another window, interact with the window
  again (which schedules a new snapshot), return to the window you left, or
  pause recording.
- With `ZANEI_TRACE=1`, a skipped content snapshot whose window cannot be
  found again now says why, as counts per reason, never titles or text, and a
  snapshot skipped by the capture scope or filters is reported as
  `gate=scope` instead of `gate=stale`.
- Typed text is captured in apps that expose a focused text field to
  Accessibility but post no focus or value change notifications for it. Zanei
  reads the focused field shortly after keystrokes, Return, clicks, and window
  switches, never periodically while idle, and records `ui.focus` and
  `ui.value` for it like for any other field. Text typed and submitted before
  Zanei reads the field can still be lost, and input made before Zanei knows
  the field is not recorded. A field found when Zanei attached to an app, and
  never announced by the app, now gets one `ui.focus` on first interaction.
- Text typed into a field that is cleared within a second, such as a chat
  message sent with Return, is no longer lost in any app, and text typed after
  the clear is no longer measured against the cleared text.
- A repeated value notification or read that reports exactly the same text no
  longer produces a no-op `ui.value` event or delays the current batch.

## 0.6.3 — 2026-10-08

- A `resume` or `pause` can no longer be undone by the recorder's own state
  snapshots. Heartbeats and the stopped state copied the pause request from an
  earlier status read and wrote it back, so a `resume` that landed between the
  read and the write was reverted: the recorder stayed paused, recording
  nothing until it was restarted, although `resume` had succeeded. The pause
  request is now written only by `pause`, `resume`, and `start --paused`.
- An expired timed pause is cleared only if no newer request replaced it after
  it was read, and the recorder stays paused when that happens, so a `pause`
  issued as a timed pause runs out is neither erased nor briefly ignored.
- A set-aside pre-encryption store's state (pause request, counters, last event
  time, collector failures, last permission report) is carried into the new
  store once. Before, every normal restart while a set-aside store remained
  carried it over again, so its old pause request could undo a later `resume`
  or erase a `start --paused`. A pause already requested for the new store is
  kept over the carried one.

## 0.6.2 — 2026-09-09

- `filter.capture_policy.browser.block_auth` and `block_payments` now recognise three
  kinds of sign-in and payment URL that previously slipped through as ordinary pages.
  A hash route or anchor is judged like a path, so `https://example.com/#/login` and
  `#/settings/billing` are blocked. One trailing file extension is dropped before the
  segment check, so `/login.html`, `/signin.php`, and `/checkout.aspx` are blocked. The
  host's leading label is read with the same vocabulary, so `checkout.vendor.example`
  is blocked even when its path says nothing.
- The vocabulary and the exact-segment match are unchanged, so pages that merely talk
  about these subjects stay recorded: `/blog/login-guide`, `/oauth-client-library`,
  `/checkout-history`, `checkout-history.vendor.example`, and the anchors
  `#section-login` and `#login-form`. Only the leading host label is read, so a word
  deeper in the host — `www.checkout.vendor.example` — is not matched. A fragment
  cannot be told apart from an in-page anchor by the URL alone, and this is a privacy
  boundary, so `#login` is treated as the route it names rather than recorded.

## 0.6.1 — 2026-09-08

- `zanei start --paused` brings the recorder up with recording suspended,
  without a window between the start and a later `zanei pause` in which events
  are captured. The pause is written to the store before the recorder process
  exists, so the recorder reads it in the same startup that claims the store
  lock and starts no collector. `zanei resume` lifts it as usual, and a pause
  already in the store is never weakened. It works with `--foreground` too.
- `zanei status --json` reports `paused_persisted`: the pause request the store
  carries, whether or not a recorder runs, so a client can read the state a
  recorder would come up in without starting one. `paused` keeps its meaning —
  whether recording is suspended right now — and human output shows the new
  value as `STORED PAUSE`.

## 0.6.0 — 2026-09-07

- `filter.capture_policy.allowed_apps` is now optional. When it is absent, which
  applications are recorded is decided only by `filter.exclude_apps` and
  `filter.include_only_apps`, so an embedding application and a standalone
  recorder use the same app-selection model and the same `zanei filter`
  commands. An explicit `allowed_apps` keeps its previous meaning, including an
  empty list denying every app; the browser and IDE rules and the built-in
  exclusions are unchanged. The key is omitted from serialized configuration
  when it is absent.
- `[filter.capture_policy]` is now documented in the configuration reference and
  the privacy guide.

## 0.5.0 — 2026-09-07

Isolated embedding, bounded context reads, and shared browser capture are now
available, with tighter capture-time privacy checks.

- Embedded recorders can use separate configuration, stores, and Keychain
  identities with explicit prompt policy, without sharing the standalone
  recorder's key. `start --foreground --exit-on-stdin-eof` ties recording to the
  parent process's stdin lifetime. Shutdown signals are handled during startup
  as well as normal recording.
- Store schema v8 adds a persistent store identity and committed append positions.
  Upgrading copies retained events into a new append history; this baseline does
  not reconstruct their original commit order. Existing timestamp queries remain
  available. The migration is forward-only; keep a pre-upgrade backup for rollback.
- `context-read` accepts one bounded JSON request on stdin. Context pages use
  store-bound cursors and a fixed append upper bound; evidence reads return
  bounded UTF-8 ranges with source provenance. Retention/deletion gaps and
  incompatible stores are explicit outcomes, not empty successful pages.
- Safari URL capture and website filtering use the shared browser capture path
  for standalone and embedded recording. Browser observations are bound to full
  URLs, windows, and tabs, and Safari has independent Automation capability
  reporting and recovery guidance. Existing app/site exclusions and default
  Safari content exclusions remain in effect. Safari privacy mode is unknown;
  private-window exclusion is not guaranteed.
- App-owned capture policies restrict permitted applications and content before
  collection. Browser publication and pending events are checked against current
  policy after reload. AX snapshots, value changes, and delayed copy reads use
  the actual window/focus context and retain read provenance; stale surface or
  policy approval cannot authorize later captured text.
- The packaged macOS app now includes the website logo as its app icon.
- Source builds now declare Rust 1.88 as the minimum, matching locked dependencies
  including `time` and ICU. Prebuilt macOS releases are unaffected by this build
  prerequisite.

## 0.4.0 — 2026-08-26

Privacy defaults, event and diagnostic schemas, agent setup, and AX health
reporting changed.

- **Privacy default behavior change:** the default `filter.redactors` is now
  `["credit_card", "token"]`; email redaction remains available when explicitly
  configured. Users whose TOML explicitly sets `redactors = [...]` are
  unaffected because that value overrides the merged default. Users whose
  configuration omits `redactors` and relies on the merged default will now
  record email addresses instead of replacing them with `[REDACTED:email]`.

- **Doctor JSON contract change:** permission requirements are now expressed as
  platform-neutral capabilities (`read_accessibility_tree`, `observe_input`, and
  `automate_browser`), with macOS permission names, native states, settings URLs,
  and the Chrome bundle id nested under each capability's `detail`. The old
  `permissions`, `missing_required`, and `settings_pane` fields were removed.
  Capability states are `available`, `action_required`, and `deferred`. Human
  output, exit codes, and `doctor --fix` behavior are unchanged.
- Recorder capability snapshots use store schema v7. Upgrading preserves events
  and daemon state while discarding only the old permission snapshot; the next
  recorder heartbeat writes the capability snapshot. Status and MCP JSON shapes
  remain unchanged. Plaintext SQLite exports expose `daemon_capabilities`
  instead of `daemon_permissions`. The migration is forward-only; rollback
  requires a pre-upgrade backup.
- `content.snapshot` v3 replaces the derived `data.complete` boolean with
  `data.cutoff`
  (`time`, `nodes`, `bytes`, `stopped`, or null), so incomplete traversals say
  which safety limit ended them. Retained v2 rows remain readable and keep their
  original shape.
- AX operation failures now report a current reason with stable phase and kind,
  the native operation and numeric code when available, and the count of
  independently unresolved sites. Recovery clears only the matching PID and
  site; cumulative collector failure counts remain monotonic.
- `zanei setup` now installs the canonical skill for pi and opencode instead of
  printing an instruction snippet. Project and user scopes use each agent's
  native skill directory, including `XDG_CONFIG_HOME` for opencode; opencode MCP
  configuration remains a documented manual step.
- Launch-agent start locks are explicitly released even when a spawned process
  inherits the descriptor, preventing a finished start from blocking the next
  one.
- Documentation now distinguishes Claude Desktop chat from Claude Code, states
  that ChatGPT cannot consume the local stdio MCP server, explains AX activation
  for every allowed app, and warns that `ui.value` diffs are not verbatim text;
  quote an eligible `content.snapshot` instead.

## 0.3.1 — 2026-08-24

Chrome capture works again, and recorder problems are now diagnosable.

- Fixed the Chrome collector crash loop. AppleScript queries addressed Chrome
  through a path alias, which macOS rejects with error -1728, and every failed
  query killed the collector worker; with the worker restarting and failing
  forever, Chrome URLs and text bodies were never captured. Queries now address
  Chrome by bundle id, and a transient failure no longer terminates the worker —
  the collector reports itself unavailable and retries on the next observation.
- Persistent collector failures are visible. `status` and `doctor` show the
  current failure reason (a fixed vocabulary plus the underlying numeric error
  code) next to cumulative per-collector failure counts, and `doctor` gained an
  evidence-based `health` section that never reports `healthy` without fresh
  evidence from the current recorder.
- The launchd recorder writes diagnostic logs beside the store
  (`<store>.daemon.stdout.log` / `<store>.daemon.stderr.log`, owner-only, never
  containing captured content). The log directory must be safely owned; unsafe
  permissions or granting ACL entries stop `start` with a precise fix.
- Typed text in apps that build their accessibility tree lazily (Chromium,
  Electron): value notifications are re-registered when a focused element later
  becomes a known text field, and Zanei now activates the web accessibility
  tree itself instead of relying on other assistive clients.
- One-shot collector startup failures (for example the Secure Input monitor)
  survive pause and resume instead of silently disappearing from `degraded`.
- The store ownership lock is released explicitly, so a spawned child process
  can no longer extend ownership past the recorder's lifetime.
## 0.3.0 — 2026-08-24

The store is encrypted at rest.

- The store file is now a SQLCipher database (AES-256). The recorder
  generates a random key on its first start and keeps it in the login
  Keychain as "Zanei store key"; it is not synced to iCloud Keychain
  and never leaves the Mac. The CLI, the launchd recorder, and the MCP
  server read it without dialogs, and `brew upgrade` keeps access.
- A plaintext store from an earlier version is not rewritten. On the
  first `zanei start` after upgrading, the recorder renames it to
  `store.sqlite.plaintext-<timestamp>` and starts a fresh encrypted
  store; every read keeps returning the old events next to the new ones
  until they age out of retention, then the recorder deletes the file.
  `status` lists it under `store.retired_plaintext`, and `purge` covers it.
  The set-aside file is made owner-only; one that cannot be read or purged
  is reported under `degraded.retired_store` (by `status`, the MCP
  `get_status`, and the recorder) instead of stopping the recorder.
- The store, its `-wal`/`-shm` companions, and a store directory that
  Zanei creates are owner-only (0600 / 0700).
- `status` reports `store_locked` (exit code 1) when the store is
  encrypted but cannot be opened with the key, and `status --json`
  adds `store.encryption` (`sqlcipher`, `plaintext`, or null).
- `doctor` reports where the store key is — a `Store key:` line and a
  `store_key` object in `--json` — and no longer fails on a locked
  store.
- `export --format sqlite --out FILE` writes a plaintext SQLite
  snapshot of the range with the same tables as the live store. It
  never overwrites, and the file is owner-only.
- `purge` on a store that does not exist prints `Purged 0 events`
  instead of creating one.
- `ZANEI_STORE_KEY_FILE=<path>` reads the key from a file instead of
  the Keychain, for builds from source and CI; the recorder creates the
  file and its directory when they are missing.
- SQLCipher (BSD-3-Clause) is compiled in; see `THIRD_PARTY_NOTICES.md`.

Content snapshots add a separate, scoped opt-in for text shown in the
frontmost window.

- `capture.content_snapshot` records `content.snapshot` events from macOS
  Accessibility. It does not take screenshots or use OCR or screen-recording
  APIs. Password subtrees, single-line input values, Secure Input periods,
  Chrome Incognito windows, and out-of-scope apps/sites are not captured.
- Configuration now accepts 18 keys: the snapshot opt-in plus four app/site
  lists under each of `[filter.text_content]` and
  `[filter.content_snapshot]`. Filter scopes hot-reload; the snapshot opt-in
  requires a restart and enabling it shows the current scope with a `[y/N]`
  confirmation. Non-TTY enablement requires `--quiet` and otherwise exits 2
  without writing.
- **Behavior change for existing content capture:** both content scopes
  exclude Safari, Firefox, Brave, Edge, Vivaldi, and Arc by default because
  their private windows cannot be identified reliably. A 0.2.x user with
  `capture.text_content = true` therefore gets null typed/copied bodies in
  those browsers by default; events and non-content facts remain.
- `zanei apps [QUERY] [--json]` lists installed, running, and recently used
  apps. Every app-list `add` now resolves display names or bundle IDs and
  saves a normalized bundle ID. A previously accepted unresolved string now
  exits 2 without writing unless `--unverified` is explicit; argument-free
  `add` provides a numbered interactive selector.
- `query` and MCP `query_events` exclude `content.*` unless `types` is
  explicit. `export` includes all event types in jsonl, JSON, and SQLite by
  default and adds `--types` for narrowing. Plaintext SQLite exports include
  snapshot bodies when selected.
- CLI `query --format json` and `export --format json` remain event arrays.
  Unknown stored event types are skipped with a stderr warning, suppressed by
  `--quiet`. MCP `query_events`, JSON timeline output, and structured MCP
  timelines expose `skipped_unknown_types` in their existing result objects.
- Timeline sessions report snapshot counts without inline bodies: Markdown
  prints `Content snapshots: N` for nonzero counts, and JSON always includes
  `content_snapshots`. CLI/MCP status exposes `capture.content_snapshot` and
  human status shows the app/site modes for both content scopes.
- `purge --types <TYPES> [--before <TIME>] [--app <NAME> | --bundle-id <ID>]`
  deletes a selected subset. It is irreversible and has no dry-run.
  `export --types` applies to every format.
- The one-time first 0.3.0 start both sets aside an older plaintext store and
  creates the encrypted live store at schema version 6. A 0.2.x binary cannot
  open that live store, and its strict config reader can reject the new bool
  and nested filter sections. Downgrade by restoring a pre-upgrade backup and
  removing those settings; never edit the schema version metadata.

## 0.2.0 — 2026-08-18

Typed-text capture now works in Electron and Chromium apps.

- With content capture on, the recorder activates each app's
  accessibility tree (AXManualAccessibility), so apps like Claude,
  ChatGPT, Slack, and VS Code expose their input fields and typed text
  lands in `ui.value` like everywhere else. Password-field exclusion is
  unchanged. Copied text was already captured regardless.
- macOS permission dialogs are requested strictly one at a time: the
  next request waits until the previous one is granted, and the event
  tap waits for the permission worker, so a second dialog can no longer
  replace the first.
- `start` waits for the recorder's own permission verdict before
  describing it, instead of claiming dialogs are pending on machines
  where everything is already granted.
- The Homebrew formula registers `Zanei.app` with LaunchServices at
  install, so `tccutil reset <service> dev.zanei.recorder` works for
  the whole time the app is installed; the docs put permission removal
  before uninstalling.
- The agent skill is half the size, points agents at `clipboard.copy`
  bodies, and explains which apps produce typed-text diffs.

## 0.1.3 — 2026-08-18

- The recorder shuts itself down within about 15 seconds when its
  executable disappears, so `brew uninstall` (or an upgrade replacing
  the Cellar path) no longer leaves a recorder running from memory.
- The FAQ documents uninstalling, deleting recorded data, and removing
  the macOS permission grants.

## 0.1.2 — 2026-08-18

- The first-run text-content question keys off the recorder's own
  permission report, never the CLI's local probe (which reflects the
  terminal's permissions). The report survives a stop, so the question
  arrives right after permissions are granted — and asks after startup,
  restarting the recorder, when that is the first moment everything is
  granted.
- Documentation reflects that the Input Monitoring dialog may not
  appear even when requested; `zanei doctor --fix` is the reliable
  path.

## 0.1.1 — 2026-08-18

First-run experience fixes found during on-device QA of 0.1.0.

- macOS permission dialogs are requested one at a time (Accessibility,
  then Input Monitoring); requesting both at once lost the second
  prompt.
- The first start with every permission granted asks whether to record
  typed text and clipboard contents (y/N, default no). The answer is
  written to `config.toml` and never asked again.
- `start`, `status`, and `doctor` no longer hang or fail while
  permission dialogs are waiting for an answer.
- `doctor --fix` copies the `Zanei.app` bundle path (not the CLI
  symlink) and reveals the app in Finder so it can be dragged into a
  permission pane.

## 0.1.0 — 2026-08-17

Initial release: local, OS-level activity recording for AI agents on
macOS. App and window focus, UI interactions, typing and clipboard
facts, and Chrome URLs — captured without screenshots into a local
SQLite store with 48-hour retention, exposed through a CLI, a
read-only MCP server, and a bundled skill.
