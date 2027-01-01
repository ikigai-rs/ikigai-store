//! An evaluation's wait reaches the trace (ledger #4728, design: ikigai-log
//! `docs/design/access-wait.md`, ledger #4721).
//!
//! Every evaluation that goes through admission notes `wait=<ms>` on the invocation that asked
//! for it: how long it waited for a read slot, or for the store's writer, before its own work
//! began. Through the real doors only; the tests that hold a slot or queue an update behind
//! another are unit tests in `src/store.rs`, which can reach the store's admission directly.
//! On main at 38a05c8 (0.7.1) every test here that looks for the note fails: no door noted it.
//!
//! Beside it, `eval=<ms>` (ledger #5123, design: ikigai-gonk `docs/design/door-tracing.md`,
//! section 9, step 9): how long the evaluation's own work ran, noted only when it began. On
//! main at f82602a (0.7.4) every test here that looks for `eval` fails: no door noted it.

use futures::executor::block_on;
use ikigai_core::{
    ArgRef, AsyncFnEndpoint, Capability, Exact, Iri, Kernel, ReprType, Representation, Request,
    TraceEvent, Tracer, Verb,
};
use ikigai_store::budget::{EVAL_NOTE, WAIT_NOTE};
use ikigai_store::{space, DurableStore};
use std::sync::{Arc, Mutex};

const SELECT: &str = "urn:iki:store:select";
const TWO_READS: &str = "urn:test:two-reads";

struct Collect(Mutex<Vec<TraceEvent>>);

impl Tracer for Collect {
    fn record(&self, event: TraceEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn select_request(query: &str) -> Request {
    Request::new(Verb::Source, Iri::parse(SELECT).unwrap())
        .with_arg("query", ArgRef::Inline(query.as_bytes().to_vec()))
        .with_arg("as", ArgRef::Inline(b"text/csv".to_vec()))
}

/// The store's doors, and one endpoint that answers by reading the store twice through them.
fn kernel() -> Kernel {
    let space = space(DurableStore::in_memory().unwrap()).bind(
        Exact::new(TWO_READS),
        AsyncFnEndpoint::new("two-reads", |inv| {
            Box::pin(async move {
                let a = inv
                    .issue(select_request("SELECT (1 AS ?a) WHERE {}"))
                    .await?;
                let b = inv
                    .issue(select_request("SELECT (2 AS ?b) WHERE {}"))
                    .await?;
                let mut bytes = a.bytes.to_vec();
                bytes.extend_from_slice(&b.bytes);
                Ok(Representation::new(ReprType::new("text/plain"), bytes))
            })
        }),
    );
    Kernel::new(Arc::new(space))
}

fn traced(kernel: &Kernel, request: Request) -> Vec<TraceEvent> {
    let collect = Arc::new(Collect(Mutex::new(Vec::new())));
    block_on(kernel.issue_traced(request, &Capability::root(), collect.clone())).unwrap();
    let events = collect.0.lock().unwrap().clone();
    events
}

fn waits(event: &TraceEvent) -> Vec<&str> {
    noted(event, WAIT_NOTE)
}

fn evals(event: &TraceEvent) -> Vec<&str> {
    noted(event, EVAL_NOTE)
}

fn noted<'a>(event: &'a TraceEvent, key: &str) -> Vec<&'a str> {
    event
        .notes
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

fn select_event(events: &[TraceEvent]) -> &TraceEvent {
    events
        .iter()
        .find(|e| e.target == SELECT)
        .expect("the select door was traced")
}

/// One `eval` note, a whole number of milliseconds of at least 1.
fn one_eval(event: &TraceEvent) -> u64 {
    let evals = evals(event);
    assert_eq!(evals.len(), 1, "{:?}", event.notes);
    let ms: u64 = evals[0].parse().expect("whole milliseconds");
    assert!(ms >= 1, "rounded up, never eval=0: {:?}", event.notes);
    ms
}

#[test]
fn the_note_is_named_wait() {
    assert_eq!(WAIT_NOTE, "wait");
}

#[test]
fn a_read_that_did_not_queue_notes_wait_zero() {
    let events = traced(&kernel(), select_request("SELECT (1 AS ?a) WHERE {}"));
    let event = events
        .iter()
        .find(|e| e.target == SELECT)
        .expect("the select door was traced");
    assert_eq!(waits(event), vec!["0"], "{:?}", event.notes);
}

#[test]
fn the_notes_of_a_two_read_request_reach_one_tracer() {
    let events = traced(
        &kernel(),
        Request::new(Verb::Source, Iri::parse(TWO_READS).unwrap()),
    );
    let reads: Vec<&TraceEvent> = events.iter().filter(|e| e.target == SELECT).collect();
    assert_eq!(reads.len(), 2, "{events:?}");
    for read in &reads {
        assert_eq!(waits(read), vec!["0"], "{:?}", read.notes);
    }
    let parent = events
        .iter()
        .find(|e| e.target == TWO_READS)
        .expect("the asking endpoint was traced");
    assert!(
        waits(parent).is_empty(),
        "the wait is the read's, not its asker's: {:?}",
        parent.notes
    );
    assert!(reads.iter().all(|r| r.parent == Some(parent.span)));
}

#[test]
fn the_eval_note_is_named_eval() {
    assert_eq!(EVAL_NOTE, "eval");
}

#[test]
fn a_read_that_evaluated_notes_eval_beside_wait() {
    let events = traced(&kernel(), select_request("SELECT (1 AS ?a) WHERE {}"));
    let event = select_event(&events);
    assert_eq!(waits(event), vec!["0"], "{:?}", event.notes);
    one_eval(event);
}

#[test]
fn a_read_answered_from_the_cache_notes_neither() {
    let kernel = kernel();
    let query = "SELECT (3 AS ?c) WHERE {}";
    let first = traced(&kernel, select_request(query));
    one_eval(select_event(&first));
    assert!(
        kernel.is_cached(&select_request(query), &Capability::root()),
        "the first answer was cached"
    );
    let second = traced(&kernel, select_request(query));
    for event in &second {
        assert!(
            evals(event).is_empty() && waits(event).is_empty(),
            "a cached answer evaluated nothing: {:?}",
            event.notes
        );
    }
}

#[test]
fn a_read_refused_before_admission_notes_neither() {
    let collect = Arc::new(Collect(Mutex::new(Vec::new())));
    let request = select_request("SELECT (1 AS ?a) WHERE {}")
        .with_arg("budget", ArgRef::Inline(b"soon".to_vec()));
    let answer = block_on(kernel().issue_traced(request, &Capability::root(), collect.clone()));
    assert!(answer.is_err());
    let events = collect.0.lock().unwrap();
    for event in events.iter() {
        assert!(
            evals(event).is_empty() && waits(event).is_empty(),
            "{:?}",
            event.notes
        );
    }
}

#[test]
fn a_query_refused_by_its_own_evaluation_notes_eval() {
    // It reached its work, which refused it: that work is an evaluation.
    let collect = Arc::new(Collect(Mutex::new(Vec::new())));
    let answer = block_on(kernel().issue_traced(
        select_request("SELECT WHERE {"),
        &Capability::root(),
        collect.clone(),
    ));
    assert!(answer.is_err());
    let events = collect.0.lock().unwrap();
    one_eval(select_event(&events));
}

#[test]
fn each_read_of_a_two_read_request_notes_its_own_eval() {
    let events = traced(
        &kernel(),
        Request::new(Verb::Source, Iri::parse(TWO_READS).unwrap()),
    );
    let reads: Vec<&TraceEvent> = events.iter().filter(|e| e.target == SELECT).collect();
    assert_eq!(reads.len(), 2, "{events:?}");
    for read in &reads {
        one_eval(read);
    }
    let parent = events.iter().find(|e| e.target == TWO_READS).unwrap();
    assert!(evals(parent).is_empty(), "{:?}", parent.notes);
}

#[test]
fn an_untraced_request_records_nothing() {
    // Off the trace path `trace_note` is a no-op; the request answers as before.
    let kernel = kernel();
    let answer = block_on(kernel.issue(
        Request::new(Verb::Source, Iri::parse(TWO_READS).unwrap()),
        &Capability::root(),
    ))
    .unwrap();
    let text = String::from_utf8(answer.bytes.to_vec()).unwrap();
    assert!(text.contains('1') && text.contains('2'), "{text}");
}
