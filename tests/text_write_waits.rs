//! How long a scoped write waits for the text index (ledger #5356): while other graphs are
//! built, and when writes take turns over more graphs than there are writers.
//!
//! `cargo test --release --features persistent,text-index --test text_write_waits -- --ignored --nocapture`
#![cfg(all(feature = "text-index", feature = "persistent"))]
use futures::executor::block_on;
use ikigai_core::{ArgRef, Capability, Iri, Kernel, Request, Verb};
use ikigai_store::{space, DurableStore, TextEnrollment};
use std::sync::Arc;
use std::time::{Duration, Instant};
const BODY: &str = "urn:example:body";
fn enrol() -> TextEnrollment {
    TextEnrollment::new()
        .graphs_starting_with("urn:example:ledger:")
        .predicate(BODY)
}
fn issue(k: &Kernel, verb: Verb, iri: &str, args: &[(&str, &str)]) -> String {
    let mut r = Request::new(verb, Iri::parse(iri).unwrap());
    for (n, v) in args {
        r = r.with_arg(*n, ArgRef::Inline(v.as_bytes().to_vec()));
    }
    String::from_utf8_lossy(&block_on(k.issue(r, &Capability::root())).unwrap().bytes).into_owned()
}
fn write(k: &Kernel, g: usize, n: usize) -> Duration {
    let graph = format!("urn:example:ledger:g{g}");
    let q = format!("INSERT DATA {{ GRAPH <{graph}> {{ <urn:item:n{n}> <{BODY}> \"fresh words number {n} here\" }} }}");
    let t = Instant::now();
    issue(
        k,
        Verb::Sink,
        "urn:iki:store:graph-update",
        &[("graph", &graph), ("content", &q)],
    );
    t.elapsed()
}
fn stats(name: &str, mut v: Vec<Duration>) {
    v.sort();
    println!(
        "{name}: n={} p50={:?} p95={:?} max={:?}",
        v.len(),
        v[v.len() / 2],
        v[v.len() * 95 / 100],
        v[v.len() - 1]
    );
}
fn open(dir: &std::path::Path) -> Kernel {
    Kernel::new(Arc::new(space(
        DurableStore::open(dir)
            .unwrap()
            .with_text_index(enrol())
            .unwrap(),
    )))
}
#[test]
#[ignore = "a measurement, about 20 s in release"]
fn how_long_a_write_waits_for_the_index() {
    let dir = std::env::temp_dir().join(format!("text-write-waits-{}", std::process::id()));
    let big: usize = std::env::var("BIG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    {
        let k = Kernel::new(Arc::new(space(DurableStore::open(&dir).unwrap())));
        for g in 0..12 {
            let mut nq = String::new();
            for i in 0..big {
                nq.push_str(&format!("<urn:item:{i}> <{BODY}> \"item {i} some ordinary words about leases parsers and meetings w{}\" <urn:example:ledger:g{g}> .\n", i % 977));
            }
            issue(
                &k,
                Verb::Sink,
                "urn:iki:store:load",
                &[("content", &nq), ("format", "application/n-quads")],
            );
        }
        issue(
            &k,
            Verb::Sink,
            "urn:iki:store:load",
            &[
                (
                    "content",
                    &format!("<urn:item:1> <{BODY}> \"small\" <urn:example:ledger:g99> .\n"),
                ),
                ("format", "application/n-quads"),
            ],
        );
    }
    // A: 12 large graphs are being built; writes go to a small one.
    let t = Instant::now();
    let k = open(&dir);
    println!("open: {:?}", t.elapsed());
    let mut v = Vec::new();
    let t = Instant::now();
    for n in 0..40 {
        v.push(write(&k, 99, n));
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("A took {:?}", t.elapsed());
    stats("A writes while 12 graphs build", v);
    let ready = |g: usize| {
        issue(
            &k,
            Verb::Source,
            &format!(
                "urn:iki:store:text-index:graph:{}",
                format!("urn:example:ledger:g{g}").replace(":", "%3A")
            ),
            &[],
        )
        .contains("ready")
    };
    while !(0..12).all(ready) {
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("all ready after {:?}", t.elapsed());
    // B: writes round robin over 12 graphs, then over 6.
    for graphs in [6usize, 12] {
        let mut v = Vec::new();
        for n in 0..120 {
            v.push(write(&k, n % graphs, 1000 + n));
        }
        stats(&format!("B writes over {graphs} graphs in turn"), v);
    }
    drop(k);
    let _ = std::fs::remove_dir_all(&dir);
}
