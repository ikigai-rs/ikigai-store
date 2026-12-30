# Changelog

## Unreleased

- On each successful writable open, keep the three newest rotated RocksDB diagnostic
  logs and remove older ones, including on the first open after upgrading. These logs
  hold no dataset data. A cleanup failure produces a warning and leaves the store open.
- Add derived graph views (ledger #5109). `urn:iki:store:view-select` takes `graph=`,
  `predicates=` (the predicate IRIs the view holds) and an optional `member="P V"` (only
  subjects holding `<s> <P> <V>`; `P` counts as listed), and answers a SPARQL SELECT or ASK
  over just those triples of the graph, presented as the graph itself, so a query written for
  `urn:iki:store:graph-select` runs unchanged. It needs exactly the graph's read grant. Its
  answer depends on the view's own thread, `view_thread(graph, predicates, member)`
  (`urn:iki:store:view:graph:{graph}:definition:{digest}`, a BLAKE3 digest of the
  definition), and on the update and load threads, never on the graph's thread.
  `urn:iki:store:graph-update` cuts a view's thread, before and after its commit as it cuts the
  graph's, only when the update's text names a listed predicate, or when its predicates cannot
  be read off the text (a variable predicate, `CLEAR`, `DROP`, `COPY`, `MOVE`, `ADD`), which
  cuts every view of the graph. A broad update and a load cut every view. Definitions are
  bounded (`MAX_VIEW_PREDICATES` 64, `MAX_VIEW_IRI_BYTES` 1024, refused with
  `InvalidArgument`), learned from the first read that names them, and kept in memory only:
  at most `MAX_VIEWS_PER_GRAPH` (32) per graph and `MAX_VIEWS` (1024) in all, past which a
  view is answered but never cached. A view holding more than `MAX_VIEW_TRIPLES` (2,000,000)
  triples is refused. `urn:iki:store:view:graph:{graph}:definition:{digest}` is also a Sink
  that cuts one view's thread under the graph's write grant.

Upgrade: a patch release; no API or data migration is required. Nothing persisted changes:
view definitions live in memory, and a restart starts with none, as it starts with every cache
empty. A consumer reading through `urn:iki:store:graph-select` is unaffected until it moves to
the view door.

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
