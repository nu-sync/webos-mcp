# webos-mcp

Let an AI agent see and navigate your LG webOS TV.

`webos-mcp` is a small [Model Context Protocol](https://modelcontextprotocol.io) server written in Rust. It runs on your computer, talks to one TV you have paired, and lets an agent take screenshots, send remote buttons, and record short screen clips. The agent looks at the screen, decides what to do, and looks again.

> **Status: early.** The full loop has been tested on one rooted TV from macOS. Windows, Linux, and other TV models are unverified. See [verification status](docs/verification.md) for what has and has not been tested.

## Tools

| Tool | Purpose |
| --- | --- |
| `tv_connect` | Open a session with the paired TV and report whether screenshots are available. |
| `tv_observe` | Take a fresh screenshot and return an `observation_id` for the next action, with the TV's `foreground_app` and `power_state`. |
| `tv_press` | Press a remote button: `UP`, `DOWN`, `LEFT`, `RIGHT`, `ENTER`, `BACK`, or `HOME`. |
| `tv_launch` | Launch an app by its app ID. |
| `tv_record_clip` | Start, check, or stop a short silent screen recording and get a local MP4. |
| `tv_acknowledge_delivery` | Clear the block left by a button whose delivery could not be confirmed, after a fresh look at the TV. Never resends it. |
| `tv_disconnect` | Close the session and confirm cleanup. |
| `tv_metrics` | Report local timing and outcome counts for the tools above. |

## Requirements

- An LG webOS TV on a network your computer can reach.
- Rust, to build the server.
- For screenshots: a rooted TV with SSH already enabled, and its host key already in your `known_hosts`. Without this, `tv_connect` still works but reports that visual capture is unavailable, and actions stay blocked.

`webos-mcp` never roots a TV, enables SSH, installs software, or changes TV settings. It does not scan your network; you give it the TV's address.

## Quick start

**1. Build**

```sh
cargo build --release
```

**2. Pair with the TV**

```sh
./target/release/webos-mcp setup
```

Setup asks for:

- **The TV's IP address**, from the TV's network settings.
- **The TV's TLS certificate fingerprint** (SHA-256). Get it through a channel you already trust, not only from the same unauthenticated connection. If you have a verified SSH session on a rooted TV, one way is to run this on the TV:

  ```sh
  openssl s_client -connect 127.0.0.1:3001 </dev/null 2>/dev/null | openssl x509 -noout -fingerprint -sha256
  ```

- **Optional SSH details for screenshots**: user, port, agent socket or pipe, and public key file. Press Enter at the agent prompt to use `SSH_AUTH_SOCK` from the server's environment each time it connects; a saved path that stops working also falls back to it.

Approve the pairing prompt on the TV. Credentials are saved in your operating system's credential store.

**3. Add it to your MCP client**

Point the client at the release binary, with no arguments. It speaks MCP over stdio.

```json
{
  "mcpServers": {
    "webos": { "command": "/path/to/webos-mcp/target/release/webos-mcp" }
  }
}
```

On Windows the binary is `webos-mcp.exe`.

## Screen recording

Recording is optional. On a supported rooted TV, provision compatible
[Hyperion webOS release files](https://github.com/webosbrew/hyperion-webos/releases)
(`hyperion-webos` and `libhalgal_backend.so`) in the private TV directory
`/media/developer/webos-mcp-recorder`. The binary must be executable.
The TV also needs Node.js, `timeout`, `flock`, GStreamer with a working
`v4l2h264enc` encoder, and temporary disk space (up to about 830 MB per clip).
Use trusted SSH setup as for screenshots.

After connecting, call `tv_record_clip` with
`{"action":"start","profile":"balanced","timeout_seconds":5}`. Keep the
returned `recording_id` and pass it to `{"action":"status","recording_id":"..."}`
or `{"action":"stop","recording_id":"..."}`. The timeout also stops and
finalizes the recording automatically. While it records, the ordinary
observation and navigation tools are available.

`balanced` targets 1280×720 at 30 fps. `smooth` targets 640×360 at 60 fps.
The actual capture rate varies with the TV and its workload. Successful
completion returns the measured rate, the largest gap between captured frames,
and an absolute path to a silent MP4 in the computer's per-user application
data directory. Clips capture the webOS interface. Audio and separate playback
layers are outside the recording profile.

## How an agent uses it

1. Call `tv_connect`, then `tv_observe`.
2. Look at the image. Pass its `observation_id` to `tv_press` or `tv_launch`.
3. The action returns a new screenshot and a new ID. Use that ID for the next action.
4. Call `tv_disconnect` when done.

For example, `tv_press` with `{ "button": "RIGHT", "observation_id": "<latest ID>" }`.

Keep one server process and one session open while navigating.

Every observation, including the one attached to an action, also reports `foreground_app` (the webOS app ID in front, such as `com.webos.app.hdmi1`) and `power_state` (such as `Active` or `Screen Saver`). HDMI inputs and protected video capture as black, so when `all_black` is true, read `foreground_app` before concluding which app is showing. Either field is `null` when the TV did not report it or did not answer within two seconds; the screenshot and ID are still valid. They are read over the SSH capture connection and are the TV's own report, not proof of what the panel shows.

## From a terminal

The same tools run from the command line, through the same handlers the MCP server uses. This is for trying things out and for end-to-end tests; the safety rules below apply unchanged.

```sh
webos-mcp session --image-dir ./shots \
  -c tv_connect \
  -c tv_observe \
  -c 'tv_press --button RIGHT --observation-id latest' \
  -c tv_disconnect
```

- `session` runs calls in order against one connection and prints one JSON line per call: `{"tool": ..., "result": ...}`, where `result` is the tool result an MCP client would receive. Without `-c` it reads calls from stdin, one per line.
- Options are the tool's input properties: `wait_ms` becomes `--wait-ms`. `webos-mcp call tv_press --help` lists them.
- `latest` stands for the observation ID of the most recent result in the session, since a script cannot know it in advance. The server still checks the ID it receives.
- Screenshots are saved to `--image-dir` (an existing directory; files are private on Unix) and reported by type, size, and path. Without it, only type and size are reported.
- A session stops at the first failed call so a script never acts on top of a failure; `--keep-going` continues. The exit status is nonzero if any call failed or cleanup was unconfirmed. The session is disconnected when the calls end.
- `call` runs a single tool in a fresh, disconnected server, as in `webos-mcp call tv_metrics`.
- Ctrl-C cancels the call in flight and disconnects before exiting with status 130. An action cut off mid-send stays blocked as unresolved, as it would for an MCP client.

Two differences from MCP remain: a malformed call is rejected by the argument parser with a message on stderr instead of an MCP protocol error, and calls run one at a time.

## Safety rules

A TV is a shared screen, and a repeated button press can do the wrong thing. The server is strict about this:

- **Look before you act.** Every action needs the ID from the latest screenshot. An old ID is rejected before anything is sent.
- **No automatic retries.** If the server cannot tell whether a button press reached the TV, it blocks further actions, even after reconnecting, rather than risk sending it twice. An agent can lift that block with `tv_acknowledge_delivery`, but only with the ID of a screenshot it took in the same session while blocked, and only once 30 seconds have passed since the button was sent. The button is never resent, and a new screenshot is required before the next action. You can also lift it yourself at any time: look at the TV, then run `webos-mcp acknowledge-delivery` in a terminal with no session connected.
- **Sent is not the same as applied.** `delivery: sent` means the message left your computer. Check the screenshot to see what the TV did.
- **A failed screenshot never returns an old image.** If the screenshot after an action fails, do not repeat the action; call `tv_observe`.
- **A new screenshot does not mean the screen has settled.** `ui_settled` is always `unknown`.

Screenshots may leave out video, HDMI inputs, and protected content. If your agent uses a remote model, screenshots leave your machine.

The full contract, including timing options such as `wait_ms` and `change_timeout_ms`, is in [SPEC.md](SPEC.md#mcp-tools).

## Configuration

Set these in the MCP server's environment before it starts.

| Variable | Effect |
| --- | --- |
| `WEBOS_MCP_LOSSLESS=1` | Capture lossless PNG. By default the TV captures JPEG for speed and the server returns that JPEG unchanged, after decoding it once to validate it. |
| `WEBOS_MCP_METRICS=0` | Turn off metrics collection. |
| `WEBOS_MCP_DIAGNOSTICS=1` | Print connection-stage diagnostics to stderr. |

Metrics stay in memory on your computer. They hold operation names, counts, durations, and outcomes, and never screen content, device identifiers, or button names.

## Commands

| Command | What it does |
| --- | --- |
| `webos-mcp setup` | Pair with a TV and save credentials. |
| `webos-mcp setup --re-pair` | Ask the TV for a new authorization. |
| `webos-mcp remove` | Delete local credentials. This does not revoke the authorization on the TV. |
| `webos-mcp use-local-file` | Move an existing pairing into a private, unencrypted local file. |
| `webos-mcp call <tool>` / `webos-mcp session` | Run the MCP tools from a terminal; see [From a terminal](#from-a-terminal). |
| `webos-mcp acknowledge-delivery` | After you have checked the TV, clear a block left by an action whose delivery could not be confirmed. Asks for typed confirmation and never resends the action. |

The local file avoids repeated credential-store prompts, but anyone who can read that file, including backups, can read the TV address and pairing key. On Unix the file is readable only by you; Windows permissions have not been verified. The server never falls back to plaintext on its own.

Your operating system may ask you to unlock or approve credential access, especially after you rebuild the binary.

If `tv_disconnect` reports that cleanup could not be confirmed, the session stays closed to new work on purpose. Restart the MCP server to release it; the error says so.

## Development

These checks contact no TV and no credential store. They include connected journeys through both MCP and the command line against a simulated TV ([tests/e2e_simulated.rs](tests/e2e_simulated.rs)):

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

The session lifecycle is also model-checked with TLA+; see [statechart/README.md](statechart/README.md). CI additionally runs `cargo deny check` against [deny.toml](deny.toml) for advisories, licenses, and sources.

Tests named `tests/live_*.rs` are ignored by default because they contact, and in some cases control, the configured TV. Read a test before running it. Those that save screenshots need `WEBOS_MCP_EVIDENCE_DIR` set to a private directory outside this repository. For example, this one connects, reports connect timings, and disconnects without pressing anything:

```sh
cargo test --release --test live_connect_stages -- --ignored --nocapture
```

`live_observe` is also read-only: it captures screenshots into `WEBOS_MCP_EVIDENCE_DIR` without pressing anything, and can alternate with another server binary named by `WEBOS_MCP_BASELINE_BIN` for `WEBOS_MCP_OBSERVE_ROUNDS` rounds.

### Investigating a connection timeout

On a rooted Linux TV with Python 3 and trusted root SSH access, run the following **before** the connection attempt. It starts a bounded TV-side capture, then runs a read-only CLI connect, metrics, and disconnect session. Use the current release binary, not an older installed copy.

```sh
mkdir -p -m 700 ~/private-webos-evidence
python3 scripts/trace-connect.py --evidence-dir ~/private-webos-evidence \
  --ssh root@TV_ADDRESS --interface tailscale0 --binary target/release/webos-mcp
```

Pass `--identity PATH` and repeat `--ssh-option KEY=VALUE` if needed for the existing trusted SSH configuration. The command prints the private run directory. `session.jsonl` contains the tool results and stage metrics; `tv-tcp.jsonl` contains timestamps, directions, ports, TCP flags, sequence numbers, and payload lengths for port 3001, but no packet payloads or IP addresses. The capture includes other port-3001 connections on that interface during the run. Treat the evidence as private. A nonzero exit or an error file means the trace may be incomplete; the remote capture ends after 30 seconds even if SSH disconnects.

This captures a dedicated CLI attempt, not arbitrary MCP calls. It can show whether handshake bytes reached or left the TV, but cannot prove they reached the Mac; a simultaneous Mac-side packet capture requires packet-capture permission. An unsuccessful SSH setup, an offline TV, or traffic using another interface will leave that side unobserved.

For normal MCP use, `scripts/mcp-trace.py` is an opt-in stdio wrapper around the server. It uses the same `--evidence-dir`, `--ssh`, `--ssh-option`, `--identity`, `--interface`, and `--binary` arguments. While the server runs, the wrapper keeps up to 2,048 TV-side packet headers in memory and saves them with a timestamp and capture status only when a `tv_connect` response reports a TLS handshake timeout. It reconnects its SSH capture when it ends and does not delay or retry TV calls. If capture is unavailable or not ready, the event records that limitation; an empty trace does not prove that no packets arrived. The SSH connection itself can affect network idle behavior. The wrapper requires Python 3 and Unix signal support. Configure your MCP client to start the wrapper in place of the server and restart that client to apply the change.

More reading:

- [SPEC.md](SPEC.md): scope, tool contracts, and security boundaries.
- [docs/verification.md](docs/verification.md): what has been tested, and how.
- [AGENTS.md](AGENTS.md): guidance for contributors and coding agents.

## License

[MIT](LICENSE)
