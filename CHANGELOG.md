# Changelog

## Unreleased

- Note how long each evaluation's own work ran, beside its `wait`, as the trace note
  `eval=<ms>` (`budget::EVAL_NOTE`, ledger #5123, door tracing step 9). Whole milliseconds,
  rounded up: it runs from the end of the wait (a read's work starting, an update taking the
  write lock) until the caller heard, answered or refused, so a read stopped at its budget
  notes the rest of that budget and never its overdue work. A request answered from the
  cache, refused before admission, or refused before its work began (no slot, the overdue
  cap, still queued for the writer) notes no `eval`. Each evaluation notes its own, so a
  request that evaluates in several parts carries several, summed by the reader as `wait`
  is. Nothing is noted off the trace path or on WebAssembly.

Upgrade: additive. An older reader of the trace sees `eval` as one more `key=value` note. No
API, configuration or stored data changes.

## 0.7.4

- Open text index writers on demand. Each store keeps at most eight by default
  and closes them after five idle seconds, checked once a second. Configure
  these settings with `TextEnrollment::writer_limit` and `TextEnrollment::writer_idle`.
  Existing indexes keep their format. Builds and compactions reserve a writer
  place for writes; limits below two select two. Rebuilds use a bounded queue.
  Automatic segment merges run while writers are open. Background maintenance
  retries merging closed graphs with more than 16 segments; the threshold is not
  a hard cap while writes outpace merges or merges fail. Maintenance also frees a
  writer place when the pool fills, without waiting for a merge on eviction.
- On each successful writable open, keep the three newest rotated RocksDB diagnostic
  logs and remove older ones, including on the first open after upgrading. These logs
  hold no dataset data. A cleanup failure produces a warning and leaves the store open.

## 0.7.3

- Fix a panic when a store evaluation constructs a deadline on `wasm32-unknown-unknown`.
  WebAssembly evaluations run inline without admission or wait timing, as before.
- Fix the streamed dump entry point panicking on WebAssembly.
- Add an agent lane admission class (ledger #5078). `TimeBudget::with_lane(n)` takes `n` of
  the pool's slots for capabilities holding exactly `budget::CAP_LANE_AGENT`
  (`urn:cap:store:lane:name:agent`), so a host's agents are not starved by page reads that
  fill the pool. Callers without the grant share `max_overdue - reserve - lane`. A holder
  takes a free lane slot first, falls back to the pool when the lane is full, and stays
  bounded by its own principal's share. No wildcard reaches the lane. A lane above
  `max_overdue - reserve - 1` is refused with `InvalidArgument` naming `lane`, so the pool
  always keeps one slot, whatever order the settings are made in: by `with_lane`, by the new
  `TimeBudget::validate` on the final configuration, and by the store before it admits any
  evaluation under it. The lane is never shrunk to fit; `TimeBudget::lane` reads it as set.
  Lane 0, the default, is 0.7.2's admission.

Upgrade: update `ikigai-store` to 0.7.3; no API or data migration is required. A host that
never sets a lane gets 0.7.2's admission. A store older than 0.7.3 ignores
`urn:cap:store:lane:name:agent`, which loses only the priority.
