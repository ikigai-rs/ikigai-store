# Changelog

## 0.7.3 (unreleased)

- Fix a panic when a store evaluation constructs a deadline on `wasm32-unknown-unknown`.
  WebAssembly evaluations run inline without admission or wait timing, as before.
- Fix the streamed dump entry point panicking on WebAssembly.

Upgrade: update `ikigai-store` to 0.7.3; no API or data migration is required.
