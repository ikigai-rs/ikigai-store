//! The agent lane (ledger #5078): slots a host grants some clients that page reads cannot take.
//!
//! The claim, reproduced before the lane existed: on 0.7.2 a store's callers share one pool
//! (the cap less the host's reserve), so once page reads fill it an agent's short read waits
//! behind them, for up to its whole budget, and is refused. ikigai-gonk's reproduction is its
//! `tests/store_starvation_4821.rs`. Here two principals' runaways fill the pool through the
//! store's own door, a third caller is refused at once, and a holder of
//! `urn:cap:store:lane:name:agent` is answered on the lane. A holder of a wildcard is not.
//!
//! ⚠ The runaways this file starts are left to the end of the binary, each holding a core, as
//! in `tests/overdue_share.rs`.

use futures::executor::block_on;
use ikigai_core::{ArgRef, Capability, Error, Iri, Kernel, Request, Verb};
use ikigai_store::budget::{TimeBudget, CAP_LANE_AGENT};
use ikigai_store::{space, DurableStore, CAP_READ};
use std::sync::Arc;
use std::time::Duration;

/// 60 nodes, two `<urn:p>` edges each, as `tests/overdue_share.rs` seeds it.
fn seed(kernel: &Kernel) {
    let mut triples = String::new();
    for i in 0..60usize {
        for j in [i + 1, i * 7 + 3] {
            triples.push_str(&format!("<urn:n{i}> <urn:p> <urn:n{}> . ", j % 60));
        }
    }
    block_on(kernel.issue(
        Request::new(Verb::Sink, Iri::parse("urn:iki:store:update").unwrap()).with_arg(
            "content",
            ArgRef::Inline(format!("INSERT DATA {{ {triples} }}").into_bytes()),
        ),
        &Capability::root(),
    ))
    .expect("seeding");
}

/// `COUNT(*)` over a six-way cross product, which oxigraph's aggregate loop does not stop.
fn unstoppable() -> String {
    let patterns: String = (0..6).map(|i| format!("?s{i} ?p{i} ?o{i} . ")).collect();
    format!("SELECT (COUNT(*) AS ?n) WHERE {{ {patterns}}}")
}

fn select(kernel: &Kernel, capability: &Capability, query: &str) -> ikigai_core::Result<String> {
    block_on(
        kernel.issue(
            Request::new(Verb::Source, Iri::parse("urn:iki:store:select").unwrap())
                .with_arg("query", ArgRef::Inline(query.as_bytes().to_vec())),
            capability,
        ),
    )
    .map(|rep| String::from_utf8_lossy(&rep.bytes).into_owned())
}

/// A page reader signed in as `who`: read, and a principal.
fn reader(who: &str) -> Capability {
    Capability::scoped([CAP_READ])
        .with_principal(&format!("urn:example:person:{who}"))
        .unwrap()
}

/// An agent holding `grant` beside read, with a principal of its own.
fn agent(grant: &str) -> Capability {
    Capability::scoped([CAP_READ, grant])
        .with_principal("urn:example:agent:worker")
        .unwrap()
}

/// Fire `n` runaways at once under `capability` and wait for every caller's answer.
fn runaways(kernel: &Arc<Kernel>, capability: &Capability, n: usize) -> Vec<Error> {
    let handles: Vec<_> = (0..n)
        .map(|_| {
            let (kernel, capability) = (Arc::clone(kernel), capability.clone());
            std::thread::spawn(move || select(&kernel, &capability, &unstoppable()))
        })
        .collect();
    handles
        .into_iter()
        .map(|handle| match handle.join().unwrap() {
            Err(e @ (Error::OverBudget { detail: _ } | Error::Unavailable(_))) => e,
            other => panic!("expected a Timeout or Unavailable, got {other:?}"),
        })
        .collect()
}

/// ★ The item's case, through the store's door: a cap of 4, the default reserve of 1 and a
/// lane of 1 leave a pool of 2 with a share of 1. Two readers' runaways fill the pool; a
/// third reader is refused at once, naming the lane; the agent holding the exact grant is
/// answered; an agent holding only a wildcard is refused like the third reader.
#[test]
fn an_agent_is_answered_on_the_lane_while_page_reads_fill_the_pool() {
    let budget = TimeBudget::new(Duration::from_millis(300))
        .with_max_overdue(4)
        .with_lane(1)
        .expect("a lane of 1 leaves the pool 2");
    assert_eq!(
        (budget.reserve(), budget.lane(), budget.caller_share()),
        (1, 1, 1)
    );
    let store = DurableStore::in_memory().unwrap().with_time_budget(budget);
    assert_eq!(store.time_budget().lane(), 1);
    let kernel = Arc::new(Kernel::new(Arc::new(space(store.clone()))));
    seed(&kernel);

    for who in ["alice", "bob"] {
        let answers = runaways(&kernel, &reader(who), 3);
        let timeouts = answers
            .iter()
            .filter(|e| matches!(e, Error::OverBudget { .. }))
            .count();
        assert_eq!(timeouts, 1, "one share each: {answers:?}");
    }
    assert_eq!(store.overdue_evaluations(), 2);

    match select(&kernel, &reader("carol"), "ASK { ?s <urn:p> ?o }") {
        Err(Error::Unavailable(message)) => {
            assert!(
                message.contains(
                    "the most its callers may have together is 2, the cap of 4 less 1 reserved \
                     for the host and 1 for the agent lane"
                ),
                "{message}"
            );
            assert!(message.contains(CAP_LANE_AGENT), "{message}");
        }
        other => panic!("expected the pool to refuse a page reader, got {other:?}"),
    }
    for wildcard in ["urn:cap:*", "urn:cap:store:*", "urn:cap:store:lane:*"] {
        assert!(
            matches!(
                select(&kernel, &agent(wildcard), "ASK { ?s <urn:p> <urn:n1> }"),
                Err(Error::Unavailable(_))
            ),
            "{wildcard} must not reach the lane"
        );
    }
    let answered = select(&kernel, &agent(CAP_LANE_AGENT), "ASK { <urn:n0> ?p ?o }");
    assert!(
        matches!(&answered, Ok(a) if a.contains("true")),
        "the agent's read is answered on the lane: {answered:?}"
    );
}

/// A store configured with no lane keeps 0.7.2's shape, and one the host sizes past the
/// bound is refused before it is built, naming the setting.
#[test]
fn the_lane_is_sized_at_startup_and_bounded() {
    let budget = TimeBudget::new(Duration::from_millis(300)).with_max_overdue(4);
    assert_eq!(budget.lane(), 0);
    match budget.with_lane(3) {
        Err(Error::InvalidArgument { name, detail }) => {
            assert_eq!(name, "lane");
            assert!(detail.contains("4 - 1 - 1 = 2"), "{detail}");
        }
        other => panic!("expected the lane to be refused, got {other:?}"),
    }
    assert_eq!(budget.with_lane(2).unwrap().lane(), 2);
}

/// The bound holds whatever order the host configures in (ledger #5078 rework): a lane set
/// before a smaller cap, or a larger reserve, is never silently shrunk. The final budget is
/// refused by `validate`, and the store it is given to refuses every read, the host's too,
/// with the same `InvalidArgument` naming `lane`, before any evaluation runs.
#[test]
fn a_lane_left_too_big_by_a_later_setting_is_refused_by_the_store() {
    let lane = TimeBudget::new(Duration::from_millis(300))
        .with_max_overdue(4)
        .with_lane(2)
        .expect("a lane of 2 leaves the pool 1");
    for (late, arithmetic) in [
        (lane.with_max_overdue(3), "3 - 1 - 1 = 1"),
        (lane.with_reserve(2), "4 - 2 - 1 = 1"),
    ] {
        assert_eq!(late.lane(), 2, "never shrunk");
        let refused = late.validate().unwrap_err();
        assert!(refused.to_string().contains(arithmetic), "{refused}");
        let store = DurableStore::in_memory().unwrap().with_time_budget(late);
        let kernel = Kernel::new(Arc::new(space(store)));
        for capability in [Capability::root(), reader("alice"), agent(CAP_LANE_AGENT)] {
            match select(&kernel, &capability, "SELECT * WHERE { ?s ?p ?o }") {
                Err(Error::InvalidArgument { name, detail }) => {
                    assert_eq!(name, "lane");
                    assert!(detail.contains(arithmetic), "{detail}");
                }
                other => panic!("expected the lane to be refused, got {other:?}"),
            }
        }
    }
}

/// The reproduction: the same store with no lane (0.7.2's admission) refuses the agent's read
/// once two readers' runaways fill the pool, exactly as it refuses any page reader.
#[test]
fn without_a_lane_the_agent_is_refused_behind_page_reads() {
    let store = DurableStore::in_memory()
        .unwrap()
        .with_time_budget(TimeBudget::new(Duration::from_millis(300)).with_max_overdue(3));
    let kernel = Arc::new(Kernel::new(Arc::new(space(store.clone()))));
    seed(&kernel);
    for who in ["alice", "bob"] {
        runaways(&kernel, &reader(who), 3);
    }
    assert_eq!(store.overdue_evaluations(), 2);
    match select(&kernel, &agent(CAP_LANE_AGENT), "ASK { <urn:n0> ?p ?o }") {
        Err(Error::Unavailable(message)) => {
            assert!(
                message.contains("the cap of 3 less 1 reserved for the host)"),
                "0.7.2's wording, with no lane in it: {message}"
            );
            assert!(!message.contains("agent lane"), "{message}");
        }
        other => panic!("expected the full pool to refuse the agent, got {other:?}"),
    }
}
