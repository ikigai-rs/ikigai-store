# QLever as an engine for large read-mostly graphs

**Status:** Design spike only (ledger #5402). No code, no version change, no new door. Nothing of
QLever's was installed, built or run for this document. It was read: the source at commit
[`3555d43`](https://github.com/ad-freiburg/qlever/tree/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48)
(2026-12-27, after tag `v0.7.0` of 2026-12-04), [docs.qlever.dev](https://docs.qlever.dev/),
its papers and the outside reports named below, on 2026-12-28. Source links point at that commit.

## Recommendation

Do not replace Oxigraph with QLever. Do not put QLever behind ikigai-store's names for graphs
with per-graph grants either. It has one global access token. Several of its own features read
every graph whatever dataset a query names. Its updates are not durable by default and empty its
whole cache on every write. QLever is worth a measured trial for one job only: a separate,
read-only module for a large public or sealed dataset (Wikidata, a sealed archive partition)
that every caller who may read it may read whole. Use one QLever index per such dataset, reached
only through ikigai-store's doors, and decide after the trial described at the end.

## Oxigraph and QLever side by side

"Measured" means a number from a run, with who ran it. "Claim" means the authors' own statement
or a reading of source, not a measurement here.

| Point | Oxigraph 0.5.13 (as used here) | QLever v0.7.0 / `3555d43` | Kind of evidence for QLever |
|---|---|---|---|
| Keyed read, one entity | 1.2 ms at 10M, 13 ms at 100M, 99 ms at 1B (measured here, 2026-11-07) | Not measured on our data. WatDiv 10.9M geometric mean of medians: Oxigraph 4.0 ms, QLever 10.1 ms ([Tripatha PR 22](https://github.com/dgreco/tripatha/pull/22)) | Measured by a third party (another engine's author), small data |
| Whole-store scan, COUNT(*) | about 125 ns a quad: 4 s at 10M, 40 s at 100M, 408 s at 1B (measured here) | Not measured, and not found out by reading | None |
| Large joins and aggregates | Sparqloscope on DBLP 561.5M: 39 of 105 queries finished, geometric mean 87.0 s ([Fluree](https://labs.flur.ee/blog/sparqloscope-dblp-benchmark-results)) | Same run: 105 of 105, geometric mean 202 ms | Measured by a vendor of a third engine |
| Wikidata, about 20B triples | Could not load it ([Wikimedia backend replacement page](https://www.wikidata.org/wiki/Wikidata:SPARQL_query_service/WDQS_backend_update/Backend_Replacement)) | Loaded in about 4.5 h; WDQS query median 101 ms, mean 2,461 ms ([Patel-Schneider, Wikidata Workshop 2025](https://ceur-ws.org/Vol-4108/paper3.pdf)) | Measured independently |
| One-triple update | 0.2 to 3.5 ms through 1B (measured here) | Not measured. Each write rewrites the whole delta file and clears the whole cache (see [Updates](#2-updates)). Wikimedia saw "performance degradation when real-time updates are performed over long periods" | Claim from source; outside observation with no numbers |
| Bulk load | About 1M quads a second; at 1B compaction left the store unusable about 4.5 h (measured here) | DBLP 390M: 231 s against Oxigraph's 640 s ([QLever wiki](https://github.com/ad-freiburg/qlever/wiki/QLever-performance-evaluation-and-comparison-to-other-SPARQL-engines)); Wikidata main graph 8.72B in 425 min ([Phabricator T414443](https://phabricator.wikimedia.org/T414443)) | Wiki: authors' own. Wikimedia: independent |
| Durability of a write | RocksDB write-ahead log | Off unless `--persist-updates`; no `fsync` anywhere | Claim from source |
| Per-graph authority | ikigai-store enforces it on every door | One global token; three features ignore the dataset | Claim from source |
| Rust build and WebAssembly | Pure Rust crate; ikigai-store CI builds wasm32 | C++20, CMake, Boost, ICU, abseil, s2 and more; an experimental Emscripten build exists | Claim from source |
| Index on disk | DBLP 390M: 67 GB (authors' wiki) | DBLP 390M: 8 GB (authors' wiki) | Authors' own |

## 1. Fit

There are three jobs QLever could do. Only one can be made safe.

- **Replacing Oxigraph: no.** Everyday stores here are small and written all day. QLever is built
  around an immutable index with a delta layer that is "less optimized"
  ([docs: rebuild-index](https://docs.qlever.dev/rebuild-index/)). Each write costs work that
  grows with the delta size and the index (§2). It is not durable against an operating-system
  crash (§2). It does not compile to WebAssembly as a supported target (§7). Each of these is
  something Oxigraph does for us today.
- **A second backend behind the same names, for graphs with per-graph grants: no.** It cannot be
  confined to a set of graphs by the caller's side without rewriting or refusing a list of its
  features (§4). Our cache cut needs a change signal QLever does not give (§6).
- **A separate module for large read-mostly graphs: possibly.** This fits what it does well: loading
  billions of triples in hours, and joins, scans and aggregates far faster than Oxigraph on the
  outside measurements above. It is safe only if one index holds one dataset with one read grant,
  so that nothing in the index is secret from anyone who may query it.

## 2. Updates

- **How they are stored.** Inserted and deleted triples are kept as delta triples over the immutable
  permutations. Each one is located in a block of every permutation and merged in while that block
  is scanned
  ([`DeltaTriples.h:34`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/DeltaTriples.h#L34),
  [`DeltaTriples.h:78-89`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/DeltaTriples.h#L78-L89),
  [`LocatedTriples.h:120-126`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/LocatedTriples.h#L120-L126)).
  A block with delta triples must be fully decompressed and cannot be answered from metadata
  ([`CompressedRelationReader.cpp:699-705`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/CompressedRelationReader.cpp#L699-L705)).
  So the read cost grows with the number of blocks touched, not the number of triples.
- **Durability.** The server keeps updates in memory only, unless it was started with
  `--persist-updates`
  ([`ServerMain.cpp:190-192`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/ServerMain.cpp#L190-L192)).
  The docs call this "rudimentary for now" ([docs: Qleverfile](https://docs.qlever.dev/qleverfile/)).
  With it, every update rewrites the whole delta set to `<name>.update-triples` while holding the
  write lock
  ([`DeltaTriples.cpp:616-621`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/DeltaTriples.cpp#L616-L621),
  [`DeltaTriples.cpp:729-752`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/DeltaTriples.cpp#L729-L752)).
  It writes a temporary file and renames it, with no `fsync`. Its own comment says this is atomic
  against a crash of the process "but not necessarily with respect to a crash of the operating
  system"
  ([`FilesystemHelpers.h:146-148`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/util/FilesystemHelpers.h#L146-L148)).
  There is no write-ahead log. A power loss can therefore lose acknowledged updates.
- **Rebuild.** By default a rebuild runs only on `cmd=rebuild-index`. With
  `automatic:min:max:fraction` it starts in the background once the delta triples reach the given
  fraction of the index
  ([`ServerMain.cpp:209-218`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/ServerMain.cpp#L209-L218),
  [`RebuildIndexStrategy.h:33-79`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/RebuildIndexStrategy.h#L33-L79)).
  - **Cost.** A rebuild rewrites every permutation and the vocabulary
    ([`IndexRebuilder.h:101-112`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/IndexRebuilder.h#L101-L112)).
    It needs disk for both the old and the new index. The docs say it takes "less than one minute
    for 500 million triples, and around 20 minutes for 10 billion triples"
    ([docs: rebuild-index](https://docs.qlever.dev/rebuild-index/)). That is the authors' own
    figure.
  - **What it blocks.** It runs on the query thread pool, which has one thread by default
    ([`Server.cpp:1735-1740`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1735-L1740),
    [`ServerMain.cpp:86-88`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/ServerMain.cpp#L86-L88)).
    By this reading, queries wait while a rebuild runs on a default server. This was not run to
    confirm it. The final swap blocks updates
    ([`Server.cpp:1742-1765`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1742-L1765)).
    The docs say there is "currently no way to transition from the old index to the new index
    without any interruption".
  - **What it drops.** The text index and the materialized views do not carry over to the rebuilt
    index
    ([`Server.cpp:1708-1724`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1708-L1724)).
- **Isolation.** A query takes a shared pointer to an immutable snapshot of the delta triples
  when it starts, so it sees the state before an update or after it, never part of one
  ([`QueryExecutionContext.h:303-304`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/QueryExecutionContext.h#L303-L304),
  [`DeltaTriples.cpp:606-614`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/DeltaTriples.cpp#L606-L614)).
  That is snapshot isolation per query. Updates run one at a time on a single-thread pool
  ([`Server.h:115-116`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.h#L115-L116)).
- **A steady stream of one-triple writes.** Each write does five things:
  - rewrites the whole delta file, when updates are persisted;
  - copies the block metadata of every permutation
    ([`LocatedTriples.cpp:514-527`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/LocatedTriples.cpp#L514-L527));
  - copies a snapshot;
  - clears the whole query cache, pinned entries included
    ([`Qlever.cpp:416-421`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/libqlever/Qlever.cpp#L416-L421));
  - marks more blocks as touched, so later reads of them cost more.

  Per-write cost therefore grows with the delta size and the index size, and the cache never warms
  up under such a stream. Nothing caps the delta size except an automatic rebuild threshold.
  Wikimedia's observation of slow degradation under live updates agrees with this reading. They
  published no numbers.

## 3. SPARQL and RDF

- **Conformance.** CI runs the W3C `sparql10` and `sparql11` suites through
  [`sparql-conformance-new.yml`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/.github/workflows/sparql-conformance-new.yml#L92-L104).
  It excludes entailment. It treats these as equivalent when scoring:
  - xsd:int and xsd:integer;
  - xsd:float and xsd:double;
  - xsd:decimal and both double and float;
  - a plain literal and xsd:string.

  The repository keeps no per-test pass or fail list, so the "full SPARQL 1.1" claim could not be
  checked by reading. The docs list known deviations: xsd:int and xsd:integer are not told apart,
  and OPTIONAL with FILTER is "not 100%" standard ([docs: compliance](https://docs.qlever.dev/compliance/)).
- **Refused features.** These throw "not supported"
  ([`SparqlQleverVisitor.cpp:3574-3577`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/sparqlParser/SparqlQleverVisitor.cpp#L3574-L3577)):
  - unknown IRI functions;
  - `SERVICE` with a variable endpoint;
  - integer literals that do not fit 64 bits
    ([`:2615`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/sparqlParser/SparqlQleverVisitor.cpp#L2615-L2617));
  - some `EXISTS` and `OPTIONAL` join conditions.
- **RDF 1.2 and SPARQL 1.2.**
  - **Data.** Triple terms `<<( s p o )>>` are accepted
    ([`RdfParser.cpp:418-458`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/RdfParser.cpp#L418-L458)).
  - **Queries.** Every SPARQL 1.2 form is refused: triple terms in VALUES and expressions,
    reified triples, annotations and `<<( )>>`.
  - **Base direction.** It is absent: the language-tag grammar cannot parse `@en--ltr`
    ([`SparqlAutomatic.g4:923-925`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/sparqlParser/generated/SparqlAutomatic.g4#L923-L925)).
  - **Effect here.** ikigai-store builds with `rdf-12` on. Any triple term we store could not be
    queried on QLever.
- **Literals.** An ID has 4 type bits and 60 payload bits
  ([`FoldedValueId.h:43-50`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/FoldedValueId.h#L43-L50)).
  - **Integers.** They are kept in 60 bits
    ([`IdBase.h:176-182`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/IdBase.h#L176-L182)).
    No range check was found on that path. Whether a value between 2^59 and 2^63 wraps could not
    be settled without running it.
  - **Decimals and floats.** xsd:decimal, xsd:float and xsd:double all become a double with its 4
    lowest mantissa bits dropped
    ([`IdBase.h:160-173`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/IdBase.h#L160-L173)).
  - **Lexical form is not kept.** Integers come back as xsd:int, and doubles as xsd:decimal
    printed with `%.13g`
    ([`ExportIds.cpp:303-342`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/ExportIds.cpp#L303-L342)).
  - **Invalid lexical forms.** A form such as `"abc"^^xsd:int` stops the load, unless the loader
    is set to skip such triples. An invalid date is kept as a plain string and loses its datatype
    ([`RdfParser.cpp:747-816`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/RdfParser.cpp#L747-L816)).
  - **Unknown datatypes** keep their IRI.
  - **Effect here.** Oxigraph keeps the lexical form and the datatype, so the same literal can
    print differently on the two engines.
- **Blank nodes.** Results print labels `_:bn<index>`
  ([`ExportIds.cpp:347-348`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/ExportIds.cpp#L347-L348)).
  A rebuild remaps the blank nodes that updates created
  ([`IndexRebuilder.cpp:305-321`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/IndexRebuilder.cpp#L305-L321)),
  so a label is not stable across rebuilds.
- **Default graph.** Triples loaded without a graph go into `ql:default-graph`
  ([`Constants.h:142-145`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/Constants.h#L142-L145)).
  - With no `FROM`, the default graph of a query is the union of all graphs
    ([`QueryPlanner.cpp:3376-3388`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/QueryPlanner.cpp#L3376-L3388)).
  - `GRAPH ?g` leaves out the default graph unless `treat-default-graph-as-named-graph` is set
    ([`RuntimeParameters.h:222-226`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/RuntimeParameters.h#L222-L226)).
  - **Effect here.** ikigai's own reads name their graphs, so they would need explicit dataset
    parameters on QLever to give the same answers.
- **Result order.** Without `ORDER BY` there is no promise. Plans are chosen by cost, and a hash
  `GROUP BY` exists. Whether two runs give the same order could not be found out by reading. Our
  equivalence tests must sort, as they do for Oxigraph.

## 4. Authority

ikigai-store needs a read confined exactly to the caller's graphs. In QLever, a dataset passed
over the protocol (`default-graph-uri`, `named-graph-uri`) replaces any `FROM` in the query
([`SparqlParser.cpp:15-36`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/SparqlParser.cpp#L15-L36),
[`ParsedRequestBuilder.cpp:48-53`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/ParsedRequestBuilder.cpp#L48-L53)).
Ordinary scans respect it. `GRAPH <iri>` outside the dataset is empty, `GRAPH ?g` ranges over the
named graphs only, and subqueries inherit the dataset
([`DatasetClauses.cpp:58-83`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/DatasetClauses.cpp#L58-L83),
[`CompressedRelationReader.cpp:90-136`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/CompressedRelationReader.cpp#L90-L136)).
That part holds. These paths do not:

| Path | What it does with the dataset | What an unconfined path leaks |
|---|---|---|
| `ql:has-predicate` and the pattern trick | Scans patterns across all graphs ([`HasPredicateScan.cpp:425-433`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/operation/HasPredicateScan.cpp#L425-L433), [`CheckUsePatternTrick.cpp:166-200`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/CheckUsePatternTrick.cpp#L166-L200)) | Which predicates every subject has in graphs the caller may not read, and their counts |
| Materialized view named in a query | Scans with `Graphs::All()` ([`MaterializedViews.cpp:879-895`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/MaterializedViews.cpp#L879-L895)); reading a view needs no token | Every row of the view, whichever graphs it came from |
| `SERVICE ql:text` text search | Planned with no graph check ([`QueryPlanner.cpp:3957-3971`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/QueryPlanner.cpp#L3957-L3971)); `ql:contains-word` instead throws under `FROM` or `GRAPH` ([`QueryPlanner.cpp:675-680`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/QueryPlanner.cpp#L675-L680)) | Words and text records of every graph |
| `SERVICE <url>` | Every URL is allowed when the allow-list is empty, the default ([`RuntimeParameters.h:260-263`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/RuntimeParameters.h#L260-L263), [`Service.cpp:171-190`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/operation/Service.cpp#L171-L190)); redirects are not checked again ([`HttpClient.cpp:342-395`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/util/http/HttpClient.cpp#L342-L395)); the forwarded query carries no dataset ([`Service.cpp:204-206`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/operation/Service.cpp#L204-L206)) | A `SERVICE` back to the same server reads every graph; any other URL is a request from the host's network |
| A request with no dataset parameters | Default graph is the union of all graphs | Everything |
| `/watch/<queryId>` WebSocket | No token check ([`WebSocketSession.cpp:118-130`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/util/http/websocket/WebSocketSession.cpp#L118-L130)); a client may choose the query id with a `Query-Id` header ([`Server.cpp:1149-1157`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1149-L1157)) | Another caller's running plan, with sizes and times, and the power to cancel it |
| Autocompletion | No endpoint of its own; it is ordinary SPARQL issued by the separate `qlever-ui` | Nothing beyond the paths above |

Its own access control is one global token, set with `--access-token`
([`ServerMain.cpp:80-85`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/ServerMain.cpp#L80-L85)).

- **What it guards.** Updates, Graph Store writes, rebuilds, materialized-view writes, runtime
  parameters, `/metrics`, pinning a result by name, and timeouts above the default.
- **What is open.** Every query, `cache-stats` and `clear-cache` are open
  ([`Server.cpp:595-615`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L595-L615)).
- **How it is checked.** The comparison is constant-time
  ([`Server.cpp:1657-1680`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1657-L1680)).
- **Where it leaks.** The server writes the token in clear text to its log at startup
  ([`Server.cpp:89-90`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L89-L90)).
- **Transport.** The server speaks plain HTTP, with no TLS.
- **Per graph and per user.** There is no permission of either kind.

A front that rewrote queries to close each path above would be a second SPARQL parser kept in
step with QLever's extensions. That is the class of guard ikigai-store has avoided by
construction. The safe rule is the one in the recommendation: one index per read grant, so that
nothing behind a QLever process is secret from any caller who may reach it. On top of that, the
host sets a `SERVICE` allow-list that refuses every IRI (or a build that refuses `SERVICE`), and
the WebSocket port is never exposed.

## 5. Limits

- **Timeout.** The default is 30 s
  ([`RuntimeParameters.h:113-114`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/RuntimeParameters.h#L113-L114)).
  A client may lower it per query. Raising it needs the token
  ([`Server.cpp:257-298`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L257-L298)).
  The docs call it "an approximate upper bound".
- **Memory.** `--memory-for-queries` defaults to 4 GB in source (5 GB in the docs' Qleverfile). Its
  help text says a query over the limit "will return with an error, but the engine will not
  crash"
  ([`ServerMain.cpp:89-95`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/ServerMain.cpp#L89-L95)).
  - **Inside the tracked allocator.** Going over throws `AllocationExceedsLimitException`
    ([`MemoryLimitTracker.h:39-54`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/util/MemoryLimitTracker.h#L39-L54)).
    The server catches it and answers that one request with 500.
  - **Outside it.** Memory there, delta triples included
    ([`DeltaTriples.cpp:584-587`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/DeltaTriples.cpp#L584-L587)),
    is not counted. If the operating system kills the process for memory, every query and every
    update not yet on disk is lost. Patel-Schneider's QLever failures were "due to running out of
    memory".
- **Cancellation.** There is no HTTP cancel command. Cancelling works through the unauthenticated
  WebSocket (§4)
  ([`WebSocketSession.cpp:57-59`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/util/http/websocket/WebSocketSession.cpp#L57-L59)).
- **Result size.** There is no default `LIMIT`. `send=<n>` caps the rows exported, but only for
  QLever's own JSON format
  ([`Server.cpp:1323-1328`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1323-L1328)).
  The request body is limited to 1 GB by default.
- **Depth of nesting.** No recursion or stack guard was found for the SPARQL parser or planner.
  The only bound is on triple-term nesting in loaded data
  ([`RdfParser.cpp:428-431`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/parser/RdfParser.cpp#L428-L431)).
  Whether a deeply nested query overflows the stack and takes the process down could not be found
  out by reading. ikigai-store refuses such queries itself (README, ledger #915). A front would
  have to apply the same depth check before forwarding.
- **Concurrency.** `-j` defaults to one query at a time
  ([`ServerMain.cpp:86-88`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/ServerMain.cpp#L86-L88)).

## 6. Caching and freshness

- **What it caches.** QLever caches the results of operations, keyed by the operation and the
  delta-triples snapshot number
  ([`QueryExecutionContext.h:74-94`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/QueryExecutionContext.h#L74-L94)).
- **What an update does to it.** Despite that key, every update clears the whole cache, pinned
  results and named results included
  ([`Qlever.cpp:416-421`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/libqlever/Qlever.cpp#L416-L421)).
  That is correct but coarse.
- **What a client can learn.** The snapshot number is not exposed over HTTP. `get-index-id` names
  the on-disk index, which does not change with updates
  ([`IndexImpl.cpp:1815-1817`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/IndexImpl.cpp#L1815-L1817)).
  The only change report is the response to an update. It gives counts of delta triples and
  blocks touched, not the graphs touched
  ([`Server.cpp:1384-1408`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/engine/Server.cpp#L1384-L1408)).
- **What a cut needs.** ikigai's cut by graph has to come from whoever writes. If every write goes
  through ikigai-store, it knows the graphs it wrote. A write made elsewhere cannot be seen, except
  by polling `stats` for changed counts, which misses an update that leaves the counts the same.
- **Recommendation.** No writes reach a QLever index except through ikigai-store. A sealed dataset
  has none at all, so its cut is the swap of a whole index.

## 7. How to hold it

| Way | Build cost | Platforms | Binary size | Crash isolation | What an operator runs |
|---|---|---|---|---|---|
| Separate process over local HTTP | None if using the release packages; from source a C++20 build with Conan and CMake ≥ 3.27 | Native packages for Debian/Ubuntu and macOS on Apple silicon ([README](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/README.md#L53-L55)); portable Linux x86-64 and arm64 binaries ([`portable-binaries.yml`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/.github/workflows/portable-binaries.yml#L45-L48)) | Not found by reading (would be measured in the trial) | Full: an out-of-memory kill takes only QLever down | `qlever-server` per index, a token kept secret, a port bound to loopback |
| Embedded through a C interface from Rust | High: `libqlever` is C++ only, with no `extern "C"` ([`Qlever.h:363`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/libqlever/Qlever.h#L363)); we would write and keep a shim, and link Boost, ICU, abseil, s2, antlr4, re2, OpenSSL, zstd and opentelemetry into every ikigai build. Its simple `query()` has no timeout or cancellation yet ([`Qlever.h:642-645`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/libqlever/Qlever.h#L642-L645)) | Whatever we build; an experimental Emscripten build exists ([`npm/README.md`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/libqlever/npm/README.md)) | Not found by reading | None: a crash or out-of-memory kill takes the ikigai host down | Nothing extra, but `cargo build` needs a C++20 tool chain |
| Container | None locally; image `adfreiburg/qlever` on `ubuntu:24.04` ([`Dockerfile:1`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/Dockerfile#L1)), amd64 and arm64 ([`docker-publish.yml:46-56`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/.github/workflows/docker-publish.yml#L46-L56)) | Linux natively; macOS only inside a Linux VM | Not found by reading | Full | A container runtime, a volume for the index, the same token and port rules |

Rust compile and WebAssembly, which Oxigraph meets today, are met by none of these. The separate
process is the only one that keeps a QLever failure away from ikigai's own process. It is the
recommendation if the trial passes.

## 8. Resources

Every number here is the authors' own unless marked. None was measured here.

| Size | Build RAM | Build time | Index on disk | Serve settings | Machine | Source |
|---|---|---|---|---|---|---|
| 390M (DBLP) | Not stated | 231 s | 8 GB | Standard | Ryzen 9 7950X, 128 GB | [QLever wiki](https://github.com/ad-freiburg/qlever/wiki/QLever-performance-evaluation-and-comparison-to-other-SPARQL-engines) |
| 100M | Not found | Not found | Not found | Not found | — | No published figure at this size; scale from the 390M row in the trial |
| 1.3B (DBLP) | about 20 GB | about 30 min | about 25 GB | 10 GB for queries, 5 GB cache | Ryzen 9 5950X, 128 GB | [`Qleverfile.dblp`](https://github.com/ad-freiburg/qlever-control/tree/main/src/qlever/Qleverfiles) |
| about 20B (Wikidata) | about 20 GB | about 5 h | about 500 GB, plus 110 GB download | 20 GB for queries, 15 GB cache | Ryzen 9 5950X, 128 GB | [`Qleverfile.wikidata`](https://raw.githubusercontent.com/ad-freiburg/qlever-control/main/src/qlever/Qleverfiles/Qleverfile.wikidata) |
| about 20B (Wikidata), independent | About 3/4 of 192 GB given | about 4.5 h | Not given | — | Ryzen 9 9950X, 192 GB | [Patel-Schneider 2025](https://ceur-ws.org/Vol-4108/paper3.pdf) |
| 8.7B (Wikidata main), independent | `-m 40G` | 425 min | Not given | — | Not given | [Phabricator T414443](https://phabricator.wikimedia.org/T414443) |
| 7.9B (Wikidata truthy) | about 20 GB (against 64 GB for Virtuoso) | about 3 h | Not given | 64 GiB | Ryzen 9 9950X, 190 GiB | [Sparqloscope paper](https://ad-publications.cs.uni-freiburg.de/ISWC_sparqloscope_BKTU_2025.pdf) |

A rebuild needs disk for the old and the new index at once. The build memory setting is "only an
approximate upper bound" ([docs: Qleverfile](https://docs.qlever.dev/qleverfile/)).

## 9. Ideas to take even if we never run it

| Idea | What it does | As a resource over Oxigraph |
|---|---|---|
| Context-sensitive autocompletion | Suggests the next IRI by running a SPARQL query built from the triples joined to the cursor, ranked by count. It relies on precomputed per-subject predicate patterns and prefix search over sorted IDs ([CIKM'22](https://ad-publications.cs.uni-freiburg.de/CIKM_sparql_autocompletion_BKKKS_2022.pdf)) | Yes, as an ordinary scoped `graph-select` built by a client. The patterns would be a derived atom per graph. It costs a scan on Oxigraph, so it fits small stores and needs a budget |
| Live query analysis | Pushes the running plan, with rows and times per operator, every 50 ms ([`RuntimeParameters.h:133-135`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/global/RuntimeParameters.h#L133-L135)) | Partly. spareval can report a plan with counts after a run. A live feed would need hooks in the evaluator. It must be readable only by the caller who ran the query, which is the lesson of §4 |
| Materialized views | Stores a SELECT result as its own sorted permutation and rewrites matching queries to it. It is read-only after updates ([docs](https://docs.qlever.dev/materialized-views/)) | Yes. It is close to the cache bundle and ordered-read designs: a derived atom keyed by the graphs it reads and cut when one changes. That is better than QLever's, which goes stale |
| Text search joined with SPARQL | `ql:contains-word` and `ql:contains-entity` join a word index to triples ([CIKM'17](https://ad-publications.cs.uni-freiburg.de/CIKM_qlever_BB_2017.pdf)) | ikigai-store already has `urn:iki:store:text-index:graph:{graph}`. The idea to take is the join of text hits and triples in one query, scoped per graph, which QLever's own `SERVICE ql:text` fails to do |
| Spatial joins | A spatial join with its own geometry tests. It joined 1.4B OSM geometries in under 3 h, where they say PostGIS takes weeks ([SIGSPATIAL'25](https://ad-publications.cs.uni-freiburg.de/SIGSPATIAL_spatialjoin_BBK_2025.pdf), the authors' own) | Not for now: no ikigai use asks for geometry |
| Sparqloscope | Builds about 105 feature-isolating SELECT queries from any dataset's own statistics: joins, OPTIONAL, MINUS, EXISTS, GROUP BY, paths, string, numeric and date functions, REGEX, export ([ISWC'25](https://ad-publications.cs.uni-freiburg.de/ISWC_sparqloscope_BKTU_2025.pdf)). It does not cover FROM, GRAPH or updates | Yes, and worth doing first. Run it over our own Oxigraph stores to see which features fall off a cliff. The vendor run above suggests most of them at 500M. It needs our own graph-scoped variants added, since Sparqloscope has none |

## 10. Project health

- **License.** QLever is Apache-2.0
  ([`LICENSE`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/LICENSE),
  [`NOTICE`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/NOTICE)).
  Its dependencies come through Conan and CMake FetchContent
  ([`conanfile.txt`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/conanfile.txt),
  [`CMakeLists.txt:821`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/CMakeLists.txt#L821)):
  Boost, ICU, OpenSSL, zstd, abseil, s2geometry, antlr4, re2, nlohmann/json, yaml-cpp, ctre, fsst,
  range-v3 and opentelemetry-cpp. The repository states the license of only one bundled file (Boost,
  `src/util/blockSort`). The others were not checked by reading. As commonly published, these
  projects use permissive licenses, but a release of ours would need a real license audit.
- **Releases.**

  | Release | Date |
  |---|---|
  | v0.5.42 | 2026-01-12 |
  | v0.5.44 | 2026-01-21 |
  | v0.5.45 | 2026-02-22 |
  | v0.5.46 | 2026-04-16 |
  | v0.5.47 | 2026-04-27 |
  | v0.5.48 | 2026-06-10 |
  | v0.5.49 | 2026-07-07 |
  | v0.5.50 | 2026-07-14 |
  | v0.6.0 | 2026-08-13 |
  | v0.7.0 | 2026-12-04 |

  That is eleven tags this year, ten of them releases. There were 91 commits in the 30 days to
  2026-12-28, and 18 named authors in the last 90 days.
- **Index compatibility.** An index is tied to a format version
  ([`IndexFormatVersion.h:62-102`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/index/IndexFormatVersion.h#L62-L102)).
  - **v0.5.42 to v0.6.0.** All used one format.
  - **v0.7.0.** It moved to a new format. `qlever-upgrade-index` converts the one previous format in
    place
    ([`IndexUpgraderMain.cpp:10-14`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/IndexUpgraderMain.cpp#L10-L14)).
  - **Anything older.** It must be rebuilt from the source data. Plan for a full rebuild on some
    upgrades.
- **Security reports.** GitHub private vulnerability reporting, acknowledged within a week
  ([`SECURITY.md`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/SECURITY.md)).
  Published advisories were not checked. The findings in §4 that look like vulnerabilities in a
  shared deployment were not reported. See the draft below.
- **The arm64 Linux kernel issue.** Linux 7.0 and 7.1 before 7.1.9 on arm64 can stall, crash or
  corrupt data in programs that return memory to the kernel
  ([README](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/README.md#L59-L73)).
  QLever detects such a kernel and stops jemalloc from returning memory, so its memory stays at
  its peak
  ([`KernelBugWorkaround.cpp:55-137`](https://github.com/ad-freiburg/qlever/blob/3555d43ff6c98ab7e46cc97f4efb57452e8a9c48/src/util/KernelBugWorkaround.cpp#L55-L137)).
  A container uses the host's kernel. An arm64 Linux host for QLever must run 7.1.9, 7.2 or a
  fixed distribution kernel.

## Resource map

This applies only if the trial passes and the separate module is adopted. Callers keep the names
they use today. No name a caller uses says which engine answers.

| Name | Who uses it | Same whichever engine answers | New |
|---|---|---|---|
| `urn:iki:store:graph-select`, `graph-ask`, `graph-construct`, `graph-describe` | Callers | Yes | No |
| `urn:cap:store:read:graph:<iri>` | Callers' grants | Yes | No |
| `urn:iki:store:graphs`, `urn:iki:store:graph-info` | Callers | Yes; a sealed graph is listed like any other | No |
| `urn:iki:store:sealed-graph:name:{name}` | Host declaration: graph `{name}` is answered from a sealed, read-only index, given its location and the digest of its release | Not a caller name | Yes |
| `urn:iki:store:sealed-index:name:{name}` | Host declaration of one sealed index: where it is served, its token, its dataset digest | Not a caller name | Yes |

- **Names already in use.** The read scope `urn:cap:store:read:graph:<iri>` already exists. It
  keeps its present form, an IRI after `graph:`, rather than `graph:name:{name}`.
- **Writes.** A write door aimed at a sealed graph is refused as a write to any read-only graph is.
- **The router (ledger #4748).** This is a router split by graph: each graph has one holder, and a
  read over graphs of two holders is refused or joined by ikigai-store. QLever would be one more
  holder, with the extra rule that a holder serving a single sealed dataset is the only kind
  allowed for it. The router should own the `sealed-graph` declaration, so this design adds no
  routing of its own.

## Decisions left for Brian

1. **Should QLever be ruled out as a replacement or a second backend for granted graphs?** Yes.
   Recommendation: rule it out now, for the reasons in §1, §2 and §4.
2. **Should the measured trial below be approved?** Recommendation: approve it, but only if a
   real need for a large public dataset (Wikidata or a corpus) is on the plan. Without such a
   need, skip it and take the ideas in §9.
3. **Should Sparqloscope run against our own Oxigraph stores first?** Recommendation: yes. It
   costs nothing in QLever terms and shows where our own engine stops.
4. **Should the §4 findings be sent to QLever's maintainers as a private report?** The findings
   are the unauthenticated `/watch` cancel, redirects that skip the `SERVICE` allow-list, and the
   token in the log. Recommendation: yes, by a person, through their private reporting. A draft
   is below. Nothing was sent.
5. **If adopted, which way of holding it?** Recommendation: a separate process on loopback, never
   the embedded mode, which would cost us the Rust-only and WebAssembly builds.

## The trial to propose

A person approves and runs this. Nothing of it was done here.

- **Release.** `v0.7.0`, tag commit as published on GitHub. Use the portable Linux x86-64 binary or
  the macOS Apple silicon package from the release page. Before running it:
  - compare its SHA-256 against the checksum published with the release;
  - if no checksum is published, build that tag from source in a throwaway VM and record the commit
    `git rev-parse v0.7.0` gives;
  - record the `qlever-server --version` output and the index format version.
- **Machine.** The same 18-core Mac with 128 GB used on 2026-11-07, so the numbers compare.
  - **Disk.** At least 1 TB free on NVMe.
  - **Second run.** Repeat the run on one Linux x86-64 host with a kernel not affected by the arm64
    issue.
- **Datasets.** Use the same generated ikigai quads at 100M and 1B as the Oxigraph measurement.
  Add DBLP (about 1.3B triples, public) so the results can be compared with published ones. About
  20B (Wikidata) is optional, only if decision 2 names Wikidata.
- **Queries.**
  - (a) The keyed one-entity read across all time windows from 2026-11-07.
  - (b) `COUNT(*)` over the store.
  - (c) ikigai's own scoped reads, with `default-graph-uri` and `named-graph-uri`, compared
    answer for answer against Oxigraph after sorting.
  - (d) The Sparqloscope suite generated for each dataset.
  - (e) One-triple updates, 10,000 in a row, with `--persist-updates`.
  - (f) Each §4 path, to confirm or refute each leak on a two-graph store.
- **Pass lines, set now.**
  - Keyed read at 1B within 2× Oxigraph's 99 ms.
  - `COUNT(*)` at 1B under 5 s, against Oxigraph's 408 s.
  - Sparqloscope at 1B with at least 95% of queries within 5 s.
  - Build at 1B under 1 h, with peak RAM under 64 GB and the index under 150 GB.
  - Answers to (c) identical to Oxigraph's for every query whose data has no triple terms,
    integers beyond 60 bits or non-canonical lexical forms. Every difference is listed.
- **Fail lines, set now.** Any one of these fails the trial:
  - any of the pass lines missed;
  - any §4 leak that the one-index-per-grant rule and the `SERVICE` allow-list do not close;
  - any process crash from a single query;
  - one-triple update latency at the 10,000th write above 50 ms.

  The last line matters only if a sealed graph would ever take writes; for a truly sealed one it
  is recorded, not judged.
- **Time and disk.** About two working days. Peak disk is about 600 GB without Wikidata, or about
  1.2 TB with it (about 500 GB index plus 110 GB download, and a rebuild's second copy).
- **Removal.** Stop the server. Delete the index directory, its `previous.*` directories and the
  `.update-triples` file. Remove the package, or delete the binary and the VM. Confirm with `lsof`
  that nothing still holds the port or files. Record the free disk before and after.

## Draft of a private report to QLever (not sent)

> Three findings at commit 3555d43, read from source, not run:
> (1) `/watch/<queryId>` WebSocket sessions accept `cancel` without any access token, and a
> client may choose the query id through the `Query-Id` header, so one client can watch or cancel
> another's queries (`WebSocketSession.cpp:57-59, 118-130`; `Server.cpp:1149-1157`).
> (2) `SERVICE` checks `service-allowed-iri-prefixes` against the first URL only; redirects are
> followed without a check (`Service.cpp:171-190`; `HttpClient.cpp:342-395`).
> (3) The access token is logged in clear text at startup (`Server.cpp:89-90`).
