//! A derived view of a graph, on its own thread (ledger #5109).
//!
//! `urn:iki:store:view-select` reads only the triples of one graph whose predicate a
//! definition lists, optionally only for subjects holding one membership triple, and its
//! answer depends on the view's own thread rather than the graph's. These tests pin the four
//! promises that make that safe and useful:
//!
//! - the view always equals a fresh filter of the graph (the oracle);
//! - a write that cannot change the view leaves its cached answer in place, observed through
//!   `urn:kernel:cached` and a composite that counts its own runs, not inferred from an
//!   equal answer;
//! - every write that may change it cuts it: a listed predicate, a membership change, a
//!   write whose predicates cannot be read off its text, a broad update and a load;
//! - it needs exactly the graph's read grant, and its definition is bounded.

use async_trait::async_trait;
use futures::executor::block_on;
use ikigai_core::{
    ArgRef, Capability, Description, Endpoint, EndpointSpace, Error, Exact, Invocation, Iri,
    Kernel, ReprType, Representation, Request, Result, Verb,
};
use ikigai_store::{
    cap_read_graph, cap_write_graph, graph_thread, space, view_thread, DurableStore, CAP_READ,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const G: &str = "urn:example:queue";
const OTHER: &str = "urn:example:other";

const STATUS: &str = "urn:ledger:status";
const PRIORITY: &str = "urn:ledger:priority";
const BLOCKS: &str = "urn:ledger:blocks";
const COMMENT: &str = "urn:ledger:comment";
const OPEN: &str = "urn:ledger:open";
const CLOSED: &str = "urn:ledger:closed";

/// Every triple, sorted, one per line: the same text whichever store it came from.
const EVERY: &str = "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY ?s ?p ?o";

/// Issues one fixed read through the store and answers it `.cacheable()`, naming no thread:
/// whether it is served from the cache is decided by the threads the store's read recorded.
struct Counted {
    runs: Arc<AtomicUsize>,
    target: String,
    args: Vec<(String, String)>,
}

#[async_trait]
impl Endpoint for Counted {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let mut request = Request::new(Verb::Source, Iri::parse(self.target.as_str()).unwrap());
        for (name, value) in &self.args {
            request = request.with_arg(name.as_str(), ArgRef::Inline(value.as_bytes().to_vec()));
        }
        let answer = inv.issue(request).await?;
        Ok(Representation::new(ReprType::new("text/plain"), answer.bytes).cacheable())
    }

    fn name(&self) -> &str {
        "counted"
    }

    fn describe(&self) -> Description {
        Description::new("counted").verb(Verb::Source)
    }
}

type Read = (String, Vec<(String, String)>);

fn view_of(graph: &str, predicates: &[&str], member: Option<(&str, &str)>, query: &str) -> Read {
    let mut args = vec![
        ("graph".to_string(), graph.to_string()),
        ("predicates".to_string(), predicates.join(" ")),
        ("query".to_string(), query.to_string()),
        ("as".to_string(), "text/csv".to_string()),
    ];
    if let Some((p, v)) = member {
        args.push(("member".to_string(), format!("{p} {v}")));
    }
    ("urn:iki:store:view-select".to_string(), args)
}

fn graph_read(graph: &str, query: &str) -> Read {
    (
        "urn:iki:store:graph-select".to_string(),
        vec![
            ("graph".to_string(), graph.to_string()),
            ("query".to_string(), query.to_string()),
            ("as".to_string(), "text/csv".to_string()),
        ],
    )
}

/// The ledger's shape: open items' status, priority and dependencies.
fn open_queue(graph: &str) -> Read {
    view_of(graph, &[PRIORITY, BLOCKS], Some((STATUS, OPEN)), EVERY)
}

struct World {
    kernel: Kernel,
    runs: BTreeMap<String, Arc<AtomicUsize>>,
}

impl World {
    fn new(reads: Vec<(&str, Read)>) -> World {
        let mut bound: EndpointSpace = space(DurableStore::in_memory().unwrap());
        let mut runs = BTreeMap::new();
        for (name, (target, args)) in reads {
            let counter = Arc::new(AtomicUsize::new(0));
            bound = bound.bind(
                Exact::new(format!("urn:example:read:{name}")),
                Counted {
                    runs: Arc::clone(&counter),
                    target,
                    args,
                },
            );
            runs.insert(name.to_string(), counter);
        }
        World {
            kernel: Kernel::new(Arc::new(bound)),
            runs,
        }
    }

    fn runs_of(&self, name: &str) -> usize {
        self.runs[name].load(Ordering::SeqCst)
    }

    /// Whether the kernel would serve `name` from its cache right now, asked of
    /// `urn:kernel:cached` without issuing the read.
    fn is_cached(&self, name: &str) -> bool {
        let probe = Request::new(Verb::Source, Iri::parse("urn:kernel:cached").unwrap()).with_arg(
            "target",
            ArgRef::Inline(format!("urn:example:read:{name}").into_bytes()),
        );
        let answer = block_on(self.kernel.issue(probe, &Capability::root())).unwrap();
        match answer.bytes.as_slice() {
            b"true\n" => true,
            b"false\n" => false,
            other => panic!(
                "urn:kernel:cached said {:?}",
                String::from_utf8_lossy(other)
            ),
        }
    }

    /// The read's answer, and whether answering it ran the composite.
    fn read(&self, name: &str) -> (String, bool) {
        let before = self.runs_of(name);
        let answer = block_on(self.kernel.issue(
            Request::new(
                Verb::Source,
                Iri::parse(format!("urn:example:read:{name}")).unwrap(),
            ),
            &Capability::root(),
        ))
        .unwrap_or_else(|e| panic!("reading {name}: {e}"));
        (
            String::from_utf8(answer.bytes).unwrap(),
            self.runs_of(name) != before,
        )
    }

    /// Read, and prove the answer is now held.
    fn warm(&self, name: &str) -> String {
        let (first, _) = self.read(name);
        assert!(self.is_cached(name), "`{name}` was not cached after a read");
        let (again, ran) = self.read(name);
        assert!(
            !ran,
            "`{name}` recomputed on a second read with no write between"
        );
        assert_eq!(again, first);
        first
    }

    fn assert_cached(&self, name: &str) {
        assert!(self.is_cached(name), "urn:kernel:cached: `{name}` was cut");
        let (_, ran) = self.read(name);
        assert!(
            !ran,
            "`{name}` was recomputed; it should have stayed cached"
        );
    }

    fn assert_cut(&self, name: &str) {
        assert!(
            !self.is_cached(name),
            "urn:kernel:cached: `{name}` is still held"
        );
        let (_, ran) = self.read(name);
        assert!(ran, "`{name}` was served from the cache");
    }

    fn sink(&self, iri: &str, args: &[(&str, &str)], capability: &Capability) -> Result<String> {
        let mut request = Request::new(Verb::Sink, Iri::parse(iri).unwrap());
        for (name, value) in args {
            request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
        }
        block_on(self.kernel.issue(request, capability))
            .map(|answer| String::from_utf8(answer.bytes).unwrap())
    }

    /// A write to `graph` through the scoped door, under its owner's grants.
    fn write(&self, graph: &str, update: &str) {
        self.sink(
            "urn:iki:store:graph-update",
            &[("graph", graph), ("content", update)],
            &Capability::scoped([cap_write_graph(graph), cap_read_graph(graph)]),
        )
        .unwrap_or_else(|e| panic!("writing {update}: {e}"));
    }

    fn insert(&self, graph: &str, s: &str, p: &str, o: &str) {
        self.write(
            graph,
            &format!("INSERT DATA {{ GRAPH <{graph}> {{ <{s}> <{p}> {o} }} }}"),
        );
    }

    fn delete(&self, graph: &str, s: &str, p: &str, o: &str) {
        self.write(
            graph,
            &format!("DELETE DATA {{ GRAPH <{graph}> {{ <{s}> <{p}> {o} }} }}"),
        );
    }

    fn view_read(&self, args: &Read, capability: &Capability) -> Result<String> {
        let mut request = Request::new(Verb::Source, Iri::parse(&args.0).unwrap());
        for (name, value) in &args.1 {
            request = request.with_arg(name.as_str(), ArgRef::Inline(value.as_bytes().to_vec()));
        }
        block_on(self.kernel.issue(request, capability))
            .map(|answer| String::from_utf8(answer.bytes).unwrap())
    }

    /// The threads `urn:kernel:threads` lists as cut.
    fn cut_threads(&self) -> String {
        let answer = block_on(self.kernel.issue(
            Request::new(Verb::Source, Iri::parse("urn:kernel:threads").unwrap()),
            &Capability::root(),
        ))
        .unwrap();
        String::from_utf8(answer.bytes).unwrap()
    }
}

fn iri(term: &str) -> String {
    format!("<{term}>")
}

/// The rows of a CSV answer of `?s ?p ?o`, header dropped.
fn rows(csv: &str) -> BTreeSet<(String, String, String)> {
    csv.lines()
        .skip(1)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut cells = line.trim_end_matches('\r').splitn(3, ',');
            (
                cells.next().unwrap().to_string(),
                cells.next().unwrap().to_string(),
                cells.next().unwrap().to_string(),
            )
        })
        .collect()
}

/// A small deterministic generator, so a failure replays.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// ★ The oracle. A random mix of writes on listed and unlisted predicates, membership
/// changes in and out, and deletions; after each, the view equals a filter of the graph
/// computed fresh (in this test, from its own model of the graph, and by the store, through
/// the graph's own read), and it was recomputed exactly when the write named a listed
/// predicate or the membership predicate.
///
/// Every write here really changes the graph (no insert of a triple already there, no
/// delete of one that is not), so "named a listed predicate" and "changed one" coincide.
#[test]
fn the_view_is_always_a_fresh_filter_and_recomputes_exactly_on_listed_writes() {
    let listed = [STATUS, PRIORITY, BLOCKS];
    let filter = format!(
        "SELECT ?s ?p ?o WHERE {{ ?s <{STATUS}> <{OPEN}> . ?s ?p ?o . \
         VALUES ?p {{ <{STATUS}> <{PRIORITY}> <{BLOCKS}> }} }} ORDER BY ?s ?p ?o"
    );
    let world = World::new(vec![
        ("view", open_queue(G)),
        ("filter", graph_read(G, &filter)),
    ]);
    let mut graph: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut rng = Rng(0x5109_2026_1218);
    let items: Vec<String> = (0..6).map(|i| format!("urn:item:{i}")).collect();
    let objects = |p: &str, n: u64| -> (String, String) {
        // (SPARQL term, CSV cell)
        match p {
            STATUS => {
                if n.is_multiple_of(2) {
                    (iri(OPEN), OPEN.to_string())
                } else {
                    (iri(CLOSED), CLOSED.to_string())
                }
            }
            COMMENT => (format!("\"note {n}\""), format!("note {n}")),
            _ => {
                let o = format!("urn:value:{n}");
                (iri(&o), o)
            }
        }
    };
    world.warm("view");
    let mut recomputed = 0;
    let mut kept = 0;
    for step in 0..120 {
        let s = &items[rng.below(items.len() as u64) as usize];
        let p = [STATUS, PRIORITY, BLOCKS, COMMENT, COMMENT][rng.below(5) as usize];
        let n = rng.below(4);
        let (term, cell) = objects(p, n);
        let triple = (s.clone(), p.to_string(), cell);
        if graph.contains(&triple) {
            world.delete(G, s, p, &term);
            graph.remove(&triple);
        } else {
            world.insert(G, s, p, &term);
            graph.insert(triple);
        }
        let names_listed = listed.contains(&p);
        let held = world.is_cached("view");
        assert_eq!(
            held,
            !names_listed,
            "step {step}: a write to <{p}> left the view {}",
            if held { "cached" } else { "cut" }
        );
        let (answer, ran) = world.read("view");
        assert_eq!(ran, names_listed, "step {step}: write to <{p}>");
        if ran {
            recomputed += 1;
        } else {
            kept += 1;
        }
        let members: BTreeSet<&String> = graph
            .iter()
            .filter(|(_, p, o)| p == STATUS && o == OPEN)
            .map(|(s, _, _)| s)
            .collect();
        let expected: BTreeSet<(String, String, String)> = graph
            .iter()
            .filter(|(s, p, _)| members.contains(s) && listed.contains(&p.as_str()))
            .cloned()
            .collect();
        assert_eq!(rows(&answer), expected, "step {step}: against the model");
        let (fresh, _) = world.read("filter");
        assert_eq!(answer, fresh, "step {step}: against the graph's own read");
    }
    // The mix exercised both branches.
    assert!(
        recomputed > 20 && kept > 20,
        "{recomputed} recomputed, {kept} kept"
    );
}

/// ★ The reproduction of the item's claim, and its fix side by side: a comment on an item
/// cuts every cached read of the graph, and leaves the view's in place.
#[test]
fn a_write_to_an_unlisted_predicate_cuts_the_graph_read_and_not_the_view() {
    let world = World::new(vec![
        ("view", open_queue(G)),
        ("graph", graph_read(G, EVERY)),
    ]);
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    world.warm("view");
    world.warm("graph");
    world.insert(G, "urn:item:1", COMMENT, "\"looks good\"");
    world.assert_cut("graph");
    world.assert_cached("view");
    // A body edit through a `WHERE` with constant predicates is classified too.
    world.write(
        G,
        &format!(
            "DELETE {{ GRAPH <{G}> {{ <urn:item:1> <{COMMENT}> ?old }} }} \
             INSERT {{ GRAPH <{G}> {{ <urn:item:1> <{COMMENT}> \"edited\" }} }} \
             WHERE {{ GRAPH <{G}> {{ <urn:item:1> <{COMMENT}> ?old }} }}"
        ),
    );
    world.assert_cut("graph");
    world.assert_cached("view");
}

#[test]
fn membership_in_and_out_recomputes_and_is_reflected() {
    let world = World::new(vec![("view", open_queue(G))]);
    world.insert(G, "urn:item:1", PRIORITY, &iri("urn:value:1"));
    let empty = world.warm("view");
    assert!(rows(&empty).is_empty(), "not a member yet: {empty}");
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    let (answer, ran) = world.read("view");
    assert!(ran);
    assert!(answer.contains("urn:value:1"), "a member now: {answer}");
    world.write(
        G,
        &format!(
            "DELETE {{ GRAPH <{G}> {{ ?i <{STATUS}> <{OPEN}> }} }} \
             INSERT {{ GRAPH <{G}> {{ ?i <{STATUS}> <{CLOSED}> }} }} \
             WHERE {{ GRAPH <{G}> {{ ?i <{STATUS}> <{OPEN}> }} }}"
        ),
    );
    let (answer, ran) = world.read("view");
    assert!(ran);
    assert!(rows(&answer).is_empty(), "closed, so out: {answer}");
}

#[test]
fn a_broad_update_and_a_load_cut_every_view() {
    let world = World::new(vec![
        ("g", open_queue(G)),
        ("other", open_queue(OTHER)),
        ("g-status", view_of(G, &[STATUS], None, EVERY)),
    ]);
    for name in ["g", "other", "g-status"] {
        world.warm(name);
    }
    world
        .sink(
            "urn:iki:store:update",
            &[(
                "content",
                "INSERT DATA { GRAPH <urn:example:third> { <urn:a> <urn:b> <urn:c> } }",
            )],
            &Capability::root(),
        )
        .unwrap();
    for name in ["g", "other", "g-status"] {
        world.assert_cut(name);
    }
    world
        .sink(
            "urn:iki:store:load",
            &[
                ("content", "<urn:a> <urn:unlisted> <urn:c> ."),
                ("format", "application/n-triples"),
                ("graph", "urn:example:third"),
            ],
            &Capability::root(),
        )
        .unwrap();
    for name in ["g", "other", "g-status"] {
        world.assert_cut(name);
    }
}

#[test]
fn two_graphs_never_cut_each_others_views() {
    let world = World::new(vec![("g", open_queue(G)), ("other", open_queue(OTHER))]);
    world.warm("g");
    world.warm("other");
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    world.assert_cut("g");
    world.assert_cached("other");
    world.insert(OTHER, "urn:item:1", PRIORITY, &iri("urn:value:1"));
    world.assert_cut("other");
    world.assert_cached("g");
}

#[test]
fn two_definitions_on_one_graph_are_independent() {
    let world = World::new(vec![
        ("status", view_of(G, &[STATUS], None, EVERY)),
        ("priority", view_of(G, &[PRIORITY], None, EVERY)),
    ]);
    world.warm("status");
    world.warm("priority");
    world.insert(G, "urn:item:1", PRIORITY, &iri("urn:value:1"));
    world.assert_cut("priority");
    world.assert_cached("status");
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    world.assert_cut("status");
    world.assert_cached("priority");
    // And their threads are distinct, under the names `view_thread` gives.
    let threads = world.cut_threads();
    let status = view_thread(G, &[STATUS], None).unwrap();
    let priority = view_thread(G, &[PRIORITY], None).unwrap();
    assert_ne!(status, priority);
    assert!(threads.contains(&status), "{status} in {threads}");
    assert!(threads.contains(&priority), "{priority} in {threads}");
}

#[test]
fn an_unclassifiable_write_cuts_every_view_of_its_graph() {
    let unclassifiable = [
        // A template whose predicate is a variable: deleting a whole item.
        format!(
            "DELETE {{ GRAPH <{G}> {{ <urn:item:9> ?p ?o }} }} \
             WHERE {{ GRAPH <{G}> {{ <urn:item:9> ?p ?o }} }}"
        ),
        format!("CLEAR GRAPH <{G}>"),
        format!("DROP SILENT GRAPH <{G}>"),
    ];
    for update in unclassifiable {
        let world = World::new(vec![
            ("status", view_of(G, &[STATUS], None, EVERY)),
            ("queue", open_queue(G)),
            ("other", open_queue(OTHER)),
        ]);
        // Only unlisted predicates are there to delete, so the views' content is unchanged:
        // they are cut because the write could not be classified, not because they changed.
        world.insert(G, "urn:item:9", COMMENT, "\"x\"");
        for name in ["status", "queue", "other"] {
            world.warm(name);
        }
        world.write(G, &update);
        world.assert_cut("status");
        world.assert_cut("queue");
        world.assert_cached("other");
    }
}

#[test]
fn the_graph_read_grant_suffices_and_nothing_else_does() {
    let world = World::new(vec![]);
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    world.insert(G, "urn:item:1", PRIORITY, &iri("urn:value:1"));
    let read = open_queue(G);
    let answer = world
        .view_read(&read, &Capability::scoped([cap_read_graph(G)]))
        .expect("the graph's read grant reads its view");
    assert!(answer.contains("urn:value:1"), "{answer}");
    for (who, capability) in [
        (
            "another graph's read grant",
            Capability::scoped([cap_read_graph(OTHER)]),
        ),
        (
            "the broad read grant",
            Capability::scoped([CAP_READ.to_string()]),
        ),
        (
            "the graph's write grant",
            Capability::scoped([cap_write_graph(G)]),
        ),
        ("nothing", Capability::scoped(Vec::<String>::new())),
    ] {
        let refused = world.view_read(&read, &capability);
        assert!(
            matches!(&refused, Err(Error::Denied(_))),
            "{who}: {refused:?}"
        );
    }
    // Cutting a view's thread directly needs the graph's write grant.
    let thread = view_thread(G, &[PRIORITY, BLOCKS], Some((STATUS, OPEN))).unwrap();
    let refused = world.sink(&thread, &[], &Capability::scoped([cap_read_graph(G)]));
    assert!(matches!(&refused, Err(Error::Denied(_))), "{refused:?}");
    world
        .sink(&thread, &[], &Capability::scoped([cap_write_graph(G)]))
        .expect("the write grant cuts it");
}

#[test]
fn a_view_never_shows_what_its_graph_read_would_not() {
    let world = World::new(vec![]);
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    world.insert(OTHER, "urn:item:1", PRIORITY, &iri("urn:value:secret"));
    world
        .sink(
            "urn:iki:store:update",
            &[(
                "content",
                &format!("INSERT DATA {{ <urn:item:1> <{PRIORITY}> <urn:value:default> }}"),
            )],
            &Capability::root(),
        )
        .unwrap();
    let everything = "SELECT ?s ?p ?o WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";
    let answer = world
        .view_read(
            &view_of(G, &[STATUS, PRIORITY], Some((STATUS, OPEN)), everything),
            &Capability::scoped([cap_read_graph(G)]),
        )
        .unwrap();
    assert!(!answer.contains("secret"), "{answer}");
    assert!(!answer.contains("urn:value:default"), "{answer}");
    let refused = world.view_read(
        &view_of(
            G,
            &[STATUS],
            None,
            &format!("SELECT * WHERE {{ GRAPH <{OTHER}> {{ ?s ?p ?o }} }}"),
        ),
        &Capability::scoped([cap_read_graph(G)]),
    );
    assert!(
        matches!(&refused, Err(Error::InvalidArgument { name, .. }) if name == "query"),
        "{refused:?}"
    );
}

/// The consumer's query runs unchanged: a bare pattern and `GRAPH <G>` both read the view,
/// and give what the graph read gives for the triples the view holds.
#[test]
fn the_graph_query_runs_unchanged_against_the_view() {
    let world = World::new(vec![]);
    world.insert(G, "urn:item:1", STATUS, &iri(OPEN));
    world.insert(G, "urn:item:1", PRIORITY, &iri("urn:value:1"));
    world.insert(G, "urn:item:2", STATUS, &iri(CLOSED));
    world.insert(G, "urn:item:2", PRIORITY, &iri("urn:value:2"));
    let query = format!(
        "SELECT ?item ?priority WHERE {{ GRAPH <{G}> {{ ?item <{STATUS}> <{OPEN}> ; \
         <{PRIORITY}> ?priority }} }} ORDER BY ?item"
    );
    let root = Capability::root();
    let through_graph = world.view_read(&graph_read(G, &query), &root).unwrap();
    let through_view = world
        .view_read(
            &view_of(G, &[PRIORITY], Some((STATUS, OPEN)), &query),
            &root,
        )
        .unwrap();
    assert_eq!(through_view, through_graph);
    assert!(through_view.contains("urn:value:1") && !through_view.contains("urn:value:2"));
}

#[test]
fn the_bounds_refuse() {
    let world = World::new(vec![]);
    let root = Capability::root();
    let refused = |read: Read, arg: &str| {
        let answer = world.view_read(&read, &root);
        assert!(
            matches!(&answer, Err(Error::InvalidArgument { name, .. }) if name == arg),
            "{arg}: {answer:?}"
        );
    };
    let many: Vec<String> = (0..=ikigai_store::view::MAX_VIEW_PREDICATES)
        .map(|i| format!("urn:p:{i}"))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    refused(view_of(G, &many, None, EVERY), "predicates");
    // At the bound, accepted; the membership predicate counts toward it.
    let at = &many[..ikigai_store::view::MAX_VIEW_PREDICATES];
    world
        .view_read(&view_of(G, at, None, EVERY), &root)
        .unwrap();
    refused(view_of(G, at, Some((STATUS, OPEN)), EVERY), "predicates");
    let long = format!(
        "urn:p:{}",
        "x".repeat(ikigai_store::view::MAX_VIEW_IRI_BYTES)
    );
    refused(view_of(G, &[&long], None, EVERY), "predicates");
    refused(view_of(G, &[STATUS], Some((&long, OPEN)), EVERY), "member");
    refused(view_of(G, &[], None, EVERY), "predicates");
    refused(view_of(G, &["not an iri"], None, EVERY), "predicates");
    // The wording: the action first, then the bound by name and number, and what was asked.
    let wording = |read: Read| match world.view_read(&read, &root) {
        Err(Error::InvalidArgument { detail, .. }) => detail,
        other => panic!("{other:?}"),
    };
    let detail = wording(view_of(G, &many, None, EVERY));
    assert!(detail.starts_with("list at most 64 predicates"), "{detail}");
    assert!(
        detail.contains("MAX_VIEW_PREDICATES") && detail.contains("lists 65"),
        "{detail}"
    );
    assert!(detail.contains("urn:iki:store:graph-select"), "{detail}");
    let detail = wording(view_of(G, &[&long], None, EVERY));
    assert!(
        detail.starts_with("use IRIs of at most 1024 bytes"),
        "{detail}"
    );
    assert!(
        detail.contains("MAX_VIEW_IRI_BYTES") && detail.contains("1030 bytes"),
        "{detail}"
    );
    let mut one_iri = view_of(G, &[STATUS], None, EVERY);
    one_iri.1.push(("member".to_string(), STATUS.to_string()));
    refused(one_iri, "member");
    refused(
        view_of(&format!("{G} {OTHER}"), &[STATUS], None, EVERY),
        "graph",
    );
}

/// Past the store's bound on remembered definitions, a view is still answered, and never
/// cached: a write could not find it to cut it.
#[test]
fn a_view_past_the_definition_bound_is_answered_uncached() {
    let per_graph = ikigai_store::view::MAX_VIEWS_PER_GRAPH;
    let mut reads = Vec::new();
    let names: Vec<String> = (0..=per_graph).map(|i| format!("v{i}")).collect();
    for (i, name) in names.iter().enumerate() {
        reads.push((
            name.as_str(),
            view_of(G, &[&format!("urn:p:{i}")], None, EVERY),
        ));
    }
    let world = World::new(reads);
    for name in &names[..per_graph] {
        world.warm(name);
    }
    let last = &names[per_graph];
    world.read(last);
    assert!(
        !world.is_cached(last),
        "a definition past the bound was cached"
    );
    let (_, ran) = world.read(last);
    assert!(ran);
    // A known one stays cached and cut-able as before.
    world.insert(G, "urn:item:1", "urn:p:0", "<urn:o>");
    world.assert_cut(&names[0]);
    world.assert_cached(&names[1]);
}

/// The view's answer hangs from its own thread and the store-wide ones, never the graph's.
#[test]
fn the_view_does_not_depend_on_the_graph_thread() {
    let world = World::new(vec![("view", open_queue(G))]);
    world.warm("view");
    // Cut the graph's own thread directly, as a host refreshing reads of the graph would.
    world
        .sink(
            &graph_thread(G),
            &[],
            &Capability::scoped([cap_write_graph(G)]),
        )
        .unwrap();
    assert!(world.cut_threads().contains(&graph_thread(G)));
    world.assert_cached("view");
}
