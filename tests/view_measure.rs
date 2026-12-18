//! What a view read costs against the full-graph read it replaces (ledger #5109).
//!
//! A queue graph shaped like a ledger: `OPEN` open items and `CLOSED` closed ones, each with
//! a status, a priority, a title, a body, two comments, and for one item in five a
//! dependency on another item. The query is a `next`: the open item with the fewest open
//! dependencies, then the highest priority. It runs unchanged against the graph
//! (`urn:iki:store:graph-select`) and against the view of open items' priority and
//! dependencies (`urn:iki:store:view-select`), and both answers are checked equal.
//!
//! Cold is a read right after its thread was cut (the graph's thread for the graph read, the
//! view's for the view read), so the kernel recomputes it; warm is a cache hit. The last two
//! rows are what a consumer sees after a comment is added: the graph read recomputes, the
//! view read is a hit.
//!
//! ```text
//! OPEN=20000 CLOSED=80000 cargo test --release --test view_measure -- --ignored --nocapture
//! OPEN=500 CLOSED=12500 cargo test --release --test view_measure -- --ignored --nocapture
//! ```

use futures::executor::block_on;
use ikigai_core::{ArgRef, Capability, Iri, Kernel, Request, Verb};
use ikigai_store::{cap_write_graph, graph_thread, space, view_thread, DurableStore, TimeBudget};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

const G: &str = "urn:x:queue";
const STATUS: &str = "urn:x:status";
const PRIORITY: &str = "urn:x:priority";
const BLOCKED_BY: &str = "urn:x:blockedBy";
const OPEN: &str = "urn:x:open";
const CLOSED: &str = "urn:x:closed";

fn next_query() -> String {
    format!(
        "SELECT ?item ?priority (COUNT(?dep) AS ?blockers) WHERE {{ \
         ?item <{STATUS}> <{OPEN}> ; <{PRIORITY}> ?priority . \
         OPTIONAL {{ ?item <{BLOCKED_BY}> ?dep . ?dep <{STATUS}> <{OPEN}> }} }} \
         GROUP BY ?item ?priority ORDER BY ?blockers DESC(?priority) ?item LIMIT 1"
    )
}

fn issue(kernel: &Kernel, verb: Verb, iri: &str, args: &[(&str, &str)]) -> Vec<u8> {
    let mut request = Request::new(verb, Iri::parse(iri).unwrap());
    for (name, value) in args {
        request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
    }
    block_on(kernel.issue(request, &Capability::root()))
        .unwrap_or_else(|e| panic!("{iri}: {e}"))
        .bytes
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn ms(d: Duration) -> String {
    format!("{:.3} ms", d.as_secs_f64() * 1000.0)
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn measure_a_view_read_against_the_graph_read() {
    let var = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let open = var("OPEN", 20_000);
    let closed = var("CLOSED", 80_000);
    let cold_runs = var("COLD_RUNS", 7);
    let warm_runs = var("WARM_RUNS", 51);

    let store = DurableStore::in_memory()
        .unwrap()
        .with_time_budget(TimeBudget::new(Duration::from_secs(600)));
    let kernel = Kernel::new(Arc::new(space(store)));

    let mut doc = String::new();
    let items = open + closed;
    for i in 0..items {
        let status = if i < open { OPEN } else { CLOSED };
        let s = format!("urn:x:item:{i}");
        writeln!(doc, "<{s}> <{STATUS}> <{status}> .").unwrap();
        writeln!(
            doc,
            "<{s}> <{PRIORITY}> \"{}\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
            (i * 7919) % 1000
        )
        .unwrap();
        writeln!(doc, "<{s}> <urn:x:title> \"item {i}\" .").unwrap();
        writeln!(doc, "<{s}> <urn:x:body> \"the body of item {i}, a sentence or two long, as an item's body is\" .").unwrap();
        for c in 0..2 {
            writeln!(doc, "<{s}> <urn:x:comment> \"comment {c} on item {i}\" .").unwrap();
        }
        if i % 5 == 0 {
            writeln!(
                doc,
                "<{s}> <{BLOCKED_BY}> <urn:x:item:{}> .",
                (i * 31 + 17) % items
            )
            .unwrap();
        }
    }
    let quads = doc.lines().count();
    let started = Instant::now();
    issue(
        &kernel,
        Verb::Sink,
        "urn:iki:store:load",
        &[
            ("content", doc.as_str()),
            ("format", "application/n-triples"),
            ("graph", G),
        ],
    );
    println!(
        "loaded {quads} quads ({open} open, {closed} closed) in {:?}",
        started.elapsed()
    );

    let query = next_query();
    let predicates = format!("{PRIORITY} {BLOCKED_BY}");
    let member = format!("{STATUS} {OPEN}");
    let graph_args = [("graph", G), ("query", query.as_str())];
    let view_args = [
        ("graph", G),
        ("predicates", predicates.as_str()),
        ("member", member.as_str()),
        ("query", query.as_str()),
    ];
    let graph_read = || {
        issue(
            &kernel,
            Verb::Source,
            "urn:iki:store:graph-select",
            &graph_args,
        )
    };
    let view_read = || {
        issue(
            &kernel,
            Verb::Source,
            "urn:iki:store:view-select",
            &view_args,
        )
    };
    let graph_cut = graph_thread(G);
    let view_cut = view_thread(G, &[PRIORITY, BLOCKED_BY], Some((STATUS, OPEN))).unwrap();
    let cut = |thread: &str| issue(&kernel, Verb::Sink, thread, &[]);

    assert_eq!(
        graph_read(),
        view_read(),
        "the view answers as the graph does"
    );

    let time = |read: &dyn Fn() -> Vec<u8>| {
        let started = Instant::now();
        read();
        started.elapsed()
    };
    let cold = |read: &dyn Fn() -> Vec<u8>, thread: &str| {
        median(
            (0..cold_runs)
                .map(|_| {
                    cut(thread);
                    time(read)
                })
                .collect(),
        )
    };
    let warm = |read: &dyn Fn() -> Vec<u8>| {
        read();
        median((0..warm_runs).map(|_| time(read)).collect())
    };
    let graph_cold = cold(&graph_read, &graph_cut);
    let graph_warm = warm(&graph_read);
    let view_cold = cold(&view_read, &view_cut);
    let view_warm = warm(&view_read);

    // After a comment: median over `cold_runs` comments, each followed by both reads.
    let mut after_graph = Vec::new();
    let mut after_view = Vec::new();
    for n in 0..cold_runs {
        graph_read();
        view_read();
        let update = format!("INSERT DATA {{ GRAPH <{G}> {{ <urn:x:item:0> <urn:x:comment> \"new comment {n}\" }} }}");
        block_on(
            kernel.issue(
                Request::new(
                    Verb::Sink,
                    Iri::parse("urn:iki:store:graph-update").unwrap(),
                )
                .with_arg("graph", ArgRef::Inline(G.as_bytes().to_vec()))
                .with_arg("content", ArgRef::Inline(update.into_bytes())),
                &Capability::scoped([cap_write_graph(G)]),
            ),
        )
        .unwrap();
        after_graph.push(time(&graph_read));
        after_view.push(time(&view_read));
    }

    println!("| read | full graph | view |");
    println!("|---|---|---|");
    println!("| cold | {} | {} |", ms(graph_cold), ms(view_cold));
    println!("| warm | {} | {} |", ms(graph_warm), ms(view_warm));
    println!(
        "| after a comment | {} | {} |",
        ms(median(after_graph)),
        ms(median(after_view))
    );
    println!("cold runs {cold_runs}, warm runs {warm_runs}, medians");
}
