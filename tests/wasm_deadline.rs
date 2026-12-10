#![cfg(target_family = "wasm")]

use ikigai_core::{ArgRef, Capability, Iri, Kernel, Request, Verb};
use ikigai_store::{space, DurableStore, CAP_READ};
use std::sync::Arc;
use wasm_bindgen_test::wasm_bindgen_test;

#[wasm_bindgen_test]
async fn query_runs_through_deadline() {
    let store = DurableStore::in_memory().unwrap();
    let kernel = Kernel::new(Arc::new(space(store)));
    let request = Request::new(Verb::Source, Iri::parse("urn:iki:store:select").unwrap()).with_arg(
        "query",
        ArgRef::Inline(b"SELECT * WHERE { VALUES ?x { 42 } }".to_vec()),
    );
    let reply = kernel
        .issue(request, &Capability::scoped([CAP_READ]))
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&reply.bytes).contains("42"));
}

#[wasm_bindgen_test]
async fn update_runs_through_deadline() {
    let store = DurableStore::in_memory().unwrap();
    let kernel = Kernel::new(Arc::new(space(store)));
    let request = Request::new(Verb::Sink, Iri::parse("urn:iki:store:update").unwrap()).with_arg(
        "content",
        ArgRef::Inline(b"INSERT DATA { <urn:s> <urn:p> <urn:o> }".to_vec()),
    );
    kernel
        .issue(request, &Capability::scoped([ikigai_store::CAP_WRITE]))
        .await
        .unwrap();
}

#[wasm_bindgen_test]
fn consumer_evaluation_runs_through_deadline() {
    let budget =
        ikigai_store::budget::EvaluationBudget::new(ikigai_store::budget::TimeBudget::default());
    let result = budget.run(
        "SELECT * WHERE {}",
        &Capability::scoped([CAP_READ]),
        None,
        |_| Ok(42),
    );
    assert_eq!(result.unwrap(), 42);
}

#[wasm_bindgen_test]
async fn dump_body_works_on_wasm() {
    let store = DurableStore::in_memory().unwrap();
    let kernel = Kernel::new(Arc::new(space(store)));
    let request = Request::new(Verb::Source, Iri::parse("urn:iki:store:dump").unwrap());
    kernel
        .issue_body(request, &Capability::scoped([CAP_READ]))
        .await
        .unwrap();
}
