//! **The persistent RDF store**: a dataset that survives a process restart, opened from
//! a path instead of rebuilt from its sources on every boot.
//!
//! > I think the original purpose was to have a store that was backed by a persistent
//! > mechanism like the rocksdb implementation. Keep it and we'll migrate it to that.
//! >   — Brian, 2026-09-12
//!
//! Nothing else in the ecosystem does that, and the gap is load-bearing: every host that
//! materializes an expensive graph recomputes it at startup. [`ikigai-sparql`] is a
//! *query* module and is explicit about not owning storage — its `space()` builds a
//! dataset per query and drops it, and `space_with_store(Arc<Store>)` takes a store the
//! **caller** owns without saying where its bytes live. This crate is the answer to
//! *where they live*.
//!
//! ```text
//! urn:iki:store:select           Source  SPARQL SELECT            urn:cap:store:read
//! urn:iki:store:ask              Source  SPARQL ASK               urn:cap:store:read
//! urn:iki:store:construct        Source  SPARQL CONSTRUCT         urn:cap:store:read
//! urn:iki:store:describe         Source  SPARQL DESCRIBE          urn:cap:store:read
//! urn:iki:store:graph-select     Source  SELECT, named graph set  urn:cap:store:read:graph:<iri> each
//! urn:iki:store:graph-ask        Source  ASK, named graph set     urn:cap:store:read:graph:<iri> each
//! urn:iki:store:graph-construct  Source  CONSTRUCT, graph set     urn:cap:store:read:graph:<iri> each
//! urn:iki:store:graph-describe   Source  DESCRIBE, graph set      urn:cap:store:read:graph:<iri> each
//! urn:iki:store:info             Source  backing, size, coverage  urn:cap:store:read
//! urn:iki:store:graphs           Source  readable graph names     urn:cap:store:read* (either)
//! urn:iki:store:graph-info       Source  one graph's size         urn:cap:store:read:graph:<iri>
//! urn:iki:store:dump             Source  every quad, as N-Quads   urn:cap:store:read (broad, ONLY)
//! urn:iki:store:update           Sink    SPARQL UPDATE, all of it urn:cap:store:write
//! urn:iki:store:graph-update     Sink    SPARQL UPDATE, one graph urn:cap:store:write:graph:<iri>
//! urn:iki:store:load             Sink    bulk-load an RDF doc     urn:cap:store:write
//! urn:iki:store:view-select      Source  SELECT, one graph's view urn:cap:store:read:graph:<iri>
//! ```
//!
//! One IRI per query form, following `ikigai-sparql`: the form fixes the result family,
//! so it fixes the declared outputs and the default `as` too, and a query of the other
//! family is refused rather than served under an IRI that promised something else. SELECT
//! and ASK are one family and CONSTRUCT and DESCRIBE the other, so either of a pair is
//! answered under either IRI — deliberately; it is the crossing that is refused.
//!
//! **The namespace is `urn:iki:store:`, born migrated.** The ecosystem is moving 77
//! namespaces under `urn:iki:` one at a time and a brand-new one is the only kind whose
//! migration is free. It is deliberately NOT `urn:sparql:` — that belongs to
//! `ikigai-sparql`, and a host binding both would offer an agent two indistinguishable
//! query actions over two different stores, with the uncapped one answering unrestricted
//! queries.
//!
//! ```no_run
//! use ikigai_store::{space, DurableStore, StoreConfig};
//!
//! # fn demo() -> ikigai_core::Result<()> {
//! # #[cfg(feature = "persistent")] {
//! let config = StoreConfig::load(Some("my-host"))?;
//! let store = DurableStore::open(&config.path)?;   // takes the write lock, for good
//! let one = space(store.clone());                  // bind into a kernel
//! let two = space(store.clone());                  // …and into a second one
//! # }
//! # Ok(()) }
//! ```
//!
//! ⚠ **`open` ONCE per process, then clone the handle** — that is what the `.clone()` is
//! for, and it is the first thing a host gets wrong. RocksDB refuses a second open of the
//! same directory from the *same* process through its own in-process registry, so a host
//! with several kernels (several CLI modes, a test binary with a dozen) written the
//! obvious way gets [`Error::Unavailable`](ikigai_core::Error::Unavailable) on the
//! second. `DurableStore` is `Clone` over an `Arc<Store>`: clones share the dataset, the
//! write lock and the coverage flag. Each kernel still keeps its own cache, though, so a
//! write through one does not cut the other's golden threads: while two spaces are bound
//! neither caches, and a space bound after another has cached a read refuses every
//! request ([`DurableStore::spaces_bound`] has the rule). Bind every space before the
//! first read, and prefer one kernel per process where you can.
//!
//! ⚠ **One space per kernel — never one space shared by several** (ledger #761). Memoize the
//! `DurableStore`, not the space: one `Arc` of the space (or of a composite holding it)
//! handed to two kernels is one binding to this crate and two caches to the kernels, so a
//! write through one leaves the other serving a stale cached read, with no bound and with
//! `info` still saying `covered: true`. This crate cannot see that shape — an endpoint is
//! not told which kernel invoked it — so the rule above is the only protection there is.
//!
//! # Getting a value in without it becoming syntax
//!
//! A query and an update are strings, so a consumer interpolating user text into one is
//! standing on a security boundary whether it means to be or not. [`sparql`] is the one
//! answer: `bindings=` for queries, where the value never reaches the parser, and term
//! constructors for updates, where oxigraph offers no binding and this crate will not
//! fake one by rewriting text. Nothing there escapes anything — it builds RDF terms and
//! lets oxigraph serialize them, because the only correct escaper for a grammar is the
//! one that owns the grammar.
//!
//! # SPARQL text is bounded before it is parsed
//!
//! oxigraph's parser and evaluator recurse, and a stack overflow aborts the whole process,
//! so every door that parses caller text refuses one over [`limits::MAX_SPARQL_BYTES`],
//! nested deeper than [`limits::MAX_SPARQL_NESTING`], or nesting triple terms deeper than
//! [`depth::MAX_RDF_NESTING`], and parses and evaluates the rest on a
//! thread whose stack is sized for it. [`limits`] has the measurements and the one subtle
//! part — a `<` can be an IRI or a less-than, and the scan follows both (ledger #915).
//!
//! # …and so is a loaded document's triple-term depth
//!
//! In a build with RDF 1.2 on, oxrdf copies a nested triple term recursively inside the
//! parser, so `urn:iki:store:load` scans a document for `<<( … )>>` nesting (or
//! `rdf:parseType="Triple"` elements) before parsing it and refuses one past
//! [`depth::MAX_RDF_NESTING`], reading it as the parser's lexer does. SPARQL `LOAD <url>` is
//! refused at both update doors: oxigraph would fetch and parse the document itself, with
//! nothing between the two for a scan to stand in (ledger #992).
//!
//! # …and `SERVICE` never leaves the process
//!
//! A host whose graph enables `oxigraph/http-client` (any host linking `ikigai-shacl`: rudof
//! turns it on) gives every plain `SparqlEvaluator` an HTTP service handler, so `SERVICE
//! <http://…>` in a caller's query would be an outbound request no `urn:cap:net:*` gates. Every
//! evaluator here installs a refusing handler instead, which works with or without the feature,
//! and every door refuses a query or update containing `SERVICE` before evaluating it, as an
//! `InvalidArgument` (ledger #1083). [`service`] has the details, and exports the refusing
//! evaluator and the door checks for any crate that builds its own SPARQL evaluator.
//!
//! # …and evaluated within a time budget
//!
//! Inside those bounds oxigraph is still superlinear (a 3 KB property path plans for 19 s, a
//! 118-byte cross product runs for minutes). So the parsed algebra is bounded before oxigraph
//! plans it, and every evaluation runs within a budget the host sets per door through the
//! capability (a request's `budget=` can only lower it): the caller is answered with a typed
//! `Error::OverBudget` at the budget (never retried; an update still waiting for the writes
//! ahead of it is answered `Error::Timeout`), the evaluation is cancelled, and an update that
//! runs out of time writes nothing. [`budget`] has the numbers, the default and its evidence, and —
//! as plainly — what oxigraph still cannot be stopped partway through (ledger #964).
//!
//! # …and answered within a size bound
//!
//! A deadline bounds how long, not how much: a 49-byte cross product serializes 567 MB in
//! 2.2 s. So every query door counts its answer while serializing it — rows (triples for a
//! graph) and bytes; ASK is exempt — and refuses past the bound with an `InvalidArgument`,
//! never a truncated answer. The base is 100,000 rows and 16 MiB, a
//! `urn:cap:store:answer:*` grant raises it to the ceiling (10,000,000 rows, 1 GiB; root gets
//! that), and a request's `max_rows=` / `max_bytes=` can only lower it. [`budget`] section 4
//! has the contract, shared with `ikigai-sparql` (ledger #970).
//!
//! # A tenancy boundary: scopes narrower than the whole dataset
//!
//! [`CAP_WRITE`] is all-or-nothing, so a module layered over this store makes its callers
//! hold `DROP ALL` to append one triple. `urn:iki:store:graph-update` is the narrow door:
//! an arbitrary UPDATE confined to one named graph under
//! [`cap_write_graph(graph)`](cap_write_graph). The scope is enforced on **effects, not
//! syntax** — the update runs against a private copy of that graph and is refused in full
//! if anything lands elsewhere — which is what makes it exact against
//! `DELETE WHERE { GRAPH ?g { … } }` and against a bare `INSERT DATA` that names no graph
//! at all. The mechanism and its costs are in `src/confine.rs`.
//!
//! ★ **A `WHERE` is a read, so an update with one needs the read grant too** — on the
//! scoped door `cap_read_graph(graph)` beside the write grant, on the broad door
//! [`CAP_READ`] beside [`CAP_WRITE`]. It is decided on the update's text before anything
//! is evaluated, a refusal never quotes data, and a caller that may not read is not told
//! what a scoped update or a load added. `INSERT DATA`, `DELETE DATA`, `CLEAR`, `DROP` and `CREATE` stay
//! write-only. (Ledger #751: a write-only grant could read `G` through the refusal text,
//! and then through refused-or-not.)
//!
//! [`CAP_READ`] is the matching problem in the other direction, and leaving it unsolved
//! left the boundary with a **documented bypass**: a module enforcing its own read
//! capability over the graph it owns could be gone around by a caller who holds the broad
//! grant and queries this store directly. `urn:iki:store:graph-{select,ask,construct,
//! describe}` close it under [`cap_read_graph(graph)`](cap_read_graph). That half is
//! confined **by construction** rather than by inspection: a query's dataset is a
//! first-class thing in SPARQL, so `graph=G` is set on the prepared query as exactly
//! `FROM <G> FROM NAMED <G>` and nothing is copied or diffed. `src/scope.rs` has the
//! mechanism, the per-shape probes, and the one surprise — `DESCRIBE` reads the dataset's
//! default graph and nothing else, upstream, in both doors.
//!
//! # Enumeration: the one question a scoped read cannot ask
//!
//! A graph-scoped read is confined to a graph the caller **already named**, so it can
//! enumerate nothing — and a module that partitions its state by graph then has no way to
//! answer *which partitions are there*. `urn:iki:store:graphs` is that answer: the
//! named graphs that exist in this store **and** that the caller may read, sorted, one IRI
//! per line, for a tenant and for root alike.
//!
//! ★ It is deliberately the **intersection** and not "what you may read". The may-read
//! half is already in the caller's hands — it *is* the caller's capability — so the only
//! new information is existence, and existence is disclosed only for graphs the caller
//! holds a grant for. A caller learns nothing about a graph it cannot read, not even that
//! there is one. [`CAP_READ_ANY`] is the declared scope and why it is spelled the way it
//! is; `GraphsEndpoint` in `src/endpoints.rs` carries the full argument.
//!
//! # One writer per directory — the constraint that shapes everything here
//!
//! RocksDB permits one writer per directory and enforces it with a `LOCK` file. That is
//! a property of the storage engine, not a detail, and it decides what this module is:
//!
//! - `DurableStore::open` (feature `persistent`) takes the lock **for the life of the
//!   process** and does not
//!   give it back. A second host trying the same directory gets a legible
//!   [`Error::Unavailable`](ikigai_core::Error::Unavailable) naming the path, not a
//!   panic out of RocksDB's guts.
//! - So a second process reaches this data **over the wire** — ikigai's IPC and QUIC
//!   transports and mount-over-wire federation — which makes a host binding this module
//!   service-shaped rather than library-shaped.
//! - A read-only opener is **not** the way around that. `Store::open_read_only` succeeds
//!   beside a live writer and is a **frozen snapshot**: it never sees a later commit and
//!   nothing says so. This crate does not offer one.
//!
//! The alternative — open per request, so the lock is held only during a call — was
//! costed against measurement and rejected. `docs/design/handle-model.md` has the
//! numbers, the decision, and what would reopen it. Read it before changing
//! [`DurableStore`].
//!
//! # Cacheable reads, and the one thing that forfeits them
//!
//! One process owning every write is exactly the **coverage** `ikigai-sparql`'s
//! `UPDATE_THREAD` docs name as the missing precondition for caching a shared store. The
//! kernel cuts the thread named after a mutating request's target, so a read that
//! depends on [`UPDATE_THREAD`], [`LOAD_THREAD`] and [`GRAPH_UPDATE_THREAD`] is
//! invalidated by every write the kernel can see — and under `DurableStore::open` there
//! are no others. A read confined to named graphs swaps [`GRAPH_UPDATE_THREAD`] for each
//! graph's [`graph_thread`], so a write to one graph leaves another graph's cached reads
//! alone. ⚠ **Three writing IRIs means three threads**: adding a write door
//! without adding its thread leaves every cacheable read serving stale bytes after a
//! write through it, silently, on the branch that looks like success.
//!
//! ⚠ **Handing out the `Arc<Store>` hands out a writer the kernel cannot see, and the
//! coverage is gone.** That is not held by prose here: it is held by the constructors.
//! `DurableStore::open_shared` returns the handle *at construction* and makes every
//! read `Expiry::Always` for the life of the store; there is no accessor that turns an
//! owned store into a shared one later. The choice is made at the call site, on the line
//! where it is paid for.
//!
//! ★ **A query that makes a volatile call is never cached, whatever the coverage** (ledger
//! #4418). The query doors run `ikigai-rdf`'s shared classifier on the parsed query, and a
//! query that calls `RAND()`, `UUID()`, `STRUUID()`, `BNODE()`, or `NOW()` on a live clock
//! is evaluated and answered uncached, naming each call in the
//! [`NOT_REPEATABLE_NOTE`](endpoints::NOT_REPEATABLE_NOTE) trace note. `LIMIT`/`OFFSET`,
//! `SAMPLE`, `GROUP_CONCAT`, `REDUCED` and CONSTRUCT template blank nodes stay cacheable:
//! this store answers them the same way over unchanged data. So does a `NOW()` under a
//! temporal corridor (`Scope::with_named_at`), rewritten to the corridor's pinned instant,
//! which the cache key holds (ledger #4286).
//! `docs/design/deterministic-sparql.md` says why.
//!
//! ★ **A host that only needs to READ every quad takes a [`SnapshotReader`] instead**
//! ([`DurableStore::reader`], ledger #1732): a consistent snapshot per call and no way to
//! write, so an owned store stays owned and keeps its caching. It is the host's authority (it
//! reads every graph and checks no capability), never a caller's; [`SnapshotReader`] says how
//! a host gates it.
//!
//! ★ **…unless the host can say WHERE the sharer writes.** One bit for the whole store
//! is expensive in a way nothing catches — expiry propagates, so a module reading through
//! `urn:iki:store:graph-select` loses its own caching when its host adds a second face
//! over the same dataset (measured: 1.05 ms per read shared against 32.5 µs owned, on a
//! 250-item graph; `tests/shared_coverage.rs`). A **scoped** read is confined to one
//! named graph by construction and the default graph has no IRI, so a sharer that writes
//! only the default graph cannot change any scoped read's answer.
//! `DurableStore::open_shared_declaring` (feature `persistent`) takes that promise as a
//! [`SharerWrites`] and
//! [`DurableStore::read_is_covered`] applies it per read; the broad faces and
//! `urn:iki:store:info` see everything and stay bare regardless.
//!
//! ⚠⚠ It is a **promise by the host**, and a false one is silent, unbounded staleness —
//! reads cached against threads the sharer's write never cuts. Read [`SharerWrites`]
//! before using it, and pin the promise in the host's own tests with
//! [`DurableStore::reserved_graphs_fingerprint`], which is offered here precisely so
//! that every host does not invent its own.
//!
//! ★ **Writes through a [`SharedWriter`] keep it** (ledger #1209): the writer carries the
//! declaration, and [`SharedWriter::write_declared`] refuses a graph outside it and rolls
//! the whole transaction back. What stays a promise is the raw handle's own writes.
//!
//! # Cache ejection
//!
//! `ikigai-core`'s `cache-ejection.md` stops because there is nowhere durable to put an
//! ejected cache. The bundle is a **file** a second instance imports into its own store
//! — not a shared store, which the one-writer rule forbids, and not a read-only opener,
//! which is frozen. `docs/design/cache-bundle.md` records what that asks of this crate;
//! nothing here exports or imports yet, and deliberately so.
//!
//! # Features
//!
//! | feature | what it adds | cost |
//! | --- | --- | --- |
//! | *(default)* | in-memory only, wasm-clean | — |
//! | `persistent` | `DurableStore::open`, the RocksDB backend | `oxrocksdb-sys` (~494 s of CPU on a cache miss) and `libclang` in the toolchain |
//!
//! ⚠ **`persistent` is a no-op on wasm, by construction.** RocksDB is native-linked, so
//! the durable constructors are gated off wasm entirely and a call there is a compile
//! error rather than a runtime fallback. That is not tidiness: a wasm-only fallback
//! branch would be code nothing lints, which is the failure family constitution 9c is
//! about. The wasm face is `DurableStore::in_memory`, or a durable store over the wire.
//!
//! The same trade `ikigai-cli` makes for `quic` and `web`: in-memory is the default so
//! the wasm face and cheap tests survive, and the heavy backend is opted into.
//!
//! ⚠ **Cargo feature unification is global and additive**, and `rocksdb` is a *default*
//! feature of `oxigraph` that this crate turns off. The moment any crate in a host's
//! graph enables `persistent` (or `oxigraph/rocksdb` directly), every other `oxigraph`
//! consumer in that build gets the RocksDB backend too, `ikigai-sparql`'s copy included.
//! That is exactly what makes the `space_with_store` composition work — one `Store` type
//! either way — and it means "off by default" is a property of the whole build, not of
//! this crate.
//!
//! [`ikigai-sparql`]: https://crates.io/crates/ikigai-sparql

pub mod budget;
pub mod config;
pub(crate) mod confine;
pub mod depth;
pub mod endpoints;
pub mod limits;
mod now;
mod repeatable;
pub(crate) mod scope;
pub mod service;
pub mod sparql;
pub mod store;
#[cfg(feature = "text-index")]
pub mod text;
mod transfer;
pub mod view;

pub use budget::{AnswerBudget, EvaluationBudget, TimeBudget};
pub use config::StoreConfig;
pub use endpoints::{
    cap_read_graph, cap_write_graph, graph_thread, space, CAP_READ, CAP_READ_ANY, CAP_READ_GRAPH,
    CAP_WRITE, CAP_WRITE_GRAPH, GRAPH_UPDATE_THREAD, LOAD_THREAD, UPDATE_THREAD,
};
pub use store::{
    Backing, DeclaredTransaction, DurableStore, GraphFingerprint, QuadIter, SharedWriter,
    SharerWrites, SnapshotReader, StorageError, Store, Transaction, UndeclaredGraph,
};
#[cfg(feature = "text-index")]
pub use text::{TextEnrollment, TextHit, TextQuery};
pub use view::{view_thread, ViewDefinition};
