# Changelog

## 0.7.3 (unreleased)

- Fix a panic when a store evaluation constructs a deadline on `wasm32-unknown-unknown`.
  WebAssembly evaluations run inline without admission or wait timing, as before.
- Fix the streamed dump entry point panicking on WebAssembly.
- Add an agent lane admission class (ledger #5078). `TimeBudget::with_lane(n)` takes `n` of
  the pool's slots for capabilities holding exactly `budget::CAP_LANE_AGENT`
  (`urn:cap:store:lane:name:agent`), so a host's agents are not starved by page reads that
  fill the pool. Callers without the grant share `max_overdue - reserve - lane`. A holder
  takes a free lane slot first, falls back to the pool when the lane is full, and stays
  bounded by its own principal's share. No wildcard reaches the lane. `with_lane` refuses a
  lane above `max_overdue - reserve - 1`, naming `lane`, so the pool always keeps one slot;
  `TimeBudget::lane` reads the size that applies. Lane 0, the default, is 0.7.2's admission.

Upgrade: update `ikigai-store` to 0.7.3; no API or data migration is required. A host that
never sets a lane gets 0.7.2's admission. A store older than 0.7.3 ignores
`urn:cap:store:lane:name:agent`, which loses only the priority.
