# hirc

A native macOS IRC client for [Ergo](https://ergo.chat), written in Rust
with Zed's [gpui](https://gpui.rs). It reads Halloy's config and themes.

## Install

**macOS (Apple Silicon):** download `hirc-<version>-macos.zip` from the
[latest release](https://github.com/ssoriche/hirc/releases/latest), unzip it,
and move `hirc.app` to `/Applications`. The app is signed ad hoc, not by a
registered developer, so clear the quarantine flag once:

```sh
xattr -dr com.apple.quarantine /Applications/hirc.app
```

**Linux (x86_64):** download `hirc-<version>-linux-x86_64.tar.gz`, then put
`hirc` on your `PATH`. It needs Wayland or X11, Vulkan, xkbcommon and
fontconfig.

**Nix:** `nix run github:ssoriche/hirc`, or add the flake's
`packages.<system>.default` to your profile. It builds for aarch64-darwin,
x86_64-linux and aarch64-linux. On macOS the package holds
`Applications/hirc.app`, which needs macOS 14 or later.

**From source:** `cargo build --release -p hirc`. On macOS,
`scripts/bundle-macos.sh` builds `hirc.app` and installs it into
`/Applications`. On Debian or Ubuntu, first install
`libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libx11-dev libx11-xcb-dev libxcb1-dev libxi-dev libxcursor-dev libxrandr-dev libfontconfig-dev libfreetype-dev libzstd-dev clang pkg-config`.

## Develop

```sh
flox activate
cargo run -p hirc
```

The first build takes several minutes; dependencies are optimized even in
debug builds, so later builds and `cargo run` stay fast.

## Config

`~/.config/hirc/config.toml` (or `$XDG_CONFIG_HOME/hirc/`) in
[Halloy's format](https://halloy.chat/configuration/), with themes in
`~/.config/hirc/themes/<name>.toml`. Keys hirc doesn't support yet are
ignored.

- `history_page_size` (hirc only, default 100): lines per page of history, never more than the server allows (its `CHATHISTORY` limit). `chathistory = false` turns server history off for that server.
- `reconnect_joins` (hirc only, default `false`): after a reconnect, show your own rejoin of each channel and the joins, parts and quits in the history that fills the gap. Off, a reconnect adds only what was said; scrolling back still shows joins and parts, and so do live ones.
- `drop_notice_after` (hirc only, seconds, default 300): when the connection drops and hirc is reconnecting, the drop shows in the server window only. If it is still down after this long, it shows in your channels and queries too, at the time it dropped. A Mac asleep loses the connection at each brief wake, and this keeps those drops out of every window. Giving up, and `/quit`, show everywhere at once. `0` shows every drop everywhere.
- `ping_time` and `ping_timeout` (as Halloy's, but hirc's defaults are 120 and 180): after `ping_time` seconds without a word from the server hirc pings it, and `ping_timeout` seconds after that it counts the connection as lost and reconnects. That's how a link that dies silently (a dropped Wi-Fi) is noticed.
- `bouncer_client_id` (hirc only): this machine's name to IRCCloud's bouncer (`server = "bnc.irccloud.com"`). Keep `password` as IRCCloud gave it (`bnc:…`); hirc sends it as `bnc@<id>:…`, so IRCCloud replays what this client missed while it was away. That replay shows as history: no unread counts, no notifications. Use a different id on each machine. No spaces, `:` or `@`.

## History

Each window opens on its latest page of history. Scroll to the top for older pages: "loading older messages" shows while one is on its way, and "start of history" once the server has no more. After a reconnect hirc asks only for what it missed. While you were away, queries with new messages open at the end of the window list. Your read position is kept on the server (`draft/read-marker`), so the "new" divider is where you left off on any device.

What hirc has shown is kept in `$XDG_DATA_HOME/hirc/history.db` (else `~/.local/share/hirc/history.db`). Only lines the server gave an id are kept. Nothing from a services query (NickServ and the like), and no config or passwords, ever goes in it. Delete the file to forget it all. A file hirc can't read is renamed to `history.db.bad-<time>`, and a new one is started.

## Windows

The sidebar is an irssi-style flat numbered list of every buffer across all
networks.

- `/window N` (or `/win N`, or `/window goto N`) jumps to window N; `/window move N` moves the
  current window to position N.
- `alt-1` to `alt-9` jump to windows 1 to 9; `alt-0` jumps to window 10.
- The order is saved in `$XDG_STATE_HOME/hirc/layout.toml`, else
  `~/.local/state/hirc/layout.toml`.

## Keys

The input line is vim-style and starts in Insert mode.

- `Esc` enters Normal mode; `i`, `a`, `I`, `A` go back to Insert.
- Motions: `h`, `l`, `0`, `$`, `w`, `b`, `e`.
- Edits: `x`, `D`, `C`, `dd`, `cc`, `dw`, `cw`, `ciw`, `p`, `P`, `u`.
- `Backspace` moves left; `Enter` submits the line from Normal mode too.
- Scrolling the buffer: `j`/`k`, `ctrl-d`/`ctrl-u`, `gg`/`G`.
- Windows: `gt` / `gT` for next / previous.
- `:` opens an ex line: `:N` goes to window N, `:b name` (or `:buffer name`)
  goes to the named buffer, `:q` quits, and anything else is run as the
  slash command `/cmd`. `Esc` on the ex line abandons it and restores the
  unsent draft; ex commands also keep the draft.

## Emoji and completion

- `:tada:` and the rest of Slack's shortcodes go out as the emoji itself (🎉), skin tones too (`:wave::skin-tone-3:`). Shortcodes in what others send show as emoji. `/raw` lines go as written.
- In Insert mode, `:` and two letters at the start of a word open an emoji list above the input. `Tab`, `Down` or `ctrl-n` moves down, `Up` or `ctrl-p` up; `Enter` puts the emoji in. `Esc` closes the list (a second `Esc` is Normal mode).
- `Tab` completes nicks, irssi style: whoever spoke last first, then everyone else by name. Each further `Tab` gives the next match. At the start of the line it adds `: `. At the start of a `/` line it completes commands.
- People a bridge relays (the server's `bridges`, a Discord bot say) complete like everyone else once they've said something in the window; the bridge itself doesn't.

## Formatting

Bold, italic, underline, strikethrough, reverse and colours that other clients and bots send (mIRC's codes) show as styles; the codes themselves never do. Colours 0–15 take your theme's colours where it has one of that name (red is the theme's error colour, green its success), and every colour on its own is made legible on your theme, so black reads on a dark one. A colour sent with a background shows exactly as sent. Copying copies the plain text.

## Reactions and replies

On servers with `message-tags` (Ergo, soju; not ZNC or IRCCloud's bouncer), and only on lines the server gave an id:

- Hover a line for its react `😀+` and reply `↩` buttons.
- From the keyboard, `[` in Normal mode marks the newest line; `j`/`k` (or `[`/`]`) move the mark, `r` replies, `+` reacts, `Enter` on a reply goes to the line it answers, `Esc` lets go.
- The react picker shows your 8 most-used reactions (keys `1`–`8`) and searches shortcodes as you type. Picking one you already used on that line takes it back; so does clicking your own chip. `Esc`, or a click on the messages, closes the picker and leaves the line marked.
- A reply starts with `nick: `, so it reads right in any client, and shows the line it answers above it. Click that to go there; older history loads until it's found. `Esc` twice drops a reply you're writing (the text stays in the input).
- `/react :emoji:` and `/reply text` act on the marked line, else the last line someone else said.
- Reactions show as chips under the line; hover one to see who. They never count as unread.
- The most-used list is kept in `$XDG_STATE_HOME/hirc/reactions.toml` (else `~/.local/state/hirc/`).

## Commands

| Command | Effect |
|---|---|
| `/join #chan [key]` (`/j`) | Join a channel |
| `/part [#chan] [reason]` (`/leave`) | Leave a channel (the current one if omitted) |
| `/msg nick text` (`/privmsg`) | Send a message |
| `/query nick [text]` (`/q`) | Open a DM window, optionally sending a first line |
| `/me text` | Send an action |
| `/nick newnick` | Change nick |
| `/topic [text]` | Show or set the topic |
| `/oper name [password]` | Become an IRC operator (no password for a login by client certificate) |
| `/whois [nick]`, `/wi` | Who someone is, shown in this window (no nick in a private chat: the person you're talking to) |
| `/cert`, `/cert new confirm` | Log in to this server by client certificate: makes one, adds it to your NickServ account, and shows its fingerprint for an oper block's `certfp` |
| `/react <emoji>` | React to the marked line, else the last line someone else said |
| `/reply <text>` | Reply to the marked line, else the last line someone else said |
| `/raw line` (`/quote`) | Send a raw IRC line |
| `/window N`, `/window move N` | Switch or move windows |
| `/quit [reason]` (`/disconnect`) | Disconnect the current network |
| `/reconnect` | Reconnect the current network |
| `/version` | Which hirc this is (`hirc 0.5.0`); also **hirc → About hirc** in the menu bar |

Start a line with `//` to send a message that begins with a slash.

## Certificate login

`/cert` in any window of a server makes a client certificate for it
(`<name>.pem` in `$XDG_DATA_HOME/hirc/certs/`, default
`~/.local/share/hirc/certs/`, where `<name>` is the server's
`[servers.<name>]` key in `config.toml`; readable only by you), adds it
to your account with NickServ if you're logged in, and shows its
fingerprint. `/reconnect`, and hirc logs in with it (SASL EXTERNAL),
falling back to your password if the server refuses it. To become an
operator by certificate on Ergo, put the fingerprint in your oper block as
`certfp: "<fingerprint>"`, then `/oper <name>` with no password.
`/cert` again shows the fingerprint and whether it's in use; `/cert new confirm`
replaces it (`/cert new` first says what that breaks). A certificate named in
`config.toml` (`sasl.external`) is used instead, and `/cert` only shows it.

## Wire log

To see every line a server sends, run with the `hirc::wire` trace on:

```fish
env RUST_LOG=warn,hirc::wire=trace NO_COLOR=1 hirc 2> wire.log
```

It logs only what servers send, never what hirc sends, so passwords don't
appear. It does hold your messages: trim it before sharing.

## Tests

```sh
cargo test --workspace
scripts/ergo-test.sh setup        # once: downloads Ergo, makes test certs
cargo test -p hirc-core --features ergo-tests --test ergo
cargo test -p hirc-core --features bouncer-tests --test bouncer
```

If the Ergo tests fail with certificate errors after an Ergo upgrade, delete
`target/ergo/ca.pem` and rerun `scripts/ergo-test.sh setup`.

The bouncer tests run hirc through ZNC (with its playback module) and soju,
each in front of a test Ergo. Both bouncers come from the flox environment
(run the tests inside `flox activate`), which installs them on aarch64-darwin
only: the bouncer tests do not run on other systems.
Add `-- --ignored` to re-record the ZNC and soju transcripts in
`crates/hirc-core/tests/data/`, which the unit tests read.

## Snapshot mode

For reviewing the UI without a server. It runs the real app with canned data,
drives it with a script and saves screenshots. Nothing touches the network.
Two renderers share one fixture and script format:

- Window mode (default): opens the real window and captures it with
  `screencapture`. The screen must be unlocked.
- Offscreen mode (`HIRC_OFFSCREEN=1`): no window and no AppKit app. gpui's
  headless test context draws with Metal into a texture, so it works with no
  window server or unlocked screen (a Metal device is still needed).

```sh
cargo build -p hirc --features snapshot
HIRC_OFFSCREEN=1 \
HIRC_FIXTURE=crates/hirc/fixtures/demo.toml \
HIRC_SCRIPT="window:2;click:rust;key:i;type:hello;shot:typing.png;key:enter" \
HIRC_SCREENSHOT=out.png \
    target/debug/hirc
```

| Variable | Effect |
|---|---|
| `HIRC_FIXTURE=<file.toml>` | Canned servers and lines; enables snapshot mode. One `[[server]]` table per network (`name`, `nick`, optional `echo_message`, `lines` as raw IRC lines, optionally with an `@time=` tag; optional `chathistory`, `read_marker` and `history_page_size` for a server with history, and `[[server.history]]` tables of made-up history per target: `target`, `start`, `count`, optional `nicks` and `events`), plus an optional top-level `base_time`. See `crates/hirc/fixtures/demo.toml` and `crates/hirc/fixtures/history.toml`. |
| `HIRC_SCRIPT="step;step"` | Steps, below. |
| `HIRC_SCREENSHOT=<out.png>` | Final image, taken after the script. |
| `HIRC_OFFSCREEN=1` | Offscreen mode. Exits 0 when done; on failure prints `snapshot: <reason>` and exits 1. |
| `HIRC_SIZE=WxH` | Logical size (default `1200x800`). |
| `HIRC_SCALE=<f>` | Device scale for offscreen output (default `2`). gpui's headless window is fixed at 2x; `1` downsamples that, other values are an error. |
| `HIRC_THEME=<name>` | Overrides the config's `theme` for this run; a missing theme exits 1. |

Steps are separated by `;`. Each is followed by a few frames. Offscreen runs
use a simulated clock, so `wait` costs no real time.

| Step | Effect |
|---|---|
| `window:N` | Go to window N. |
| `key:<ks>` | A keystroke through the normal key path, so vim modes apply: `key:escape`, `key:ctrl-d`, `key:alt-2`, `key:enter`. `cmd+k` is accepted for `cmd-k`. |
| `type:<text>` | Insert text (may contain `:`). Only inserts in Insert mode, so use `key:i` first when needed. |
| `wait:<ms>` | Advance the simulated clock (offscreen) or sleep (window). |
| `shot:<png>` | Save an image now. |
| `click:<Label>` | Click the first sidebar row whose label contains `<Label>`, ignoring case. No match prints `snapshot: no click target <Label>` and continues. |
| `at:x,y` | Primary mouse down and up at logical (x, y). |
| `hover:x,y` | Mouse move to (x, y). |
| `scroll:<px>` | Scroll wheel over the buffer view; negative scrolls down. |

An unknown step prints `snapshot: unknown step <s>` and continues.

Fixture runs never read or write the layout file. Theme and font still come
from the normal config dir.

`crates/hirc/fixtures/history.toml` has a fake server with history. The run below saves the history states: the "new" divider at the server's read marker, "loading older messages" while a page is on its way (`delay:` holds the page back), "start of history", and replayed joins, parts and nick changes:

    HIRC_FIXTURE=crates/hirc/fixtures/history.toml HIRC_OFFSCREEN=1 \
    HIRC_SCRIPT="window:2;shot:target/history-review/1-divider.png;delay:1500;scroll:5000;wait:100;shot:target/history-review/2-loading.png;wait:1600;delay:0;scroll:5000;wait:200;scroll:5000;wait:200;scroll:5000;wait:200;scroll:5000;wait:200;scroll:5000;wait:200;shot:target/history-review/3-start.png;window:3;shot:target/history-review/4-events.png" \
    cargo run -p hirc --features snapshot

The offscreen smoke test needs a Metal device and runs the real binary (AppKit
wants the process main thread), so it is ignored by default:
`cargo test -p hirc --features snapshot --test offscreen -- --ignored`

## Releases

Every push to `main` runs CI, and a green run on `main` may cut a release.
semantic-release reads the Conventional Commits since the last tag:
- `fix:` is a patch;
- `feat:` is a minor;
- `!` or a `BREAKING CHANGE` footer is a major.

The rest (`chore:`, `docs:`, `ci:`, `build:` and so on) release nothing.

A release:
1. stamps the version (`scripts/set-version.sh`);
2. tags `vX.Y.Z`;
3. builds the macOS app and the Linux binary;
4. publishes both, with SHA-256 sums.

To run it by hand, use Actions → Release → Run workflow.

`scripts/bundle-macos.sh [--no-install] [dir]` builds `hirc.app`. With no
flag it installs into `/Applications` (or `dir`); `--no-install` leaves it in
`target/release`.
