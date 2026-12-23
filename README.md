# Xpand Printer Agent

Local Rust daemon that prints Xpand label/document streams (ZPL/TSPL/ESC-P raw
streams, and PDF via OS driver) to the operator's printer, bypassing the
browser print dialog. Rewritten in Rust (formerly Electron) — same HTTP
contract, tiny footprint, no bundled Chromium.

Runs on each workstation that has a label printer. Listens on
`http://127.0.0.1:9101` only.

## Delivery model

The browser (or a same-machine server) posts the print stream to the agent:

```
ERP server ──(fetch stream)──> browser ──POST http://127.0.0.1:9101/print──> agent ──> printer
```

## HTTP contract

- `GET  /health`   -> `{ok, version, printer, paused, queueLength}`
- `GET  /printers` -> `{printers: [...]}` (CUPS names on Unix)
- `GET  /config`   -> `{port, printer, paused}`
- `POST /config`   -> partial update `{port?, printer?, paused?}`, persisted
- `POST /print`    -> `{language, data}` -> `{ok, printer, bytes}` | `{ok:false, error}`

Prints are serialized through a queue (one job at a time on the spooler) with
one retry on transient failures. Paused / no-printer-selected are deterministic
failures returned immediately.

## Configuration

Browser calls are CORS-restricted to the Tauri shell, the daemon's own
origin, localhost origins, and any exact origins listed in
`allowed_origins` (config file) or `AGENT_ALLOWED_ORIGINS` (comma-separated
env) — set this to your ERP tenant domain(s) so the browser dispatch
from xpand-rust is accepted. Public websites are rejected.

`.agent-config.json` beside the executable (or `$AGENT_CONFIG`):

```json
{ "port": 9101, "printer": "", "paused": false, "allowed_origins": ["https://acme.example.com"] }
```

## Build & run

```sh
cargo build --release
./target/release/xpand-printer-agent
curl http://127.0.0.1:9101/health
```

Spooling: Unix via CUPS `lp -d <printer>`; Windows winspool support is the
next milestone (currently returns a clear not-implemented error).
