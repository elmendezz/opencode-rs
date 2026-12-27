# opencode-rs

Native Rust CLI for running [OpenCode](https://github.com/sst/opencode) on Android/Termux with
fail-closed proxy rotation, automatic `continue` recovery, IP-health checks, and Android boot
integration.

> **Honest scope:** OpenCode's engine is a large TypeScript/Bun program. `opencode-rs` is a native
> Rust **CLI wrapper/supervisor** around the real OpenCode CLI already installed by
> [OpenTermuxCode](https://github.com/elmendezz/OpenTermuxCode). It does not reimplement the LLM
> agent. All ordinary subcommands (`run`, `session`, `serve`, `models`, ...) are delegated to the
> real `opencode` binary. The Rust layer adds the networking, recovery, probing and boot behavior
> described below.

## Features

- **Static native binary** (std-only Rust, no runtime, no shebang) for Termux `armv7l` and `aarch64`.
- **Fail-closed proxy env**: sets `HTTP(S)_PROXY`, `ALL_PROXY` (upper/lower), `NODE_USE_ENV_PROXY=1`,
  `NO_PROXY`, and the Bun/Node TLS cipher order that free models require on `armv7` Node.
- **Supervised `run`**: forces JSON streaming internally, detects `FreeUsageLimitError` (HTTP 429),
  timeouts or stream cuts, rotates IP, verifies the new IP with a probe chat, then sends
  `continue` to the same session until the stream resumes and finishes.
- **IP probe chat**: after each rotation a dedicated chat (`responde ok` by default, persisted
  session) is used to verify that the new exit IP can actually reach the free model. If the probe
  gets no text, it rotates again. When it answers OK, the chat is archived, the next probe starts a
  fresh chat, and the archived chat is scheduled for deletion 12 hours later by a detached worker
  (`opencode-rs cleanup` also runs due deletions on every start, so a reboot does not lose them).
- **Manual IP control**: `opencode-rs ip status` / `opencode-rs ip next`.
- **Android boot**: `opencode-rs install-boot` writes a Termux:Boot script that starts the proxy
  pool and the OpenCode server on boot (no `/usr/bin/env` dependency, which is what breaks
  `#!/usr/bin/env bash` shims under Termux:Boot).

## Requirements

- Termux with [OpenTermuxCode](https://github.com/elmendezz/OpenTermuxCode) installed
  (`~/.local/share/opentermuxcode/scripts/{pool.sh,warp-start.sh}` and the real `opencode` at
  `$PREFIX/bin/opencode`).
- [Termux:Boot](https://f-droid.org/packages/com.termux.boot/) app opened once after install (so
  Android runs `~/.termux/boot/*`).

## Install

Download the release asset for your ABI and put it on `PATH`:

```sh
# armv7l (many Moto E/G phones)
curl -L -o $PREFIX/bin/opencode-rs \
  https://github.com/elmendezz/opencode-rs/releases/latest/download/opencode-rs-armv7-linux-androideabi
# aarch64
curl -L -o $PREFIX/bin/opencode-rs \
  https://github.com/elmendezz/opencode-rs/releases/latest/download/opencode-rs-aarch64-linux-android
chmod +x $PREFIX/bin/opencode-rs
```

Optionally replace the old `opencode` shim with the Rust binary (a backup of the previous shim is
kept):

```sh
opencode-rs install-boot        # boot script + moves legacy opentermuxcode.sh to .bak
install -m 700 "$(command -v opencode-rs)" "$PREFIX/bin/opencode-rs"
# optional: make `opencode` itself launch the Rust supervisor
mv "$HOME/.local/bin/opencode" "$HOME/.local/bin/opencode-legacy" 2>/dev/null || true
ln -sf "$PREFIX/bin/opencode-rs" "$HOME/.local/bin/opencode"
```

Then test boot behavior without rebooting:

```sh
opencode-rs boot
```

## Usage

```text
opencode-rs run [OpenCode run flags] [message...]
opencode-rs probe [--prompt "responde ok"] [--timeout 180] [--max-switches N]
opencode-rs ip status|next
opencode-rs cleanup [--worker]
opencode-rs boot
opencode-rs install-boot [--no-backup]
opencode-rs help | --rs-help
opencode-rs --rs-version
opencode-rs <anything else>     # delegated to the real OpenCode binary
```

Examples:

```sh
opencode-rs run "explica este repo"
opencode-rs run --session ses_abc123 "continua la tarea"
opencode-rs run --format json "responde ok"
opencode-rs ip next
opencode-rs probe --prompt "responde ok" --max-switches 4
```

### How recovery works

1. `opencode-rs run` launches OpenCode in `--standalone` mode with an isolated config directory
   (`$DEST/run/opencode-rs/config/opencode.json = {}`) so the OpenTermuxCode retry plugin cannot
   rotate IPs in parallel. This requires the message/session to run as a private standalone
   instance (normal when no `--server` is given).
2. It reads the JSONL event stream, prints only text events in human mode (raw JSON with
   `--format json`), and records the `sessionID`.
3. On free-limit (`provider.free-limit` / `FreeUsageLimitError` / HTTP 429) it kills the child,
   rotates with `pool.sh next`, and probes the new IP with the dedicated probe chat until a
   non-empty text event arrives. Every failed probe rotates again.
4. It resumes the original session with `continue`, preserving `--model`, `--agent`, `--auto`,
   `--thinking`, `--server`, etc. If the stream cuts again, it sends `continue` again.
5. On an ordinary cut (timeout, EOF, non-zero exit) without a free-limit error it sends
   `continue` directly; if `continue` then hits a free limit, the rotation+probe path runs next.

### Environment variables

| Variable | Default | Purpose |
|---|---|---|
| `OUC_WARP_DEST` / `OPENCODE_RS_DEST` | `~/.local/share/opentermuxcode` | OpenTermuxCode runtime dir (`scripts/pool.sh`, `logs/`, `run/`) |
| `OUC_WARP_PROXY` / `OPENCODE_RS_PROXY` | `http://127.0.0.1:8789` | Fail-closed proxy URL |
| `OPENCODE_RS_REAL` / `OTC_REAL_BIN` | auto-detected | Real OpenCode binary |
| `OPENCODE_RS_PROBE_PROMPT` | `responde ok` | Probe message |
| `OPENCODE_RS_PROBE_SESSION` | persisted in `$DEST/run/opencode-rs/probe-session` | Dedicated probe chat ID |
| `OPENCODE_RS_DELETE_HOURS` | `12` | Hours after archiving before the probe chat is deleted |
| `OPENCODE_RS_IDLE_TIMEOUT` | `180` | Seconds without events before treating a run as cut |
| `OPENCODE_RS_PROBE_TIMEOUT` | `180` | Seconds without events before a probe fails |
| `OPENCODE_RS_SWITCH_TIMEOUT` | `260` | Seconds allowed for `pool.sh next` |
| `OPENCODE_RS_MAX_CONTINUES` | `20` (`0` = unlimited) | Max automatic `continue` attempts |
| `OPENCODE_RS_MAX_SWITCHES` | `0` (unlimited) | Max IP switches per recovery |

Flags `--probe-session`, `--probe-prompt`, `--max-continues` are accepted by `run` and stripped
before calling OpenCode.

### Logs and state

- `$DEST/logs/opencode-rs.log` — wrapper activity log.
- `$DEST/logs/boot.log` — boot output.
- `$DEST/run/opencode-rs/probe-session` — persisted probe chat ID (removed after an OK probe is archived).
- `$DEST/run/opencode-rs/deletion-queue` — `<due_epoch>\t<session_id>` entries awaiting the 12h deletion.
- `$DEST/run/opencode-rs/config/` — isolated OpenCode config for supervised runs/probes.

## Build from source

```sh
cargo build --release
```

Cross-compile (Linux/macOS or Windows with NDK + `rustup target add armv7-linux-androideabi aarch64-linux-android`):

```sh
export NDK=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin
CC_armv7_linux_androideabi=$NDK/armv7a-linux-androideabi24-clang \
CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER=$NDK/armv7a-linux-androideabi24-clang \
AR_armv7_linux_androideabi=$NDK/llvm-ar cargo build --release --target armv7-linux-androideabi
```

## License

MIT — see [LICENSE](LICENSE). OpenCode and OpenTermuxCode are separate projects by their authors.
