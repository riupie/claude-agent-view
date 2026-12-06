# claude-agent-view

A local kanban web UI for [Claude Code](https://code.claude.com) sessions — like `claude agents`, in your browser.
One static binary, no runtime dependencies, loopback only.

Columns: **Needs input · Working · Failed · Completed · Interactive · History**. Cards show the session name,
its latest one-line status, project, age and context used (tokens the latest turn sent: how full the window is). Click a card to open a drawer with the transcript and actions.

## Features

- Live board of background and interactive sessions, refreshed every 3 s (every 30 s while the tab is hidden)
- Tab title shows how many sessions need input; a desktop notification fires when one newly needs input, completes or fails, while the tab is in the background (grant permission on first click)
- Full history of past sessions from `~/.claude/projects/*/*.jsonl`
- Transcript peek (text, tool calls `⏺`, tool results `⎿`; long tool calls and results fold to one line, click to expand, up to 20k chars), follows output while scrolled to the bottom; new messages are appended, so a refresh never clears your text selection
- **Dispatch** a new background agent in any known working directory (`claude --bg`)
- **Reply** to a session — resumes it in the background (`claude --bg --resume <id>`)
- **Answer questions** from the drawer: when a background session is waiting on a multiple-choice question, the card shows the question and the drawer shows each option as a checkbox (any number per question); type an optional note or your own answer below, and **Send answers** delivers them as a reply
- **Model and thinking-level pickers** for dispatch and reply (`--model` fable/opus/sonnet/haiku, `--effort` low/medium/high/xhigh/max, or CLI defaults); every card shows the model and effort the session last ran with
- **Stop** / **Remove** background sessions (`claude stop` / `claude rm`)
- **Copy** the `claude attach <id>` / `claude --resume <id>` command
- **Trash** a transcript (moved, never deleted)
- **Default working directory**: ☆ next to the cwd picker pins the current one; it is listed first and preselected (per browser)
- **Tags** on any session: free-form labels shown on cards, matched by the `/` filter, autocompleted from tags in use; stored in `~/.claude/sessions-ui-tags.json` (transcripts are never modified)
- Keyboard: `j`/`k` move · `Enter` open · `Esc` close · `/` filter · `n` new agent · `r` reply · `l` add tag · `t` dark/light theme (follows the OS until toggled) · `/` at the start of a prompt or reply lists skills (Tab/Enter inserts)

## Install

Requires the `claude` CLI on `PATH` (tested with Claude Code 2.1.337).

**Install script** (Linux amd64/arm64, macOS Apple Silicon): detects your platform, verifies the sha256
and installs the latest release to `~/.local/bin`. No sudo.

```bash
curl -fsSL https://raw.githubusercontent.com/riupie/claude-agent-view/main/install.sh | sh
```

Or download it, read it, then run it:

```bash
curl -fsSLO https://raw.githubusercontent.com/riupie/claude-agent-view/main/install.sh && sh install.sh
```

| Variable | Default | Purpose |
|---|---|---|
| `VERSION` | latest release | Pin a version, e.g. `VERSION=v0.1.0 sh install.sh` |
| `INSTALL_DIR` | `~/.local/bin` | Install location (must be writable) |
| `REPO_URL` | this repo | Install from a fork or mirror |

Re-run to upgrade. Archives and `.sha256` files for each platform are also on the
[Releases](https://github.com/riupie/claude-agent-view/releases) page. The macOS binary is not signed or
notarized; the script clears the quarantine flag, but for a manual download run
`xattr -d com.apple.quarantine ~/.local/bin/claude-sessions-ui`.

**With a Rust toolchain:**

```bash
cargo build --release
install -m 755 target/release/claude-sessions-ui ~/.local/bin/
```

**Without Rust on the host** — static musl binary via Podman (or Docker):

```bash
podman run --rm -v "$PWD":/src:Z -w /src docker.io/library/rust:alpine \
  sh -c 'apk add -q musl-dev && cargo build --release'
install -m 755 target/release/claude-sessions-ui ~/.local/bin/
```

The musl build is fully static (~1 MB) and runs on any x86-64 Linux. The HTML page is embedded in the binary.

## Usage

```bash
claude-sessions-ui start          # run in the background; prints http://localhost:8765/#<token> — open that URL
claude-sessions-ui status         # running? prints the URL again
claude-sessions-ui restart        # new token, picks up a reinstalled binary
claude-sessions-ui stop
claude-sessions-ui start 9000     # custom port (also: restart 9000)
claude-sessions-ui [port]         # foreground, Ctrl+C to quit
```

`start` keeps its pid, port and token in `~/.claude/sessions-ui.json` and logs to `~/.claude/sessions-ui.log`
(both mode 0600). It does not survive a reboot or logout.

Binds `127.0.0.1` and `[::1]` only — never `0.0.0.0`.

## How it works

| Data | Source |
|---|---|
| Live sessions, state, kind | `claude agents --json --all` (cached 2 s) |
| One-line status of background jobs | `~/.claude/jobs/<id>/state.json` → `detail` |
| History, titles, transcripts, context and output tokens | `~/.claude/projects/<project>/<session>.jsonl` |

All actions shell out to the `claude` CLI with an argument vector (no shell).

**Trash** moves `<session>.jsonl` (and its sibling subagent directory, if any) to
`~/.claude/session-trash/<project>/<session>.<unix-epoch>.jsonl`. Restore by moving it back.
Trash is refused while the session is busy.

## Security

It reads your transcripts and can start Claude sessions, so it is locked to your machine:

- Listens on loopback only.
- Rejects any request whose `Host` header is not `localhost`, `127.0.0.1` or `[::1]` on the configured port
  (blocks DNS-rebinding from web pages).
- Every `/api/` request must carry a random per-launch token (printed at startup in the URL fragment) in an
  `X-CSUI` header. Other local users/processes cannot read transcripts or start sessions without it, and the
  custom header forces a CORS preflight that is never granted, so other sites cannot either.
- Responses forbid framing (clickjacking) and restrict the page to talking to this server (CSP).
- Session ids must be UUIDs, background ids 8 hex chars; dispatch only into working directories that already
  appear in your sessions.

The token changes on every launch; anyone who can read the process's stdout (or your browser history) can use it.

## Caveats

- The status line reads Claude Code's internal job state file; it may break on a CLI update (the rest keeps working).
- Replying to a session that is still running may start a copy rather than continue it — the CLI's output is shown.
- Context is the latest turn's input including cache; output tokens are summed over the session. Neither is billed usage.
- Don't trash the session you are currently typing in.

## Development

```bash
cargo test                  # validators and transcript parsing
node tests/md.test.mjs      # transcript Markdown renderer
node tests/slash.test.mjs   # "/" menu filter
```

Source: `src/main.rs` (server), `src/index.html` (UI, embedded via `include_str!`).

### Releasing

CI (`.github/workflows/release.yml`) runs `cargo test` on every push and PR. Pushing a `v*` tag also builds
the three binaries and publishes a GitHub release with `.tar.gz` archives and `.sha256` checksums:

```bash
git tag v0.1.0 && git push origin v0.1.0
```

Keep `version` in `Cargo.toml` in step with the tag (not enforced).
