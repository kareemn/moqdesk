# Wire fixtures

These files pin the Postcard payloads shared by Rust and the web client. Each file contains one message in hex, without any transport framing:

- `key-press.hex`: a right Control key press (USB HID usage `0xe4`).
- `cursor-shape.hex`: a 2×1 RGBA cursor at `(-129, 257)` with hotspot `(1, 0)`.

For an intentional wire format change, regenerate the fixtures from Rust at the repository root and review the byte changes:

```sh
cargo test -p moqdesk-proto --test wire_golden regenerate_wire_fixtures -- --ignored
```

Verify with `cargo test -p moqdesk-proto` and `cd web && npm test` (Node.js 22, as in CI).
