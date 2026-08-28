# Contributing

日本語版: [CONTRIBUTING.ja.md](CONTRIBUTING.ja.md)

Neither agent's IDE protocol is published, so most of what follows was worked
out by observation. It is written down here so that when a CLI update breaks
something, the next person can tell *what* broke rather than starting over.

## Build and test

```bash
cd server
cargo test          # unit + end-to-end
cargo build --release
cargo install --path .
```

The end-to-end tests spawn the real binary and stand in for the CLIs. They need
to listen on `127.0.0.1` and bind a Unix socket, so they fail inside sandboxes
that forbid either — run them from a normal shell.

They isolate `CLAUDE_CONFIG_DIR` and `CODEX_HOME` under `/tmp/zsb-<pid>-<label>`,
so a test never touches your own agents. The short path is deliberate: a Unix
socket path has to fit in about 100 bytes, and macOS's `$TMPDIR` does not.

The WASM extension is compiled by Zed itself. To check it independently:

```bash
cd extension
cargo build --target wasm32-wasip1
```

## Why a language server

Zed's extension API can neither read the selection nor register a command. All
it offers is languages, debuggers, themes, icon themes, snippets, and MCP
servers.

So the extension **registers a language server**. Zed sends
`textDocument/codeAction` with a range whenever the selection moves, and that is
where the selection comes from. The send button works the same way: it is a code
action, and choosing it comes back as `workspace/executeCommand`.

Nothing starts until `initialize` arrives: the workspace to serve and whether to
take Codex's socket both come from that request. Command-line arguments are a
fallback only, because **Zed discards an extension's arguments as soon as
`binary.path` is set in settings.json** — which is exactly the setup most people
end up with. Anything that matters has to travel in `initializationOptions`.

```
┌──────────────┐   LSP (stdio)    ┌──────────────────────┐
│     Zed      │ ───────────────> │ zed-selection-bridge │
└──────────────┘                  └──┬────────────────┬──┘
                        WebSocket ───┘                └─── Unix socket
                  ~/.claude/ide/<port>.lock      ~/.codex/ipc/ipc.sock
                              │                         │
                    ┌─────────▼────────┐      ┌─────────▼────────┐
                    │  claude in a     │      │  codex in a      │
                    │  terminal        │      │  terminal        │
                    └──────────────────┘      └──────────────────┘
```

## Layout

| File | Role |
|---|---|
| `extension/` | The Zed extension (WASM). Starts the binary, nothing more |
| `server/src/lsp.rs` | The Zed side: selection capture and code actions |
| `server/src/editor.rs` | The editor state both agents read from |
| `server/src/text.rs` | Position and path arithmetic (UTF-16 offsets, URIs) |
| `server/src/guard.rs` | A counter that survives a panicking thread |
| `server/src/bridge.rs` | Claude Code: lock file, listeners, client registry |
| `server/src/mcp.rs` | Claude Code: the MCP conversation, behind an `IdeState` trait so it tests without sockets |
| `server/src/ws.rs` | WebSocket implementation (RFC 6455) |
| `server/src/hash.rs` | SHA-1, Base64, UUID v4 |
| `server/src/codex/table.rs` | Every Codex routing decision, with no sockets — so it is all unit-tested |
| `server/src/codex/broker.rs` | The sockets around that table |
| `server/src/codex/client.rs` | Registering and serving `ide-context` |
| `server/src/codex/protocol.rs` | Envelopes and the `ide-context` payload |
| `server/src/codex/frame.rs` | Framing (u32 LE length + JSON) |
| `tools/probe_codex_ipc.py` | Stands in for `codex-tui` to see what owns the socket |

The only dependencies are `serde` and `serde_json`. WebSocket, SHA-1, Base64 and
UUID are hand-written to keep it that way; each has known-answer tests.

## The Claude Code protocol

| Item | Detail |
|---|---|
| Lock file | `~/.claude/ide/<port>.lock` (dir 0700 / file 0600) |
| Contents | `pid` / `workspaceFolders` / `ideName` / `transport` / `authToken` |
| Auth header | `x-claude-code-ide-authorization` |
| Subprotocol | `Sec-WebSocket-Protocol: mcp` **must be echoed** or the CLI drops the connection |
| Handshake | `initialize` → `notifications/initialized` → `ide_connected` → `tools/list` → `prompts/list` |
| Tool list | An empty `tools/list` gets the connection dropped |
| Listener | Both IPv4 and IPv6 loopback (`localhost` may resolve to `::1`) |
| Live selection | `selection_changed` notification |
| Explicit send | `at_mentioned` notification, `{filePath, lineStart, lineEnd}`, zero-based |

### Tools we advertise

Zed talks to us as a *client*, so anything only Zed knows is out of reach. Every
tool the CLI expects is still advertised — an empty list gets the connection
dropped — but the ones we cannot serve return an MCP error instead of a
plausible answer. Replying "no diagnostics" or "not dirty" would be a lie the
CLI then acts on.

| Tool | Behaviour |
|---|---|
| `getCurrentSelection` | Where the caret is now, even if that is an empty range |
| `getLatestSelection` | The last non-empty selection, which outlives cursor movement |
| `getWorkspaceFolders` | The worktree Zed passed us |
| `getOpenEditors` | The documents Zed opened with us |
| `getDiagnostics`, `checkDocumentDirty` | `isError` — not reachable from a language server |
| `openFile`, `openDiff`, `closeAllDiffTabs`, `saveDocument` | `isError` — not supported |

## The Codex protocol

Codex works the other way round, so the same approach does not apply twice.

| | Claude Code | Codex |
|---|---|---|
| Transport | TCP WebSocket, port in a lock file | Unix socket, one of two paths |
| Framing | JSON-RPC / MCP | little-endian u32 length, then JSON |
| Direction | the IDE **pushes** | the CLI **pulls**, per message |
| Auth | mandatory token | none; file permissions only |
| Coexistence | one lock file per port | **one socket, one owner** |

The socket lives at `$CODEX_HOME/ipc/ipc.sock` (`~/.codex/ipc/ipc.sock`) and it
is a **router**: clients register, and when a request arrives the router asks
each of them "can you serve this?" and forwards it to the first one that says
yes.

That path is not always usable. A Unix socket path has to fit in `sun_path` —
104 bytes on macOS, NUL included — and a `CODEX_HOME` such as the per-account
one Orca hands out under `~/Library/Application Support` blows past it. Codex
then falls back to `{temp dir}/codex-ipc/ipc-{uid}.sock`, so we try the same
two paths in the same order. Binding only the first one leaves Codex talking to
an address nobody is listening on.

The Codex CLI can only be a client — it has no routing code — so if nothing owns
the socket, `/ide` has nobody to talk to at all. We therefore do both:

```
socket free?
 ├ yes → bind it and route
 └ no  → join the existing router as a client
```

Either way our provider connects as an ordinary client, so the code that answers
`ide-context` has exactly one path through it.

| Step | Message |
|---|---|
| Register | `{"type":"request","method":"initialize","params":{"clientType":"zed"}}` → `result.clientId` |
| Discovery | router sends `client-discovery-request`; we answer `{"canHandle":true}` when the workspace is ours |
| Serve | the original request is forwarded; we reply with `result.ideContext` |

### What Codex receives

```json
{
  "activeFile": {
    "label": "main.rs",
    "path": "src/main.rs",
    "fsPath": "/repo/src/main.rs",
    "selection": { "start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 19} },
    "activeSelectionContent": "println!(\"hi\");",
    "selections": [ "..." ]
  },
  "openTabs": [ { "label": "main.rs", "path": "src/main.rs", "fsPath": "..." } ]
}
```

`activeFile` comes from where the caret is **now**, not from the last real
selection. Codex attaches this to every message it sends, so a selection the
user has already moved away from would ride along silently and steer the agent
at the wrong code.

### Routing for other editors

Whoever holds the socket routes for everyone on it, so if we take it, another
editor's Codex traffic passes through us. `table.rs` therefore:

- honours `targetClientId` instead of fanning out blindly
- caps waits by the caller's own `timeoutMs`
- forwards under an id of its own, so two clients that both pick `"1"` cannot
  receive each other's answers
- stamps the real sender on a broadcast, so nobody can forge `sourceClientId`
- returns the same client id on re-registration, so a remembered
  `targetClientId` stays valid
- answers `client-disconnected` for a request whose provider died, rather than
  letting the caller wait out its own timeout
- announces `client-status-changed` on connect and disconnect

All of that is unit-tested, because `table.rs` holds no sockets.

## Limits

Everything unbounded is a way to take the machine down, and one of them already
did. Any new I/O path needs a ceiling.

| Resource | Ceiling |
|---|---|
| `selection_changed` text | 64 KB |
| One assembled WebSocket message | 8 MB |
| Handshake header line / count | 8 KB / 64 |
| Write to one client | 2 s, then the client is dropped |
| Claude handshake | 10 s |
| Connections served at once | 16 (Claude), 32 (Codex router) |
| Codex frame | 16 MB (the protocol allows 256 MB) |
| Codex registration | 10 s, then the connection is dropped |
| Codex discovery / request | 2 s / 30 s, capped by the caller's `timeoutMs` |
| Codex reconnection | exponential, 1 s to 60 s; permanent errors stop retrying |

## Things that went wrong

Every one of these cost a debugging session. They are the reason for the tests
that now guard them.

| Symptom | Cause |
|---|---|
| No code action appears | Zed's `$PATH` does not include cargo's bin directory |
| `Failed to connect to Zed.` with nothing in the log | Listening on IPv4 only; `localhost` resolved to `::1` |
| Dropped right after connecting (no `received method=`) | `Sec-WebSocket-Protocol: mcp` was not echoed |
| Connects but does nothing | `tools/list` returned an empty array |
| Memory exhausted, machine locks up | `fs::read("/dev/urandom")` never reaches EOF |
| `@file#L15-16` for a one-line selection | Zed ends a whole-line selection at character 0 of the *next* line |
| Codex answers `no-client-found` | The socket's owner had no client for that workspace root |
| Unix socket refuses to bind with `InvalidInput` | The path is over the ~100 byte `sockaddr_un` limit |
| `--no-codex` from settings had no effect | Setting `binary.path` makes Zed drop the extension's arguments; config moved to `initializationOptions` |

## House style

- Comments explain *why*, especially where the protocol forced our hand. The
  protocol is undocumented; the code is the only record.
- Test names state the behaviour being protected, not the function under test.
- Assertions carry the actual value in their message. Debugging a protocol from
  a bare `assertion failed` is miserable.
- Prefer a hand-written 60 lines over a dependency, but only with known-answer
  tests against the spec.
