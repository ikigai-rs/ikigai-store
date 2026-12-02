//! The query doors read the world clock only for a query that calls SPARQL `NOW()`
//! (ledger #4684).
//!
//! From ikigai-core ledger #4680 on, reading `Invocation::now()` makes an answer uncacheable,
//! so a door that read it for every query would leave no query cached on a live clock. The
//! claim, reproduced on main at e57135e (0.7.1): `a_query_without_now_never_reads_the_world_clock`
//! fails, because the query door read the clock before it knew whether the query used it.
//! The cache assertions pass on core 0.5.8 already; they pin the behavior for when core ships
//! ledger #4680.

use futures::executor::block_on;
use ikigai_core::{
    ArgRef, BodyIssue, Capability, Clock, EndpointSpace, FixedClock, Iri, Kernel, Request, Scope,
    Space, Time, TraceEvent, TraceState, Tracer, Verb,
};
use ikigai_store::{space, DurableStore};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 2001-09-09T01:46:40Z.
const PINNED_MILLIS: u64 = 1_000_000_000_000;
const PINNED_LEXICAL: &str = "2001-09-09T01:46:40Z";

/// A fixed clock that counts its readings.
struct Counting(AtomicU64);

impl Clock for Counting {
    fn now(&self) -> Time {
        self.0.fetch_add(1, Ordering::SeqCst);
        Time::from_millis(PINNED_MILLIS)
    }
}

#[derive(Default)]
struct Collect(Mutex<Vec<TraceEvent>>);

impl Tracer for Collect {
    fn record(&self, event: TraceEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn store_kernel() -> Kernel {
    Kernel::new(Arc::new(space(DurableStore::in_memory().unwrap())))
}

fn request(door: &str, query: &str) -> Request {
    let mut request = Request::new(Verb::Source, Iri::parse(door).unwrap())
        .with_arg("query", ArgRef::Inline(query.as_bytes().to_vec()))
        .with_arg("as", ArgRef::Inline(b"text/csv".to_vec()));
    if door == "urn:iki:store:graph-select" {
        request = request.with_arg("graph", ArgRef::Inline(b"urn:example:g".to_vec()));
    }
    request
}

fn corridor(clock: Arc<dyn Clock>) -> Scope {
    Scope::empty().with_named_at(
        Iri::parse("urn:example:corridor:then").unwrap(),
        Arc::new(EndpointSpace::new()) as Arc<dyn Space>,
        clock,
    )
}

/// Issue `query` through `door` in `scope`: the first answer row and the door's trace state.
fn read(kernel: &Kernel, door: &str, query: &str, scope: &Scope) -> (String, TraceState) {
    issue(kernel, request(door, query), scope)
}

/// Issue `request` in `scope`, traced: the first answer row and its door's trace state.
fn issue(kernel: &Kernel, request: Request, scope: &Scope) -> (String, TraceState) {
    let door = request.target.as_str().to_string();
    let collect = Arc::new(Collect::default());
    let issue = BodyIssue::new()
        .in_scope(scope.clone())
        .traced(collect.clone());
    let answer = block_on(kernel.issue_with(request, &Capability::root(), issue)).unwrap();
    let csv = String::from_utf8(answer.bytes).unwrap();
    let row = csv.lines().nth(1).unwrap_or_default().trim().to_string();
    let state = collect
        .0
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.target == door)
        .expect("the door was traced")
        .state();
    (row, state)
}

#[test]
fn a_query_without_now_never_reads_the_world_clock() {
    // Names `now` as a variable, in an IRI and as a prefixed name: none of them is a call.
    // (A `now` in a string or a comment is read as a possible call: `src/now.rs`.)
    let query = "PREFIX ex: <urn:ex:> SELECT ?now WHERE { OPTIONAL { <urn:now> ex:now ?now } }";
    for door in ["urn:iki:store:select", "urn:iki:store:graph-select"] {
        let kernel = store_kernel();
        let clock = Arc::new(Counting(AtomicU64::new(0)));
        let scope = corridor(clock.clone());
        let reads = || clock.0.load(Ordering::SeqCst);

        // The baseline: the readings the kernel makes (for the trace, say) for a door that
        // reads no clock at all, `urn:iki:store:info`, issued the same way.
        let before = reads();
        let info = Request::new(Verb::Source, Iri::parse("urn:iki:store:info").unwrap());
        issue(&kernel, info, &scope);
        let baseline = reads() - before;

        let before = reads();
        let (_, first) = read(&kernel, door, query, &scope);
        assert_eq!(first, TraceState::Computed, "{door}");
        assert_eq!(
            reads() - before,
            baseline,
            "{door} read the world clock for a query that does not call NOW()"
        );
        assert!(kernel.is_cached_in(&request(door, query), &Capability::root(), &scope));
        let (_, second) = read(&kernel, door, query, &scope);
        assert_eq!(second, TraceState::Served, "{door}");
    }
}

#[test]
fn a_query_without_now_is_served_from_the_cache_on_a_repeat() {
    let kernel = store_kernel().with_clock(Arc::new(FixedClock::at(PINNED_MILLIS)));
    let query = "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }";
    let (first, state) = read(&kernel, "urn:iki:store:select", query, &Scope::empty());
    assert_eq!((first.as_str(), state), ("0", TraceState::Computed));
    assert!(kernel.is_cached(&request("urn:iki:store:select", query), &Capability::root()));
    let (second, state) = read(&kernel, "urn:iki:store:select", query, &Scope::empty());
    assert_eq!((second.as_str(), state), ("0", TraceState::Served));
}

#[test]
fn a_now_query_under_a_fixed_corridor_is_cached_at_the_pinned_instant() {
    let kernel = store_kernel();
    let scope = corridor(Arc::new(FixedClock::at(PINNED_MILLIS)));
    let query = "SELECT (NOW() AS ?t) WHERE {}";
    let (first, state) = read(&kernel, "urn:iki:store:select", query, &scope);
    assert_eq!(
        (first.as_str(), state),
        (PINNED_LEXICAL, TraceState::Computed)
    );
    assert!(kernel.is_cached_in(
        &request("urn:iki:store:select", query),
        &Capability::root(),
        &scope
    ));
    let (second, state) = read(&kernel, "urn:iki:store:select", query, &scope);
    assert_eq!(
        (second.as_str(), state),
        (PINNED_LEXICAL, TraceState::Served)
    );
}
