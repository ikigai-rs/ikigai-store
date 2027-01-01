//! A full-text index over the graphs and predicates the host enrolls (ledger #4128), behind
//! the `text-index` feature. The design is ikigai-ledger `docs/design/text-index.md`.
//!
//! - **One index per enrolled named graph**, never one shared index with a graph field: BM25
//!   statistics of a shared index would let a reader of one graph watch another fill up.
//! - **A document is one (subject, predicate, literal)** of an enrolled graph under an enrolled
//!   predicate, keyed by a hash of the three. Words only, with positions, so phrases work. No
//!   text is stored: a hit names the subject, the predicate, the graph and a score, and the
//!   text itself is read from the store under the caller's grant.
//! - **Kept current from the scoped write door's own difference**: `graph-update` hands every
//!   quad it removed and added to `TextIndexes::apply`, under the store's write lock. A broad
//!   update or load computes no difference, so it marks every enrolled graph stale and rebuilds
//!   it in the background (`TextIndexes::all_stale`).
//! - **Derived, never the only copy of anything.** On open, a missing index, another format, a
//!   different enrollment or a missing clean-close marker marks the graph stale and rebuilds it.
//!   A stale or building graph answers "no index", so a caller falls back to the scan.
//! - **Writers open on demand.** The store commits and closes idle writers on the timer
//!   and reclaims the least recently used idle writer when all slots are occupied.
//! - **Commits on a one-second timer**, and before any search that finds a write since the
//!   last commit, so an answer never misses a committed write.
//!
//! ⚠ Nothing tantivy-specific leaks into the names or the faces: another index (files,
//! documents, vectors) can serve the same contract.

#[cfg(test)]
mod merge_tests;
mod writers;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use oxigraph::model::{NamedNode, NamedOrBlankNode, Quad, Term};
use oxigraph::store::Store;
use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
use tantivy::query::{Bm25StatisticsProvider, BooleanQuery, Occur, PhraseQuery, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Schema, Value, STORED, STRING, TEXT};
use tantivy::tokenizer::TokenStream;
use tantivy::{
    Index, IndexReader, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term as IxTerm,
};

/// The on-disk format this crate writes. A different number on open means rebuild.
///
/// 2: a document's key hashes the literal's whole term, language tag and datatype included;
/// format 1 hashed only its text, so two literals differing only in tag shared one document.
///
/// 3: the same documents; bumped so every index 0.6.3 and earlier wrote is rebuilt once on
/// open (ledger #4448): a build overlapping a scoped write could leave such an index holding
/// one literal's document twice.
pub const TEXT_INDEX_FORMAT: u32 = 3;

/// The analyzer, named in the fingerprint and in `urn:iki:store:text-enrollment`.
const ANALYZER: &str = "words: split on non-alphanumerics, lowercased, no stemming";

/// How many times a build runs in a row when the index it committed does not hold the number
/// of documents it added, before it leaves the graph stale and retries later
/// ([`RETRY_FIRST`]).
const BUILD_ATTEMPTS: usize = 3;

/// How long a graph left stale by a failed build waits before its build runs again; each
/// further failure doubles the wait, up to [`RETRY_LONGEST`].
const RETRY_FIRST: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(1)
};

/// The longest wait between two builds of a graph whose builds keep failing.
const RETRY_LONGEST: Duration = if cfg!(test) {
    Duration::from_millis(80)
} else {
    Duration::from_secs(300)
};

/// How long written documents may wait before a commit makes them searchable.
pub const COMMIT_INTERVAL: Duration = Duration::from_secs(1);

/// The smallest writer budget tantivy accepts, per graph.
const WRITER_BYTES: usize = 15_000_000;
// Closed graphs above this threshold are merged by the bounded background queue.
const MERGE_SEGMENT_THRESHOLD: usize = 16;

/// The meta file beside each graph's index.
const META: &str = "ikigai-text-index.json";

/// Which graphs and predicates are indexed: the host's configuration, never a caller's.
///
/// ★ Nothing is enrolled by default. A prefix pattern never enrolls a graph whose IRI ends in
/// `:deleted` (a graveyard) or `:session` (session summaries, which have their own grant): such
/// a graph is indexed only if named exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct TextEnrollment {
    exact: Vec<String>,
    prefixes: Vec<String>,
    predicates: BTreeMap<String, f32>,
    writer_limit: usize,
    writer_idle: Duration,
}

impl Default for TextEnrollment {
    fn default() -> Self {
        Self {
            exact: Vec::new(),
            prefixes: Vec::new(),
            predicates: BTreeMap::new(),
            writer_limit: 8,
            writer_idle: Duration::from_secs(5),
        }
    }
}

impl TextEnrollment {
    /// Nothing enrolled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Limit open text writers per store (default 8, minimum 2). One and zero
    /// select two, reserving a place for writes while a build runs.
    pub fn writer_limit(mut self, limit: usize) -> Self {
        self.writer_limit = limit.max(2);
        self
    }

    /// Close writers after this much inactivity (default 5 seconds).
    /// The once-per-second commit timer checks for idle writers.
    pub fn writer_idle(mut self, idle: Duration) -> Self {
        self.writer_idle = idle;
        self
    }

    /// Enroll one named graph.
    pub fn graph(mut self, iri: impl Into<String>) -> Self {
        self.exact.push(iri.into());
        self
    }

    /// Enroll every named graph whose IRI starts with `prefix`, except graveyards and
    /// session-summary graphs (see the type docs).
    pub fn graphs_starting_with(mut self, prefix: impl Into<String>) -> Self {
        self.prefixes.push(prefix.into());
        self
    }

    /// Index this predicate's literals, at weight 1.
    pub fn predicate(self, iri: impl Into<String>) -> Self {
        self.predicate_weighted(iri, 1.0)
    }

    /// Index this predicate's literals; a hit through it scores `weight` times its BM25 score
    /// (the ledger weighs a title match 2x).
    pub fn predicate_weighted(mut self, iri: impl Into<String>, weight: f32) -> Self {
        self.predicates.insert(iri.into(), weight);
        self
    }

    /// Whether `graph` is enrolled.
    pub fn enrolls(&self, graph: &str) -> bool {
        if self.exact.iter().any(|g| g == graph) {
            return true;
        }
        let reserved = graph.ends_with(":deleted") || graph.ends_with(":session");
        !reserved && self.prefixes.iter().any(|p| graph.starts_with(p.as_str()))
    }

    fn weight(&self, predicate: &str) -> Option<f32> {
        self.predicates.get(predicate).copied()
    }

    /// What an index built under this enrollment depends on: a change means rebuild.
    fn fingerprint(&self) -> String {
        let preds: Vec<String> = self.predicates.keys().map(|p| format!("<{p}>")).collect();
        format!("v{TEXT_INDEX_FORMAT}; {ANALYZER}; {}", preds.join(" "))
    }

    /// The text of `urn:iki:store:text-enrollment`.
    pub(crate) fn describe_lines(&self) -> String {
        let mut out = String::new();
        for g in &self.exact {
            out.push_str(&format!("graph: <{g}>\n"));
        }
        for p in &self.prefixes {
            out.push_str(&format!(
                "graphs starting with: {p} (except those ending in :deleted or :session)\n"
            ));
        }
        for (p, w) in &self.predicates {
            out.push_str(&format!("predicate: <{p}> weight {w}\n"));
        }
        out.push_str(&format!("analyzer: {ANALYZER}\n"));
        if self.exact.is_empty() && self.prefixes.is_empty() {
            out.push_str("enrolled graphs: none\n");
        }
        out
    }
}

/// One hit: index-neutral, so any index can serve the same contract.
#[derive(Clone, Debug, PartialEq)]
pub struct TextHit {
    /// The subject's IRI, or `_:id` for a blank node.
    pub subject: String,
    /// The predicate's IRI.
    pub predicate: String,
    /// The graph's IRI.
    pub graph: String,
    /// Higher is more relevant; comparable within one answer only.
    pub score: f32,
}

/// What a search asks.
#[derive(Clone, Debug, Default)]
pub struct TextQuery {
    /// Words, any order; every one must occur unless `any`.
    pub words: Option<String>,
    /// Match a document with any of `words` rather than all of them.
    pub any: bool,
    /// Words that must occur in order and next to each other, in one literal.
    pub phrase: Option<String>,
    /// Only these predicates, when non-empty.
    pub predicates: Vec<String>,
    /// The most hits answered.
    pub limit: usize,
}

/// Why a search could not be answered by an index.
#[derive(Debug)]
pub enum SearchError {
    /// These graphs have no ready index (not enrolled, stale, or building): use the scan.
    NoIndex(Vec<(String, &'static str)>),
    /// The query has no word to look for.
    NoWords(&'static str),
    /// The index failed.
    Index(String),
}

/// The state of one graph's index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// Answers searches.
    Ready,
    /// Waiting for a rebuild; searches answer "no index".
    Stale,
    /// Being rebuilt; searches answer "no index".
    Building,
}

impl IndexState {
    fn word(self) -> &'static str {
        match self {
            IndexState::Ready => "ready",
            IndexState::Stale => "stale",
            IndexState::Building => "building",
        }
    }
}

#[derive(Clone, Copy)]
struct Fields {
    key: Field,
    subject: Field,
    predicate: Field,
    word: Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let key = b.add_text_field("key", STRING);
    let subject = b.add_text_field("subject", STRING | STORED);
    let predicate = b.add_text_field("predicate", STRING | STORED);
    let word = b.add_text_field("word", TEXT);
    (
        b.build(),
        Fields {
            key,
            subject,
            predicate,
            word,
        },
    )
}

struct GraphIndex {
    graph: String,
    index: Index,
    reader: IndexReader,
    state: Mutex<IndexState>,
    /// Set only while holding state; lets reads use the current index during compaction.
    compacting: AtomicBool,
    compact_queued: AtomicBool,
    /// Documents added or deleted since the last commit.
    pending: AtomicUsize,
    /// Bumped by every change, so a rebuild that raced a write knows to run again.
    generation: AtomicU64,
    dir: Option<PathBuf>,
}

/// Every enrolled graph's index for one store.
pub struct TextIndexes {
    enrollment: TextEnrollment,
    root: Option<PathBuf>,
    store: Arc<Store>,
    fields: Fields,
    schema: Schema,
    graphs: Mutex<HashMap<String, Arc<GraphIndex>>>,
    writers: writers::Writers,
    rebuilds: Arc<RebuildQueue>,
    me: Weak<TextIndexes>,
    /// Builds that will add one document too many, to test the repair of a miscount.
    #[cfg(test)]
    faults: AtomicUsize,
    #[cfg(test)]
    finish_build_hook: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

#[derive(Default)]
struct RebuildQueue {
    state: Mutex<RebuildQueueState>,
    changed: Condvar,
}

#[derive(Default)]
struct RebuildQueueState {
    jobs: VecDeque<(Weak<GraphIndex>, Instant, Duration, bool)>,
    workers: usize,
}

impl std::fmt::Debug for TextIndexes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextIndexes")
            .field("enrollment", &self.enrollment)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

fn ix(e: impl std::fmt::Display) -> String {
    format!("text index: {e}")
}

/// A stable 128-bit FNV-1a, so a key survives a toolchain upgrade. `literal` is the literal's
/// whole term in N-Triples form: `"x"@en` and `"x"@fr` are two quads, so two documents.
fn key_of(subject: &str, predicate: &str, literal: &str) -> String {
    let mut h: u128 = 0x6c62272e07bb014262b821756295c58d;
    for part in [subject, "\u{0}", predicate, "\u{0}", literal] {
        for b in part.as_bytes() {
            h ^= u128::from(*b);
            h = h.wrapping_mul(0x0000000001000000000000000000013B);
        }
    }
    format!("{h:032x}")
}

fn subject_text(s: &NamedOrBlankNode) -> String {
    match s {
        NamedOrBlankNode::NamedNode(n) => n.as_str().to_string(),
        NamedOrBlankNode::BlankNode(b) => format!("_:{}", b.as_str()),
    }
}

impl TextIndexes {
    /// Open the indexes of `enrollment` over `store`: on disk under `root`, or in memory.
    /// Every enrolled graph the store already holds is opened now, and rebuilt in the
    /// background unless its index is current and was closed cleanly.
    pub(crate) fn open(
        store: Arc<Store>,
        root: Option<PathBuf>,
        enrollment: TextEnrollment,
    ) -> Result<Arc<Self>, String> {
        let (schema, fields) = schema();
        let this = Arc::new_cyclic(|me| TextIndexes {
            enrollment,
            root,
            store,
            fields,
            schema,
            graphs: Mutex::new(HashMap::new()),
            writers: writers::Writers::default(),
            rebuilds: Arc::new(RebuildQueue::default()),
            me: me.clone(),
            #[cfg(test)]
            faults: AtomicUsize::new(0),
            #[cfg(test)]
            finish_build_hook: Mutex::new(None),
        });
        for graph in this.enrolled_graphs_in_store()? {
            this.index_for(&graph)?;
        }
        spawn_commit_timer(Arc::downgrade(&this));
        Ok(this)
    }

    /// The host's enrollment.
    pub(crate) fn enrollment(&self) -> &TextEnrollment {
        &self.enrollment
    }

    fn enrolled_graphs_in_store(&self) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for g in self.store.named_graphs() {
            if let NamedOrBlankNode::NamedNode(n) = g.map_err(ix)? {
                if self.enrollment.enrolls(n.as_str()) {
                    out.push(n.as_str().to_string());
                }
            }
        }
        Ok(out)
    }

    fn dir_for(&self, graph: &str) -> Option<PathBuf> {
        self.root
            .as_ref()
            .map(|r| r.join(format!("g{}", key_of(graph, "", ""))))
    }

    /// The graph's index, opened (and if need be rebuilt) on first use; `None` if not enrolled.
    fn index_for(&self, graph: &str) -> Result<Option<Arc<GraphIndex>>, String> {
        if !self.enrollment.enrolls(graph) {
            return Ok(None);
        }
        let mut graphs = self.graphs.lock().expect("text index map");
        if let Some(g) = graphs.get(graph) {
            return Ok(Some(Arc::clone(g)));
        }
        let dir = self.dir_for(graph);
        let (index, current) = match &dir {
            None => (Index::create_in_ram(self.schema.clone()), false),
            Some(dir) => self.open_dir(dir)?,
        };
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(ix)?;
        // ★ A clean, current index must also hold one document per enrolled literal the store
        // holds: an index that drifted (one a build raced, ledger #4448) is rebuilt, not
        // trusted forever.
        // A new empty reader already answers an empty graph. Stop at the
        // first enrolled literal in that case, leaving the full scan to fill.
        let held = reader.searcher().num_docs();
        let current = (current || held == 0) && self.matches_count(graph, held).unwrap_or(false);
        let g = Arc::new(GraphIndex {
            graph: graph.to_string(),
            index,
            reader,
            state: Mutex::new(if current {
                IndexState::Ready
            } else {
                IndexState::Stale
            }),
            compacting: AtomicBool::new(false),
            compact_queued: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            dir,
        });
        // Keep the dirty marker for the whole session, even when no writer
        // is open: a crash can precede apply() after a same-size RDF update.
        self.write_meta(&g, false)?;
        graphs.insert(graph.to_string(), Arc::clone(&g));
        drop(graphs);
        if !current {
            self.spawn_rebuild(Arc::clone(&g));
        }
        Ok(Some(g))
    }

    /// Open `dir` if its meta says it is current and was closed cleanly; otherwise empty it.
    #[allow(clippy::disallowed_methods)] // ambient: fs: only the text-index subdirectory of the store's own directory, which the host passed to DurableStore::open
    fn open_dir(&self, dir: &PathBuf) -> Result<(Index, bool), String> {
        let meta = std::fs::read_to_string(dir.join(META)).ok();
        let current = meta
            .as_deref()
            .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
            .is_some_and(|m| {
                m["format"] == TEXT_INDEX_FORMAT
                    && m["fingerprint"] == self.enrollment.fingerprint()
                    && m["clean"] == true
            });
        if !current && dir.exists() {
            std::fs::remove_dir_all(dir).map_err(ix)?;
        }
        std::fs::create_dir_all(dir).map_err(ix)?;
        let mmap = MmapDirectory::open(dir).map_err(ix)?;
        match Index::open_or_create(mmap, self.schema.clone()) {
            Ok(index) => Ok((index, current)),
            Err(_) if current => {
                std::fs::remove_dir_all(dir).map_err(ix)?;
                self.open_dir(dir).map(|(i, _)| (i, false))
            }
            Err(e) => Err(ix(e)),
        }
    }

    #[allow(clippy::disallowed_methods)] // ambient: fs: only the text-index subdirectory of the store's own directory
    fn write_meta(&self, g: &GraphIndex, clean: bool) -> Result<(), String> {
        if let Some(dir) = &g.dir {
            let meta = serde_json::json!({
                "format": TEXT_INDEX_FORMAT,
                "fingerprint": self.enrollment.fingerprint(),
                "graph": g.graph,
                "clean": clean,
            });
            std::fs::write(dir.join(META), meta.to_string()).map_err(ix)?;
        }
        Ok(())
    }

    fn spawn_rebuild(&self, g: Arc<GraphIndex>) {
        self.spawn_rebuild_after(g, Duration::ZERO);
    }

    /// Queue rebuilds without holding the store alive while they wait.
    fn spawn_rebuild_after(&self, g: Arc<GraphIndex>, wait: Duration) {
        self.queue_job(g, wait, false);
    }

    fn queue_compaction(&self, g: Arc<GraphIndex>) {
        // Serialize the flag with the worker's final segment check, so a close
        // racing that check cannot leave a graph over the threshold unqueued.
        let state = self.rebuilds.state.lock().expect("text rebuild queue");
        let already_queued = g.compact_queued.swap(true, Ordering::SeqCst);
        drop(state);
        if !already_queued {
            self.queue_job(g, Duration::ZERO, true);
        }
    }

    fn queue_job(&self, g: Arc<GraphIndex>, wait: Duration, compact: bool) {
        let queue = &self.rebuilds;
        let mut state = queue.state.lock().expect("text rebuild queue");
        state
            .jobs
            .push_back((Arc::downgrade(&g), Instant::now() + wait, wait, compact));
        if state.workers < self.enrollment.writer_limit - 1 {
            state.workers += 1;
            let queue = Arc::clone(queue);
            let owner = self.me.clone();
            if std::thread::Builder::new()
                .name("ikigai-store text rebuild".into())
                .spawn(move || loop {
                    let mut state = queue.state.lock().expect("text rebuild queue");
                    let job = loop {
                        if owner.strong_count() == 0 || state.jobs.is_empty() {
                            state.workers -= 1;
                            return;
                        }
                        let now = Instant::now();
                        if let Some(i) = state.jobs.iter().position(|(_, at, _, _)| *at <= now) {
                            break state.jobs.remove(i).expect("queued rebuild");
                        }
                        let next = state.jobs.iter().map(|(_, at, _, _)| *at).min().unwrap();
                        (state, _) = queue
                            .changed
                            .wait_timeout(
                                state,
                                next.saturating_duration_since(now)
                                    .min(Duration::from_secs(1)),
                            )
                            .expect("text rebuild queue");
                    };
                    drop(state);
                    let (graph, _, wait, compact) = job;
                    let (Some(me), Some(g)) = (owner.upgrade(), graph.upgrade()) else {
                        continue;
                    };
                    if compact {
                        me.merge_in_background(&g);
                        let mut state = queue.state.lock().expect("text rebuild queue");
                        if g.index
                            .searchable_segment_ids()
                            .is_ok_and(|ids| ids.len() > MERGE_SEGMENT_THRESHOLD)
                        {
                            let retry = if wait.is_zero() {
                                Duration::from_millis(25)
                            } else {
                                (wait * 2).min(Duration::from_secs(1))
                            };
                            state.jobs.push_back((
                                Arc::downgrade(&g),
                                Instant::now() + retry,
                                retry,
                                true,
                            ));
                        } else {
                            g.compact_queued.store(false, Ordering::SeqCst);
                        }
                        queue.changed.notify_all();
                    } else if *g.state.lock().expect("text index state") == IndexState::Stale
                        && me.rebuild(&g).is_err()
                    {
                        me.spawn_rebuild_after(g, (wait * 2).clamp(RETRY_FIRST, RETRY_LONGEST));
                    }
                })
                .is_err()
            {
                state.workers -= 1;
            }
        }
        queue.changed.notify_all();
    }

    // Start the merge while holding a build place, then return the writer to
    // the pool before waiting. Writes can use it during the merge, and an
    // eviction can cancel the merge without waiting for it.
    fn merge_in_background(&self, g: &Arc<GraphIndex>) {
        let Ok(mut lease) = self.background_writer(g) else {
            return;
        };
        if g.commit(lease.writer()).is_err() {
            drop(lease);
            self.mark_stale(g);
            return;
        }
        let Ok(ids) = g.index.searchable_segment_ids() else {
            return;
        };
        if ids.len() <= MERGE_SEGMENT_THRESHOLD {
            return;
        }
        let merge = lease.writer().merge(&ids);
        drop(lease);
        let _ = merge.wait();
    }

    /// Does the reader hold one document per enrolled literal?
    fn matches_count(&self, graph: &str, expected: u64) -> Result<bool, String> {
        let graph = NamedNode::new(graph).map_err(ix)?;
        let mut n = 0;
        for quad in self
            .store
            .quads_for_pattern(None, None, None, Some(graph.as_ref().into()))
        {
            if self.indexes_literal(&quad.map_err(ix)?) {
                n += 1;
                if n > expected {
                    return Ok(false);
                }
            }
        }
        Ok(n == expected)
    }

    /// Rebuild one graph's index from the store's quads, now, until no write raced it and the
    /// committed index holds exactly the documents the build added.
    fn rebuild(&self, g: &Arc<GraphIndex>) -> Result<usize, String> {
        let mut miscounts = 0;
        loop {
            let started = loop {
                let mut state = g.state.lock().expect("text index state");
                if *state == IndexState::Building {
                    return Ok(0);
                }
                if !g.compacting.load(Ordering::SeqCst) {
                    *state = IndexState::Building;
                    break g.generation.load(Ordering::SeqCst);
                }
                drop(state);
                std::thread::sleep(Duration::from_millis(10));
            };
            let result = self.fill(g);
            #[cfg(test)]
            if let Some((reached, resume)) = self.finish_build_hook.lock().unwrap().take() {
                reached.send(()).unwrap();
                resume.recv().unwrap();
            }
            // Read before the generation is checked, so a write after this read is seen there.
            let held = g.reader.searcher().num_docs();
            let mut state = g.state.lock().expect("text index state");
            match result {
                Ok(n) if g.generation.load(Ordering::SeqCst) == started => {
                    if u64::try_from(n).is_ok_and(|n| n == held) {
                        *state = IndexState::Ready;
                        return Ok(n);
                    }
                    miscounts += 1;
                    *state = IndexState::Stale;
                    if miscounts >= BUILD_ATTEMPTS {
                        return Err(ix(format!(
                            "the build of graph <{}>'s text index added {n} documents, but \
                             the index holds {held}, {BUILD_ATTEMPTS} times in a row. Searches \
                             of the graph answer \"no index\" until a build matches; one is \
                             retried in the background, or ask for one through \
                             the graph's `urn:iki:store:text-index:graph:…:rebuild` door",
                            g.graph
                        )));
                    }
                }
                Ok(_) => *state = IndexState::Stale,
                Err(e) => {
                    *state = IndexState::Stale;
                    return Err(e);
                }
            }
        }
    }

    fn fill(&self, g: &Arc<GraphIndex>) -> Result<usize, String> {
        let graph = NamedNode::new(g.graph.as_str()).map_err(ix)?;
        let mut lease = self.background_writer(g)?;
        let writer = lease.writer();
        // ★ Drop what the writer holds uncommitted first (ledger #4448): tantivy's
        // `delete_all_documents` clears only committed segments, so a document a scoped write
        // had added but no commit had made searchable survived it, and this build added the
        // same literal again. Nothing is lost: `apply` runs after the store commits, so the
        // scan below reads every quad whose document is dropped here.
        writer.rollback().map_err(ix)?;
        writer.delete_all_documents().map_err(ix)?;
        let mut n = 0;
        for quad in self
            .store
            .quads_for_pattern(None, None, None, Some(graph.as_ref().into()))
        {
            let quad = quad.map_err(ix)?;
            if let Some(doc) = self.document(&quad) {
                writer.add_document(doc).map_err(ix)?;
                n += 1;
            }
        }
        #[cfg(test)]
        if self.faults.load(Ordering::SeqCst) > 0 {
            self.faults.fetch_sub(1, Ordering::SeqCst);
            let mut doc = TantivyDocument::default();
            doc.add_text(self.fields.key, "fault");
            writer.add_document(doc).map_err(ix)?;
        }
        writer.commit().map_err(ix)?;
        g.reader.reload().map_err(ix)?;
        g.pending.store(0, Ordering::SeqCst);
        // A completed build leaves its place free for future writes.
        lease.close();
        Ok(n)
    }

    fn indexes_literal(&self, quad: &Quad) -> bool {
        matches!(quad.object, Term::Literal(_))
            && self.enrollment.weight(quad.predicate.as_str()).is_some()
    }

    fn key(&self, quad: &Quad) -> Option<String> {
        let Term::Literal(lit) = &quad.object else {
            return None;
        };
        self.enrollment.weight(quad.predicate.as_str())?;
        Some(key_of(
            &subject_text(&quad.subject),
            quad.predicate.as_str(),
            &lit.to_string(),
        ))
    }

    fn document(&self, quad: &Quad) -> Option<TantivyDocument> {
        let key = self.key(quad)?;
        let Term::Literal(lit) = &quad.object else {
            return None;
        };
        let mut doc = TantivyDocument::default();
        doc.add_text(self.fields.key, key);
        doc.add_text(self.fields.subject, subject_text(&quad.subject));
        doc.add_text(self.fields.predicate, quad.predicate.as_str());
        doc.add_text(self.fields.word, lit.value());
        Some(doc)
    }

    /// Apply the difference a scoped write is committing to `graph`. Called under the
    /// store's write lock, so two writes reach the index in the order they reach the store.
    pub(crate) fn apply(&self, graph: &str, removed: &[Quad], added: &[Quad]) {
        let Ok(Some(g)) = self.index_for(graph) else {
            return;
        };
        if !removed.iter().chain(added).any(|q| self.indexes_literal(q)) {
            return;
        }
        let mut state = g.state.lock().expect("text index state");
        g.generation.fetch_add(1, Ordering::SeqCst);
        if g.compacting.load(Ordering::SeqCst) {
            if *state == IndexState::Ready {
                *state = IndexState::Stale;
            }
            return;
        }
        if *state != IndexState::Ready {
            return;
        }
        let mut changed = 0;
        let Ok(mut lease) = self.writer(&g) else {
            drop(state);
            self.mark_stale(&g);
            return;
        };
        let writer = lease.writer();
        for quad in removed {
            if let Some(key) = self.key(quad) {
                writer.delete_term(IxTerm::from_field_text(self.fields.key, &key));
                changed += 1;
            }
        }
        for quad in added {
            if let (Some(key), Some(doc)) = (self.key(quad), self.document(quad)) {
                // Re-adding a quad replaces its document under the same key.
                writer.delete_term(IxTerm::from_field_text(self.fields.key, &key));
                if writer.add_document(doc).is_err() {
                    drop(state);
                    self.mark_stale(&g);
                    return;
                }
                changed += 1;
            }
        }
        // Keep the lease through the count so no build or commit can run
        // between the documents and their count (ledger #4448).
        g.pending.fetch_add(changed, Ordering::SeqCst);
    }

    fn mark_stale(&self, g: &Arc<GraphIndex>) {
        let mut state = g.state.lock().expect("text index state");
        g.generation.fetch_add(1, Ordering::SeqCst);
        if *state == IndexState::Ready {
            *state = IndexState::Stale;
        }
        drop(state);
        self.spawn_rebuild(Arc::clone(g));
    }

    /// A broad update or load wrote something this store cannot name: every enrolled graph is
    /// stale until rebuilt, including graphs it may have created.
    pub(crate) fn all_stale(&self) {
        if let Ok(graphs) = self.enrolled_graphs_in_store() {
            for graph in graphs {
                let _ = self.index_for(&graph);
            }
        }
        let open: Vec<Arc<GraphIndex>> = self
            .graphs
            .lock()
            .expect("text index map")
            .values()
            .cloned()
            .collect();
        for g in open {
            self.mark_stale(&g);
        }
    }

    fn commit(&self, g: &Arc<GraphIndex>) -> Result<(), String> {
        if g.pending.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        if let Some(mut lease) = self.checkout(g, false)? {
            g.commit(lease.writer())?;
        }
        Ok(())
    }

    /// Rebuild `graph`'s index now. `None` if it is not enrolled.
    pub(crate) fn rebuild_now(&self, graph: &str) -> Result<Option<usize>, String> {
        let Some(g) = self.index_for(graph)? else {
            return Ok(None);
        };
        {
            let _state = g.state.lock().expect("text index state");
            g.generation.fetch_add(1, Ordering::SeqCst);
        }
        // Wait out a background rebuild already running, then run one of our own.
        loop {
            let mut state = g.state.lock().expect("text index state");
            if *state != IndexState::Building {
                *state = IndexState::Stale;
                break;
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(10));
        }
        let built = self.rebuild(&g);
        if built.is_err() {
            self.spawn_rebuild_after(Arc::clone(&g), RETRY_FIRST);
        }
        built.map(Some)
    }

    /// Commit, merge away every deleted document, and collect the old files, before
    /// answering: after this, deleted text is gone from the index's files. `None` if not
    /// enrolled. Answers the number of segments merged.
    pub(crate) fn compact(&self, graph: &str) -> Result<Option<usize>, String> {
        let Some(g) = self.index_for(graph)? else {
            return Ok(None);
        };
        // While compaction owns the writer, writes only advance the generation.
        // A raced write is incorporated by a subsequent rebuild.
        let started = loop {
            let state = g.state.lock().expect("text index state");
            if *state != IndexState::Building && !g.compacting.load(Ordering::SeqCst) {
                g.compacting.store(true, Ordering::SeqCst);
                break g.generation.load(Ordering::SeqCst);
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(10));
        };
        let result = (|| {
            let mut lease = self.background_writer(&g)?;
            let writer = lease.writer();
            g.pending.fetch_add(1, Ordering::SeqCst);
            g.commit(writer)?;
            let ids = g.index.searchable_segment_ids().map_err(ix)?;
            let merged = ids.len();
            if !ids.is_empty() {
                writer.merge(&ids).wait().map_err(ix)?;
            }
            writer.garbage_collect_files().wait().map_err(ix)?;
            g.reader.reload().map_err(ix)?;
            Ok(merged)
        })();
        let mut state = g.state.lock().expect("text index state");
        g.compacting.store(false, Ordering::SeqCst);
        let needs_rebuild = result.is_err()
            || g.generation.load(Ordering::SeqCst) != started
            || *state == IndexState::Stale;
        if needs_rebuild && *state != IndexState::Building {
            *state = IndexState::Stale;
        }
        drop(state);
        if needs_rebuild {
            self.spawn_rebuild(Arc::clone(&g));
        }
        result.map(Some)
    }

    /// The text of `urn:iki:store:text-index:graph:{graph}`.
    pub(crate) fn status(&self, graph: &str) -> Result<String, String> {
        let Some(g) = self.index_for(graph)? else {
            return Ok(format!("graph: <{graph}>\nstate: not enrolled\n"));
        };
        let state = *g.state.lock().expect("text index state");
        let searcher = g.reader.searcher();
        let mut text = format!(
            "graph: <{graph}>\nstate: {}\nformat: {TEXT_INDEX_FORMAT}\nfingerprint: {}\n\
             documents: {}\npending: {}\n",
            state.word(),
            self.enrollment.fingerprint(),
            searcher.num_docs(),
            g.pending.load(Ordering::SeqCst),
        );
        let deleted: u64 = searcher
            .segment_readers()
            .iter()
            .map(|r| u64::from(r.num_deleted_docs()))
            .sum();
        text.push_str(&format!(
            "deleted documents awaiting compaction: {deleted}\n"
        ));
        if let Some(dir) = &g.dir {
            text.push_str(&format!("size: {} bytes\n", dir_size(dir)));
        }
        Ok(text)
    }

    /// Search the named graphs' indexes as one: BM25 over their shared statistics, each
    /// graph's own index searched, nothing from any other graph counted.
    ///
    /// The caller has already checked the read grant of EVERY graph in `graphs`.
    pub(crate) fn search(
        &self,
        graphs: &[NamedNode],
        q: &TextQuery,
    ) -> Result<Vec<TextHit>, SearchError> {
        let mut ready = Vec::new();
        let mut missing = Vec::new();
        for graph in graphs {
            match self.index_for(graph.as_str()).map_err(SearchError::Index)? {
                None => missing.push((graph.as_str().to_string(), "not enrolled")),
                Some(g) => {
                    let state = *g.state.lock().expect("text index state");
                    if state == IndexState::Ready {
                        ready.push(g);
                    } else {
                        missing.push((graph.as_str().to_string(), state.word()));
                    }
                }
            }
        }
        if !missing.is_empty() {
            return Err(SearchError::NoIndex(missing));
        }
        let query = self.query(&ready, q)?;
        for g in &ready {
            self.commit(g).map_err(SearchError::Index)?;
        }
        let searchers: Vec<Searcher> = ready.iter().map(|g| g.reader.searcher()).collect();
        let stats = UnionStatistics(&searchers);
        let mut hits = Vec::new();
        for (g, searcher) in ready.iter().zip(&searchers) {
            let all = usize::try_from(searcher.num_docs())
                .unwrap_or(usize::MAX)
                .max(1);
            let top = searcher
                .search_with_statistics_provider(
                    &*query,
                    &TopDocs::with_limit(all).order_by_score(),
                    &stats,
                )
                .map_err(|e| SearchError::Index(ix(e)))?;
            for (score, addr) in top {
                let doc: TantivyDocument =
                    searcher.doc(addr).map_err(|e| SearchError::Index(ix(e)))?;
                let get = |f| {
                    doc.get_first(f)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                let predicate = get(self.fields.predicate);
                if !q.predicates.is_empty() && !q.predicates.contains(&predicate) {
                    continue;
                }
                let weight = self.enrollment.weight(&predicate).unwrap_or(1.0);
                hits.push(TextHit {
                    subject: get(self.fields.subject),
                    predicate,
                    graph: g.graph.clone(),
                    score: score * weight,
                });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.graph.cmp(&b.graph))
                .then_with(|| a.subject.cmp(&b.subject))
                .then_with(|| a.predicate.cmp(&b.predicate))
        });
        hits.truncate(q.limit);
        Ok(hits)
    }

    fn tokens(&self, g: &GraphIndex, text: &str) -> Result<Vec<IxTerm>, SearchError> {
        let mut analyzer = g
            .index
            .tokenizer_for_field(self.fields.word)
            .map_err(|e| SearchError::Index(ix(e)))?;
        let mut stream = analyzer.token_stream(text);
        let mut out = Vec::new();
        while stream.advance() {
            out.push(IxTerm::from_field_text(
                self.fields.word,
                &stream.token().text,
            ));
        }
        Ok(out)
    }

    fn query(
        &self,
        ready: &[Arc<GraphIndex>],
        q: &TextQuery,
    ) -> Result<Box<dyn Query>, SearchError> {
        let Some(g) = ready.first() else {
            return Err(SearchError::NoWords("no graph was named"));
        };
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        if let Some(words) = &q.words {
            let terms = self.tokens(g, words)?;
            if terms.is_empty() {
                return Err(SearchError::NoWords("`words` holds no word"));
            }
            let occur = if q.any { Occur::Should } else { Occur::Must };
            let inner: Vec<(Occur, Box<dyn Query>)> = terms
                .into_iter()
                .map(|t| {
                    (
                        occur,
                        Box::new(TermQuery::new(t, IndexRecordOption::WithFreqsAndPositions))
                            as Box<dyn Query>,
                    )
                })
                .collect();
            clauses.push((Occur::Must, Box::new(BooleanQuery::new(inner))));
        }
        if let Some(phrase) = &q.phrase {
            let terms = self.tokens(g, phrase)?;
            match terms.len() {
                0 => return Err(SearchError::NoWords("`phrase` holds no word")),
                1 => clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        terms.into_iter().next().expect("one term"),
                        IndexRecordOption::WithFreqsAndPositions,
                    )),
                )),
                _ => clauses.push((Occur::Must, Box::new(PhraseQuery::new(terms)))),
            }
        }
        if clauses.is_empty() {
            return Err(SearchError::NoWords(
                "neither `words` nor `phrase` was given",
            ));
        }
        Ok(Box::new(BooleanQuery::new(clauses)))
    }
}

impl GraphIndex {
    fn commit(&self, writer: &mut IndexWriter) -> Result<(), String> {
        // The lease excludes writes and rebuilds. Keep pending nonzero until
        // the reader sees the commit, including during eviction (ledger #4448).
        if self.pending.load(Ordering::SeqCst) != 0 {
            writer.commit().map_err(ix)?;
            self.reader.reload().map_err(ix)?;
            self.pending.store(0, Ordering::SeqCst);
        }
        Ok(())
    }
}

impl Drop for TextIndexes {
    fn drop(&mut self) {
        let open: Vec<Arc<GraphIndex>> = self
            .graphs
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        for g in open {
            let clean = *g.state.lock().expect("text index state") == IndexState::Ready
                && self.commit(&g).is_ok();
            let _ = self.write_meta(&g, clean);
        }
    }
}

/// Document counts and frequencies summed over exactly the graphs searched, so scores are
/// comparable across a union and say nothing about any other graph.
struct UnionStatistics<'a>(&'a [Searcher]);

impl Bm25StatisticsProvider for UnionStatistics<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let mut n = 0;
        for s in self.0 {
            n += s.total_num_tokens(field)?;
        }
        Ok(n)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        let mut n = 0;
        for s in self.0 {
            n += s.total_num_docs()?;
        }
        Ok(n)
    }

    fn doc_freq(&self, term: &IxTerm) -> tantivy::Result<u64> {
        let mut n = 0;
        for s in self.0 {
            n += Bm25StatisticsProvider::doc_freq(s, term)?;
        }
        Ok(n)
    }
}

fn spawn_commit_timer(indexes: Weak<TextIndexes>) {
    let Some(signal) = indexes.upgrade().map(|i| i.maintenance_signal()) else {
        return;
    };
    std::thread::Builder::new()
        .name("ikigai-store text commit".into())
        .spawn(move || loop {
            let (flag, changed) = &*signal;
            let pending = flag.lock().expect("text maintenance");
            let (mut pending, _) = changed
                .wait_timeout_while(pending, COMMIT_INTERVAL, |pending| !*pending)
                .expect("text maintenance");
            *pending = false;
            drop(pending);
            match indexes.upgrade() {
                Some(i) => i.maintain_writers(),
                None => return,
            }
        })
        .ok();
}

#[allow(clippy::disallowed_methods)] // ambient: fs: sizes the text-index subdirectory of the store's own directory
fn dir_size(dir: &PathBuf) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok()?.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxigraph::model::{GraphName, Literal};

    const GRAPH: &str = "urn:example:ledger:faulty";
    const TITLE: &str = "urn:example:title";

    fn indexes() -> Arc<TextIndexes> {
        let store = Arc::new(Store::new().unwrap());
        for n in 0..3 {
            store
                .insert(&Quad::new(
                    NamedNode::new(format!("urn:item:{n}")).unwrap(),
                    NamedNode::new(TITLE).unwrap(),
                    Literal::new_simple_literal(format!("Title {n}")),
                    GraphName::NamedNode(NamedNode::new(GRAPH).unwrap()),
                ))
                .unwrap();
        }
        let enrollment = TextEnrollment::new()
            .graphs_starting_with("urn:example:ledger:")
            .predicate(TITLE);
        TextIndexes::open(store, None, enrollment).unwrap()
    }

    fn ready_with(indexes: &TextIndexes, documents: usize) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let s = indexes.status(GRAPH).unwrap();
            if s.contains("state: ready\n") && s.contains(&format!("documents: {documents}\n")) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Every build of a run miscounts, so `rebuild` gives up and leaves the graph stale: the
    /// build is retried later, not left stale until some broad write (ledger #4448).
    #[test]
    fn a_graph_whose_builds_miscount_is_built_again_later() {
        let indexes = indexes();
        // Let the build `open` started finish, then make the next run of builds miscount.
        assert!(ready_with(&indexes, 3));
        indexes.faults.store(BUILD_ATTEMPTS + 2, Ordering::SeqCst);
        let refused = indexes.rebuild_now(GRAPH).unwrap_err();
        assert_eq!(
            refused,
            format!(
                "text index: the build of graph <{GRAPH}>'s text index added 3 documents, but \
                 the index holds 4, {BUILD_ATTEMPTS} times in a row. Searches of the graph \
                 answer \"no index\" until a build matches; one is retried in the background, \
                 or ask for one through the graph's \
                 `urn:iki:store:text-index:graph:…:rebuild` door"
            )
        );
        assert!(indexes.status(GRAPH).unwrap().contains("state: stale\n"));
        assert!(
            ready_with(&indexes, 3),
            "a later build heals it: {}",
            indexes.status(GRAPH).unwrap()
        );
        assert_eq!(indexes.faults.load(Ordering::SeqCst), 0);
    }

    /// A build that keeps failing is retried with a growing wait, and a store closed meanwhile
    /// is not held open by the waiting thread.
    #[test]
    fn a_retry_waiting_does_not_hold_the_indexes_open() {
        let indexes = indexes();
        assert!(ready_with(&indexes, 3));
        indexes.faults.store(usize::MAX, Ordering::SeqCst);
        assert!(indexes.rebuild_now(GRAPH).is_err());
        let weak = Arc::downgrade(&indexes);
        drop(indexes);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while weak.strong_count() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the retry held the indexes"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn small_pool(limit: usize, idle: Duration) -> Arc<TextIndexes> {
        TextIndexes::open(
            Arc::new(Store::new().unwrap()),
            None,
            TextEnrollment::new()
                .graphs_starting_with("urn:g:")
                .predicate(TITLE)
                .writer_limit(limit)
                .writer_idle(idle),
        )
        .unwrap()
    }

    fn insert(indexes: &TextIndexes, graph: &str, word: &str) {
        let quad = Quad::new(
            NamedNode::new(format!("urn:item:{word}")).unwrap(),
            NamedNode::new(TITLE).unwrap(),
            Literal::new_simple_literal(word),
            NamedNode::new(graph).unwrap(),
        );
        indexes.store.insert(&quad).unwrap();
        indexes.apply(graph, &[], &[quad]);
    }

    fn hits(indexes: &TextIndexes, graph: &str, word: &str) -> usize {
        indexes
            .search(
                &[NamedNode::new(graph).unwrap()],
                &TextQuery {
                    words: Some(word.into()),
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap()
            .len()
    }

    #[test]
    fn writers_are_bounded_and_expire_without_more_traffic() {
        let indexes = small_pool(3, Duration::from_millis(50));
        let graphs: Vec<_> = (0..32).map(|i| format!("urn:g:{i}")).collect();
        for graph in &graphs {
            assert_eq!(hits(&indexes, graph, "hello"), 0);
        }
        assert_eq!(indexes.writers.peak(), 0);
        for graph in &graphs {
            insert(&indexes, graph, "hello");
        }
        assert_eq!(indexes.writers.peak(), 3);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while indexes.writers.count() > 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        for graph in &graphs {
            assert_eq!(hits(&indexes, graph, "hello"), 1);
        }
        assert_eq!(indexes.writers.count(), 0);
    }

    #[test]
    fn maintenance_frees_a_place_when_the_pool_fills() {
        let indexes = small_pool(2, Duration::from_secs(600));
        let a = indexes.index_for("urn:g:a").unwrap().unwrap();
        let b = indexes.index_for("urn:g:b").unwrap().unwrap();
        let first = indexes.writer(&a).unwrap();
        let second = indexes.writer(&b).unwrap();
        assert_eq!(indexes.writers.count(), 2);
        drop(first);
        drop(second);
        indexes.writers.wait_for_free_place(2);
        assert!(indexes.writers.count() < 2);
    }

    #[test]
    fn a_write_reopens_the_least_recently_used_writer_and_keeps_its_documents() {
        let indexes = small_pool(2, Duration::from_secs(60));
        let [a, b, c] = ["urn:g:a", "urn:g:b", "urn:g:c"];
        for graph in [a, b, c] {
            indexes.status(graph).unwrap();
        }
        insert(&indexes, a, "first");
        insert(&indexes, b, "second");
        insert(&indexes, a, "third");
        insert(&indexes, c, "fourth");
        let b_index = indexes.index_for(b).unwrap().unwrap();
        assert!(indexes.checkout(&b_index, false).unwrap().is_none());
        assert_eq!(hits(&indexes, b, "second"), 1);
        insert(&indexes, b, "fifth");
        assert_eq!(hits(&indexes, b, "fifth"), 1);
        assert_eq!(hits(&indexes, b, "second"), 1);
        assert_eq!(hits(&indexes, a, "third"), 1);
    }

    fn wait_for_background_merge(indexes: &TextIndexes, graph: &str) {
        let g = indexes.index_for(graph).unwrap().unwrap();
        let queue = &indexes.rebuilds;
        let mut state = queue.state.lock().unwrap();
        while g.compact_queued.load(Ordering::SeqCst) {
            state = queue.changed.wait(state).unwrap();
        }
    }

    // Wait for automatic merges to settle without relying on a timer. Closing a
    // writer in production intentionally does not wait for this.
    fn settle_merges(indexes: &TextIndexes, graph: &str) -> usize {
        let g = indexes.index_for(graph).unwrap().unwrap();
        let mut lease = indexes.writer(&g).unwrap();
        g.commit(lease.writer()).unwrap();
        lease.wait_for_merges();
        g.index.searchable_segment_ids().unwrap().len()
    }

    #[test]
    fn automatic_merges_reduce_many_commits() {
        let indexes = small_pool(3, Duration::from_secs(600));
        let graph = "urn:g:single";
        indexes.status(graph).unwrap();
        for i in 0..128 {
            insert(&indexes, graph, &format!("word{i}"));
            assert_eq!(hits(&indexes, graph, &format!("word{i}")), 1);
        }
        assert!(settle_merges(&indexes, graph) <= 16);
        for i in 0..128 {
            assert_eq!(hits(&indexes, graph, &format!("word{i}")), 1);
        }
    }

    #[test]
    fn automatic_merges_reduce_commits_across_more_graphs_than_places() {
        let indexes = small_pool(2, Duration::from_secs(600));
        let graphs = ["urn:g:one", "urn:g:two", "urn:g:three"];
        for graph in graphs {
            indexes.status(graph).unwrap();
        }
        for i in 0..80 {
            for graph in graphs {
                insert(&indexes, graph, &format!("word{i}"));
                assert_eq!(hits(&indexes, graph, &format!("word{i}")), 1);
            }
        }
        for graph in graphs {
            wait_for_background_merge(&indexes, graph);
            let g = indexes.index_for(graph).unwrap().unwrap();
            assert!(
                g.index.searchable_segment_ids().unwrap().len() <= 16,
                "{graph}"
            );
            for i in 0..80 {
                assert_eq!(hits(&indexes, graph, &format!("word{i}")), 1);
            }
        }
    }

    #[test]
    fn queued_builds_do_not_hold_the_store_open() {
        let indexes = small_pool(2, Duration::from_secs(60));
        let graph = indexes.index_for("urn:g:a").unwrap().unwrap();
        let queue = Arc::clone(&indexes.rebuilds);
        let weak = Arc::downgrade(&indexes);
        {
            let mut state = queue.state.lock().unwrap();
            for _ in 0..1000 {
                state.jobs.push_back((
                    Arc::downgrade(&graph),
                    Instant::now(),
                    Duration::ZERO,
                    false,
                ));
            }
        }
        drop(graph);
        drop(indexes);
        assert!(weak.upgrade().is_none());
        assert_eq!(queue.state.lock().unwrap().jobs.len(), 1000);
    }

    #[test]
    fn write_completes_while_a_build_holds_a_place() {
        let indexes = small_pool(2, Duration::from_secs(60));
        let a = indexes.index_for("urn:g:a").unwrap().unwrap();
        indexes.status("urn:g:b").unwrap();
        let build = indexes.background_writer(&a).unwrap();
        std::thread::scope(|scope| {
            let (send, recv) = std::sync::mpsc::channel();
            let indexes = &indexes;
            scope.spawn(move || {
                insert(indexes, "urn:g:b", "waiting");
                send.send(()).unwrap();
            });
            recv.recv()
                .expect("write completes while build holds its place");
            drop(build);
        });
    }

    #[test]
    fn waiting_write_precedes_waiting_build() {
        let indexes = small_pool(2, Duration::from_secs(60));
        let graphs: Vec<_> = (0..4)
            .map(|i| indexes.index_for(&format!("urn:g:{i}")).unwrap().unwrap())
            .collect();
        let build = indexes.background_writer(&graphs[0]).unwrap();
        let occupied = indexes.writer(&graphs[1]).unwrap();
        std::thread::scope(|scope| {
            let (write_done, write_received) = std::sync::mpsc::channel();
            let (release_write, wait_release) = std::sync::mpsc::channel();
            let index = &indexes;
            let graph = &graphs[2];
            let waiting_build = scope.spawn(move || index.background_writer(graph).unwrap());
            while indexes.writers.waiting().1 == 0 {
                std::thread::yield_now();
            }
            let index = &indexes;
            let graph = &graphs[3];
            let write = scope.spawn(move || {
                let _lease = index.writer(graph).unwrap();
                write_done.send(()).unwrap();
                wait_release.recv().unwrap();
            });
            while indexes.writers.waiting().0 == 0 {
                std::thread::yield_now();
            }
            drop(build);
            write_received.recv().unwrap();
            drop(occupied);
            drop(waiting_build.join().unwrap());
            release_write.send(()).unwrap();
            write.join().unwrap();
        });
    }

    #[test]
    fn write_during_build_is_rebuilt_before_ready() {
        let indexes = small_pool(2, Duration::from_secs(60));
        let g = indexes.index_for("urn:g:a").unwrap().unwrap();
        *g.state.lock().unwrap() = IndexState::Stale;
        let (reached, at_finish) = std::sync::mpsc::channel();
        let (resume, continue_build) = std::sync::mpsc::channel();
        *indexes.finish_build_hook.lock().unwrap() = Some((reached, continue_build));
        std::thread::scope(|scope| {
            let index = &indexes;
            let graph = &g;
            let build = scope.spawn(move || index.rebuild(graph).unwrap());
            at_finish.recv().unwrap();
            insert(&indexes, "urn:g:a", "duringbuild");
            resume.send(()).unwrap();
            build.join().unwrap();
        });
        assert_eq!(hits(&indexes, "urn:g:a", "duringbuild"), 1);
    }

    #[test]
    fn write_to_building_graph_does_not_checkout_its_writer() {
        let indexes = small_pool(2, Duration::from_secs(60));
        let g = indexes.index_for("urn:g:a").unwrap().unwrap();
        let lease = indexes.background_writer(&g).unwrap();
        *g.state.lock().unwrap() = IndexState::Building;
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let index = &indexes;
            scope.spawn(move || {
                insert(index, "urn:g:a", "queuedwrite");
                sent.send(()).unwrap();
            });
            received.recv().unwrap();
        });
        assert_eq!(g.pending.load(Ordering::SeqCst), 0);
        drop(lease);
        *g.state.lock().unwrap() = IndexState::Stale;
        indexes.rebuild(&g).unwrap();
        assert_eq!(hits(&indexes, "urn:g:a", "queuedwrite"), 1);
    }

    #[test]
    fn write_during_compaction_does_not_wait_for_the_writer() {
        let indexes = small_pool(2, Duration::from_secs(60));
        indexes.status("urn:g:a").unwrap();
        insert(&indexes, "urn:g:a", "before");
        let g = indexes.index_for("urn:g:a").unwrap().unwrap();
        assert_eq!(hits(&indexes, "urn:g:a", "before"), 1);
        let lease = indexes.background_writer(&g).unwrap();
        {
            let _state = g.state.lock().unwrap();
            g.compacting.store(true, Ordering::SeqCst);
        }
        assert_eq!(hits(&indexes, "urn:g:a", "before"), 1);
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let index = &indexes;
            scope.spawn(move || {
                insert(index, "urn:g:a", "duringcompaction");
                sent.send(()).unwrap();
            });
            received.recv().unwrap();
        });
        assert_eq!(*g.state.lock().unwrap(), IndexState::Stale);
        drop(lease);
        {
            let _state = g.state.lock().unwrap();
            g.compacting.store(false, Ordering::SeqCst);
        }
        indexes.rebuild(&g).unwrap();
        assert_eq!(hits(&indexes, "urn:g:a", "duringcompaction"), 1);
    }

    #[test]
    fn limit_one_reserves_a_write_place() {
        let indexes = small_pool(1, Duration::from_secs(60));
        assert_eq!(indexes.enrollment.writer_limit, 2);
        let g = indexes.index_for("urn:g:a").unwrap().unwrap();
        let build = indexes.background_writer(&g).unwrap();
        indexes.status("urn:g:b").unwrap();
        insert(&indexes, "urn:g:b", "reserved");
        drop(build);
        assert_eq!(hits(&indexes, "urn:g:b", "reserved"), 1);
    }

    #[test]
    fn a_write_waits_for_a_busy_slot() {
        let indexes = small_pool(1, Duration::from_secs(60));
        let a = indexes.index_for("urn:g:a").unwrap().unwrap();
        indexes.status("urn:g:b").unwrap();
        let lease = indexes.writer(&a).unwrap();
        let c = indexes.index_for("urn:g:c").unwrap().unwrap();
        let other = indexes.writer(&c).unwrap();
        std::thread::scope(|scope| {
            let (send, recv) = std::sync::mpsc::channel();
            let indexes = &indexes;
            scope.spawn(move || {
                insert(indexes, "urn:g:b", "waiting");
                send.send(()).unwrap();
            });
            assert_eq!(
                recv.recv_timeout(Duration::from_millis(50)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(indexes.writers.count(), 2);
            drop(lease);
            drop(other);
            recv.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        assert_eq!(hits(&indexes, "urn:g:b", "waiting"), 1);
    }

    /// Replace a literal without changing the count. Counting documents on
    /// reopen cannot detect this crash, so the dirty marker must survive eviction.
    #[cfg(feature = "persistent")]
    #[test]
    fn crash_after_rdf_commit_with_an_evicted_writer() {
        const CHILD: &str = "IKIGAI_TEXT_CRASH_CHILD";
        let open = |dir: &PathBuf| {
            TextIndexes::open(
                Arc::new(Store::open(dir).unwrap()),
                Some(dir.join("text-index")),
                TextEnrollment::new()
                    .graphs_starting_with("urn:example:ledger:")
                    .predicate(TITLE)
                    .writer_limit(1),
            )
            .unwrap()
        };
        if let Some(dir) = std::env::var_os(CHILD) {
            let indexes = open(&PathBuf::from(dir));
            let graph = indexes.index_for(GRAPH).unwrap().unwrap();
            assert_eq!(hits(&indexes, GRAPH, "before"), 1);
            assert_eq!(indexes.writers.peak(), 0, "clean restart and search");
            indexes.rebuild_now(GRAPH).unwrap();
            drop(indexes.writer(&graph).unwrap());
            let other = indexes
                .index_for("urn:example:ledger:other")
                .unwrap()
                .unwrap();
            let third = indexes
                .index_for("urn:example:ledger:third")
                .unwrap()
                .unwrap();
            drop(indexes.writer(&other).unwrap());
            drop(indexes.writer(&third).unwrap());
            assert!(indexes.checkout(&graph, false).unwrap().is_none());
            assert_eq!(hits(&indexes, GRAPH, "before"), 1);
            let old = indexes.store.iter().next().unwrap().unwrap();
            let new = Quad {
                object: Literal::new_simple_literal("after").into(),
                ..old.clone()
            };
            let mut tx = indexes.store.start_transaction().unwrap();
            tx.remove(&old);
            tx.insert(&new);
            tx.commit().unwrap();
            // Stop before apply, without running the clean-shutdown destructors.
            std::process::exit(73);
        }
        let dir = std::env::temp_dir().join(format!("text-crash-{}", std::process::id()));
        {
            let indexes = open(&dir);
            indexes.status(GRAPH).unwrap();
            insert(&indexes, GRAPH, "before");
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "text::tests::crash_after_rdf_commit_with_an_evicted_writer",
            ])
            .env(CHILD, &dir)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        let indexes = open(&dir);
        assert!(ready_with(&indexes, 1));
        assert_eq!(hits(&indexes, GRAPH, "after"), 1);
        assert_eq!(hits(&indexes, GRAPH, "before"), 0);
        drop(indexes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Run twice with the same fresh directory. The first run seeds the store.
    /// Sample RSS and thread count during the pause in the second run.
    #[cfg(feature = "persistent")]
    #[test]
    #[ignore = "manual measurement of a clean restart with many graphs"]
    fn measure_text_restart() {
        let root = PathBuf::from(std::env::var_os("TEXT_STORE").unwrap());
        let graphs: usize = std::env::var("TEXT_GRAPHS").unwrap().parse().unwrap();
        let seed = !root.exists();
        let store = Arc::new(Store::open(&root).unwrap());
        let indexes = TextIndexes::open(
            store.clone(),
            Some(root.join("text-index")),
            TextEnrollment::new()
                .graphs_starting_with("urn:g:")
                .predicate(TITLE),
        )
        .unwrap();
        let unclean = std::env::var("TEXT_UNCLEAN").unwrap_or_default();
        if unclean == "crash" {
            std::process::exit(73);
        }
        for i in 0..graphs {
            let graph = NamedNode::new(format!("urn:g:{i}")).unwrap();
            if seed {
                store
                    .extend((0..835).map(|j| {
                        Quad::new(
                            NamedNode::new(format!("urn:item:{j}")).unwrap(),
                            NamedNode::new(TITLE).unwrap(),
                            Literal::new_simple_literal(format!("Title {j}")),
                            graph.clone(),
                        )
                    }))
                    .unwrap();
            }
            let g = indexes.index_for(graph.as_str()).unwrap().unwrap();
            if seed || unclean == "measure" {
                while *g.state.lock().unwrap() != IndexState::Ready {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            assert_eq!(*g.state.lock().unwrap(), IndexState::Ready);
            assert_eq!(g.reader.searcher().num_docs(), 835);
        }
        if !seed {
            if unclean != "measure" {
                assert_eq!(indexes.writers.peak(), 0);
            }
            println!("ready {}", std::process::id());
            std::thread::sleep(Duration::from_secs(10));
        }
    }
}
