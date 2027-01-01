//! What many small writes, each followed by a search, leave in one graph's text index
//! (ledger #5356): files on disk and search time.
//!
//! `cargo test --release --features persistent,text-index --test text_segments -- --ignored --nocapture`
#![cfg(all(feature = "text-index", feature = "persistent"))]
use futures::executor::block_on;
use ikigai_core::{ArgRef, Capability, Iri, Kernel, Request, Verb};
use ikigai_store::{space, DurableStore, TextEnrollment};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
const BODY: &str = "urn:example:body";
const G: &str = "urn:example:ledger:g0";
fn issue(k: &Kernel, verb: Verb, iri: &str, args: &[(&str, &str)]) -> String {
    let mut r = Request::new(verb, Iri::parse(iri).unwrap());
    for (n, v) in args {
        r = r.with_arg(*n, ArgRef::Inline(v.as_bytes().to_vec()));
    }
    String::from_utf8_lossy(&block_on(k.issue(r, &Capability::root())).unwrap().bytes).into_owned()
}
fn files(d: &Path) -> (usize, u64) {
    let (mut n, mut b) = (0, 0);
    for e in std::fs::read_dir(d).unwrap().flatten() {
        let m = e.metadata().unwrap();
        if m.is_dir() {
            let (x, y) = files(&e.path());
            n += x;
            b += y
        } else if d.to_string_lossy().contains("text") {
            n += 1;
            b += m.len()
        }
    }
    (n, b)
}
#[test]
#[ignore = "a measurement, up to 150 s in release"]
fn segments_grow() {
    let dir = std::env::temp_dir().join(format!("word-segments-{}", std::process::id()));
    let k = Kernel::new(Arc::new(space(
        DurableStore::open(&dir)
            .unwrap()
            .with_text_index(
                TextEnrollment::new()
                    .graphs_starting_with("urn:example:ledger:")
                    .predicate(BODY),
            )
            .unwrap(),
    )));
    let rounds: usize = std::env::var("ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let q = format!("INSERT DATA {{ GRAPH <{G}> {{ <urn:item:first> <{BODY}> \"first\" }} }}");
    issue(
        &k,
        Verb::Sink,
        "urn:iki:store:graph-update",
        &[("graph", G), ("content", &q)],
    );
    while !issue(
        &k,
        Verb::Source,
        &format!("urn:iki:store:text-index:graph:{}", G.replace(':', "%3A")),
        &[],
    )
    .contains("ready")
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let t = Instant::now();
    let (mut w, mut s) = (Vec::new(), Vec::new());
    for n in 0..rounds {
        let q = format!("INSERT DATA {{ GRAPH <{G}> {{ <urn:item:n{n}> <{BODY}> \"fresh words number {n} here w{}\" }} }}", n % 97);
        let a = Instant::now();
        issue(
            &k,
            Verb::Sink,
            "urn:iki:store:graph-update",
            &[("graph", G), ("content", &q)],
        );
        w.push(a.elapsed());
        let a = Instant::now();
        issue(
            &k,
            Verb::Source,
            "urn:iki:store:graph-text",
            &[("graph", G), ("words", &format!("w{}", n % 97))],
        );
        s.push(a.elapsed());
        if [100, 500, 1000].contains(&(n + 1)) {
            let med = |v: &mut Vec<Duration>| {
                v.sort();
                let m = (v[v.len() / 2], v[v.len() * 95 / 100], v[v.len() - 1]);
                v.clear();
                m
            };
            let fds = std::fs::read_dir("/dev/fd").unwrap().count();
            println!("after {} at {:.1?}: write p50/p95/max {:?}  search {:?}  files,bytes {:?} fds {fds}", n + 1, t.elapsed(), med(&mut w), med(&mut s), files(&dir));
        }
        if t.elapsed() > Duration::from_secs(150) {
            println!("stopped at {n}");
            break;
        }
    }
    drop(k);
    let _ = std::fs::remove_dir_all(&dir);
}
