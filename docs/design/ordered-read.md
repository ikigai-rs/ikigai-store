# Ordered reads for named graphs

**Status:** Design spike only. No new door, storage format, or release is proposed for this
PR. An operator's report motivated the investigation. The evidence here establishes the
work done by the evaluator, not the operator's latency.

## What we reproduced

[Ledger PR 166](https://github.com/ikigai-rs/ikigai-ledger/pull/166) measured about 133 ms
for selection out of 180 ms for the fused cold listing at 5,000 items and 3 million
unrelated quads. [Ledger PR 167](https://github.com/ikigai-rs/ikigai-ledger/pull/167)
measured 106.6 → 220.4 ms for keyed selection as the ledger doubled to 10,000 items,
versus 140.3 → 277.8 ms for the original selection. Its 5,000-item original baseline
uses offset 50 because the offset-zero result was an outlier. Cold there means the first
query after reopening the handle, without dropping the OS file cache.

An independent in-memory row-count probe on Oxigraph 0.5.13 and spareval 0.2.9 confirmed
the evaluator behavior. Insert one unique 20-digit simple string key per IRI subject in
a single named graph, in descending key order. Run the query below via
`SparqlEvaluator::with_custom_function`, registering `urn:visit` to increment an
atomic counter and return an RDF boolean true. Reset the counter per query and consume
all results. Compare both sorted results to the known smallest key at the requested
offset. The unsorted control omits only the `ORDER BY` and uses offset zero.

```sparql
SELECT ?s WHERE {
  GRAPH <urn:ledger> { ?s <urn:sortKey> ?k . FILTER(<urn:visit>(?k)) }
}
ORDER BY ?k LIMIT 1 OFFSET 2500
```

| Candidates | Unsorted, offset 0 | Sorted, offset 0 | Sorted, offset 2500 |
| --- | ---: | ---: | ---: |
| 5,000 | 1 visit | 5,000 visits | 5,000 visits |
| 10,000 | 1 visit | 10,000 visits | 10,000 visits |

Both sorted result checks passed at both sizes. This is a visit count, not a new
persistent timing. Source inspection independently confirms that spareval collects
the successful input rows into a vector, sorts it, and only then slices it. Oxigraph
takes exact terms or wildcards in `quads_for_pattern`, and long string literals are
encoded by hash, not by lexical order. Sorting takes linear memory and up to
O(N log N) comparison work, with at least a linear candidate scan even on favorable
input. [spareval evaluator source](https://docs.rs/crate/spareval/0.2.9/source/src/eval.rs)
· [Oxigraph store source](https://docs.rs/crate/oxigraph/0.5.13/source/src/store.rs)
· [Oxigraph term encoder](https://docs.rs/crate/oxigraph/0.5.13/source/src/storage/numeric_encoder.rs)

## Resource map and equivalence boundary

An ordered page is a derived **store atom** in the kernel, just like a scoped SELECT.
It is not an independent source of truth. The persistent atoms are the RDF quads
and the host-owned declaration of what to index. Ledger composes selection, optional
total and record hydration. A feed or browse surface can compose different atoms
without reimplementing index maintenance.

| Name or resource | Form | Authority and effect |
| --- | --- | --- |
| `urn:iki:store:graph-ordered` | Proposed Source, one named `graph` IRI, declared `set` and `key` predicate IRIs, zero-based `offset`, required `limit` | Same exact `urn:cap:store:read:graph:<iri>` check as scoped SELECT, before looking up the declaration, index, count or graph existence. Broad read alone does not satisfy it. No default graph, graph union, or enumeration. |
| Graph membership and order keys | RDF atoms. A subject is in the set when it has `?s <set> true` in that graph. The declared key predicate provides its order. | Existing write doors only. `graph-update` needs the exact graph write grant and keeps existing read requirements for updates that consult data. Broad `update` and `load` retain their existing broad grants and any existing read checks. Internal maintenance grants no read rights to a write-only caller. |
| Index declaration and derived nodes | Host configuration names the tuple (graph, set predicate, key predicate) and codec version. No RDF forms a declaration and there is no public index-write or index-inspection door. | Configuration/rebuild under the exclusive owner, not an invocation grant. Diagnostics are operator-only. |
| Ledger listing | Composed Source. Select one registered subset/order, optionally count, hydrate only the returned subjects. | No new authority. Each child uses the same graph's read grant. Preserve the existing listing's scope checks; never elevate a caller to hydrate. |

The narrow v1 reference is this ordered sequence of bindings, serialized as a SPARQL
results array with just `s`. The two order expressions give a total order for valid data.

```sparql
SELECT ?s WHERE {
  GRAPH <graph> { ?s <set> true . ?s <key> ?k }
}
ORDER BY ASC(?k) ASC(STR(?s))
OFFSET k LIMIT n
```

Only named IRI subjects and exactly one bounded simple string key per member are
admitted. For the first codec use a fixed-width ASCII key and an explicitly ordered
subject-IRI byte suffix as a tiebreaker. Do not claim support for generic SPARQL
collation, language tags, numeric lexical forms, blank nodes, unbound values, joins,
duplicates or arbitrary filters. Other key triples on nonmembers need not be indexed.
Treat missing, multiple or out-of-domain keys (or non-IRI members) as an unavailable
projection, not silently as no member. Keep a transactionally maintained invalid-member
counter so a read need not scan to make that decision. An invalid projection may still
be stored as RDF. The consumer uses its original scoped query in that case. A genuinely
empty valid set returns an empty array. Zero limit returns an empty page from a valid
projection; offset at or past its count also returns empty. Reject malformed and
out-of-range arguments, check integer conversions, and never silently truncate. The
initial Source does not expose the internal count.

**Ledger must prove equivalence twice.** The store must match the explicit keyed
reference query on a single snapshot. Separately, the ledger must prove its materialized
membership and keys match the original listing. PR 167 generated sequence ranks from
the fixture's full order, not keys a Sink can update locally. Production keys should
encode the canonical timestamp (inverting for descending modified order), then the
descending canonical item number, with the subject IRI as the final tie. Created order
uses the opposite timestamp direction and keeps the same numeric tie direction.
Match the original timestamp aggregate and fallback rules and test collisions, missing
times, timezone/precision boundaries, and malformed data against the actual query.
The original selector also has an unranked exceptional branch outside its ranked
slice. Do not drop or page that branch to force equivalence. Until ledger proves
equivalence for a snapshot's data and requested listing shape, including that no
exceptional branch contributes, use the original query. The proof of eligibility
must be maintained transactionally (including a way to account for omitted subjects),
not a full validation scan on each read. A store codec check cannot detect missing
membership markers or a well-formed but stale consumer key. Ledger activation needs
coverage of every writer that can alter those inputs, or must stay off. Start with
separate declared sets for all/open and both order keys. Other filters and search
stay on SPARQL until modeled. Never post-filter a slice and call it equivalent.

## Storage and arbitrary positions

A RocksDB column family with a bytewise tuple key (graph, set, key predicate, sort key,
subject) can seek to the start of a set or just after a known key in roughly
O(log N + n) logical index work. Encode field boundaries without destroying the
comparator. It **cannot** seek to row number `k` without rank metadata. An iterator
skip costs O(k + n) after the seek; dense stored ranks cost O(N) on a front insertion.
A revision-bound keyset cursor is a simpler alternative if the consumer can give up
random offsets. An offset does not promise repeatable traversal across writes.

For arbitrary offsets, prototype a counted B+ tree per declaration. Children record
live subtree cardinalities; descend by subtracting preceding child counts, then scan
across linked leaf pages for only the requested rows. Store pages under a versioned
index namespace and page ID in the auxiliary family. Keep root, format/definition
identity, invalid-member count and any subject-to-old-key lookup in the same snapshot.
Leaves store the ordered (sort key, subject) tuple. Writes compare each affected
subject before and after, delete/insert at most one valid row per declaration, and
repair counts and leaf links through splits, merges and graph clears. Memory can use
the same logical tree with copy-on-write pages and atomic publication, no disk
migration. A standard `BTreeMap` plus `skip` does not meet the offset bound.

The target is O(log N + n) **logical** work with bounded-size pages and O(log N)
page updates per changed membership/key (for each matching declaration). RocksDB
page lookups have their own LSM, block-cache and I/O costs, so this is not a
worst-case wall-time or physical-I/O bound. As a sizing example, fanout 64 and 64 rows
per leaf gives roughly three levels at 50,000 rows if mostly full. Four populated
projections per item at an assumed 100 bytes per row would be about 20 MB at that size
before page slack, metadata, reverse lookup, WAL and compaction. These are estimates,
not measured overheads. Rebuild visits the relevant graph's quads once or uses
predicate scans with additional lookups, and bulk-sorts up to O(N log N) keys per
projection before filling pages. An exact total could use the root count later, but
only when the consumer proves its count matches that set. Otherwise the old count
can still dominate the composed listing after selection gets faster.

## Commit, read budget, and freshness

Oxigraph owns the database and its transaction API does not expose extra column
families or a generic batch participant. A second RocksDB database is not the same
transaction. Opening the same path independently also breaks the ownership model.
The persistent design therefore depends on an Oxigraph storage extension (or an
explicitly approved fork). Require a transaction-aware quad-delta hook covering the
final changes, including clear/drop and duplicates, a shared write batch for index
pages and quads, and an index reader bound to the same Oxigraph snapshot. The hook
needs old and final transaction views or equivalent aggregate delta information.
Validate that every write API used by this store participates, including broad
updates, graph updates and transactional loads. Paths that bypass transaction
maintenance (raw handles, uncontrolled shared writers, or bulk ingestion) are
unsupported for ordered reads until integrated. Start with owned stores only.
A process that can opt into indexed reads must not hand out a raw writable handle
or allow a second writer to open its path.

Run authorized reads through existing admission, time and answer-size budgets
(`src/budget.rs`, ledger #964). Check cancellation between rank steps, leaf reads
and serialization. Reuse the bounded overdue-worker behavior for uninterruptible I/O,
and refuse without a partial page when work or serialization exceeds its bound. Charge
index maintenance to the writer's budget before commit. A canceled or failed
transaction must leave neither quads nor an index delta visible. Publish both
together through the existing commit gate, never report a timeout for a commit
that succeeded. Rebuild is host startup work with its own bounded chunks and
operator-configured resources, not hidden inside a request's time budget.

Use the scoped freshness path in `src/endpoints.rs` for the authorized graph.
Depend on the existing `update`, `load` and that graph's `graph-written:<iri>`
threads through `with_freshness`, retaining the existing coverage handshake and
graph-write preflight. A successful RDF write changes the index at commit and
uses the same post-write cut path. A pure repair that changes availability or
previously served answers must not keep the old cached generation alive. Do it
offline with full cache eviction before serving, or through an explicitly
integrated cut. Treat declarations and format generation as immutable during a
serving instance. Do not cache a failure as an empty page. Composition must
resolve the read atoms through the kernel so their dependencies (or noncacheability)
propagate. Test the race where a read starts before a write cut and returns after
it. If cache publication does not check the generations captured for the snapshot,
recheck/retry under the budget or refuse cacheability until this is fixed.

Golden threads invalidate cached answers, not mixed-snapshot work already in flight.
To replace a fused query, either read all parts from one snapshot or validate a
graph revision covering every affecting commit before and after the composition,
retrying or using the original fused query on change. Do not return a count and
records for a different snapshot simply because the page atom was fresh once.

## First open, drift, and rollback

On first **exclusive writable** open with declarations, a missing ready marker means
an older unindexed store (or an incomplete build). Under the store's existing path
lock, walk the relevant committed quads, build a staging generation, verify it, and
atomically publish the ready generation and its declaration/codec fingerprint
with the roots. Open for service only after that marker is durable. Quads are
unchanged. Chunked staging writes are fine since no reader can see the staging
namespace. After a crash, discard incomplete generations and build again; if the
matching ready generation is present, skip. A failed build leaves the old quads
intact and never serves a partial index. First open rebuilds from whatever membership
and key quads exist. It does not invent ledger keys for old ledgers. Consumer
backfill must precede ordered-path activation.

Emit one plain, uncolored stderr line from the host startup integration after
successful publication, for example `ordered index: rebuilt from quads`. No
line on a no-op reopen and no tenant identifiers or data. Report failure through
the startup error path. Test kill/reopen before staging completion, before
publication and after publication. A previous binary must not write the path
behind the new format's back. Verify compatibility and document rollback via an
offline quads-only export into a fresh store if an older binary cannot open the
new layout safely. Never assume a new column family is downgrade-compatible.
Read-only opening never builds; keep existing query behavior, without the
ordered feature, on such a path in v1.

The drift check rebuilds an expected sequence from a fixed quad snapshot and compares
every declared prefix to a leaf walk, checking missing, extra and unequal tuples,
membership-validity tallies, ordered links and subtree counts. Equal totals alone
are insufficient. Run it at migration, in differential tests and via offline
operator verification. On mismatch, disable the affected ordered reads, invalidate
dependent answers, use the existing query path, and rebuild from quads under the lock.
Measure verification separately from open and reads. The ledger should also compare
its materialized set against the original listing, because storage drift and stale
consumer derivation are different failures.

## Alternatives and upstream

| Option | What it buys | What it leaves |
| --- | --- | --- |
| Store-maintained secondary index | Bounded selection work on cold and warm reads, reusable capability and budget checks | Transaction extension, migration and write amplification. A flat index solves keyset pagination, not arbitrary offset. |
| Consumer materializes order in RDF | Can commit alongside the ledger's Sink today if it controls every writer. Buckets or a counted tree can be prototyped using exact quad lookups. | A linked list alone reads O(k + n) links. Counted buckets/trees add split and count maintenance, repeated RDF lookups, and per-consumer coverage, recovery and drift code. Updating dense rank triples shifts the cost to writes. |
| Upstream top-k | For the simple unique-row case, a heap of k+n rows reduces sort cost to O(N log(k+n+1)) and uses O(k+n) heap space, preserving existing query APIs. | Still visits N rows. Need safe slice pushdown and comparator/tie, projection, DISTINCT, errors and cancellation semantics. Distinct may require additional state. |
| Upstream ordered scan | Could make the same optimization usable by the optimizer rather than exposing a separate door. | Needs an order-preserving typed index, snapshot range iterator and planner proof that joins, filters, DISTINCT and collation preserve the requested order. Still needs rank metadata for cheap arbitrary offsets. |
| Ledger count and page caches | Cheap hits, no storage format change. Cache counts separately so different pages can share them. | Every first request per effective key after a relevant invalidation, cold start, eviction or uncacheable read still pays full miss cost. Reuse store threads; do not set a time-based freshness promise. |

[Upstream top-k issue #1873](https://github.com/oxigraph/oxigraph/issues/1873) is open
without a milestone. [Upstream keyset discussion #685](https://github.com/oxigraph/oxigraph/discussions/685)
and [range-filter discussion #1516](https://github.com/oxigraph/oxigraph/discussions/1516)
describe unoptimized cases. The public issue and PR search did not turn up a
scheduled value-ordered scan or rank lookup for this use case. That is not a claim
that no roadmap exists. No upstream message was posted.

No production hit-rate data was available. For each cache separately, cold fraction
is measured misses divided by requests (including uncached requests). In a
no-eviction, fully cacheable window it is the number of distinct effective keys
first requested in each generation divided by total requests, including cold
starts. For example, 10 requests for the same page between every pair of cuts leave
10% cold, while one request per page per generation leaves 100% cold. These are
scenarios, not traffic estimates. Collect counters by request shape, invalidation,
restart and eviction, counting equivalent authority contexts separately where the
kernel does. Track page and count misses and their overlap so fused cold cost is
not inferred from either miss rate alone.

## Measurement and acceptance plan

Reuse [PR 167's pinned listing harness](https://github.com/ikigai-rs/ikigai-ledger/blob/b5499e3c676d45feba1214c225f810ebb800aa0e/tests/listing_profile.rs)
in the consumer follow-up. For each `PROFILE_ITEMS` of 5000, 10000 and 50000 use
`PROFILE_OTHER=0,3000000` and a fresh persistent `PROFILE_DIR` per fixture. Run
serially in release using `cargo test --release --test listing_profile keyed -- --ignored --nocapture`
for the baseline and extend the same harness with the ordered variants. Reopen for
each of five cold samples (OS cache retained), repeat on one handle for warm
samples, and record raw samples and medians. Measure startup/migration separately
from the first request. Report hardware, dependency versions, concurrency and cache
conditions. Do not reuse a fixture across changed fill semantics with `PROFILE_REUSE`.

- Compare original, keyed SPARQL, flat seek and ranked index. Use both sort orders,
  all/open with a mixed status population, offsets 0, 50, 2500 and near the end,
  and limits 1 and a realistic page size. Add empty and beyond-end cases. Record
  candidates visited, rank nodes/leaf pages read and bytes, not just elapsed time.
- Compare exact ID sequences and full composed responses against the original
  on the same snapshot, with ties, malformed and missing values, and mutations
  that change status or reorder an item. Check unauthorized and cross-graph reads,
  budget cancellation and in-flight write/cache cuts. Check crash and drift tests
  on persistent storage and parity in memory.
- Separate selection, count and hydration from end-to-end time. Report single-item
  edit and batched load latency, write amplification, disk growth, peak memory,
  rebuild time and cache-hit fraction. Expect fixed-size pages to avoid a linear
  increase in logical work from 5,000 to 50,000, including deep offsets. Set numerical
  latency and write-overhead thresholds only after a baseline on target hardware.

## Recommendation and approval points

Prototype a declared, transactionally maintained index for owned graphs. Benchmark
a flat keyset scan first as a performance floor. Use counted pages if the ledger must
keep arbitrary offsets. Keep SPARQL for unsupported shapes or ineligible data.
Top-k and thread-keyed caches are complementary and do not meet the cold-read bound.

Follow-ups for Brian to approve before implementation:

1. Confirm whether arbitrary offsets are required, and approve the single-graph
   resource contract, supported query shapes and exact keyed/SPARQL parity gates.
2. Approve a storage feasibility prototype for one transaction and snapshot across
   quads and derived pages. Decide whether to pursue upstream integration or a
   maintained fork. If neither is viable, measure a consumer-owned RDF projection
   under existing transactions before proposing a new persistent format.
3. Approve the ledger's atomic key derivation/backfill and coverage proof, the
   upgrade and rollback plan, and the benchmark and crash-test gates before
   enabling ordered reads. Decide separately whether to pursue cache instrumentation
   or an upstream top-k contribution.
