//! A TIME budget on every SPARQL evaluation (ledger #964).
//!
//! [`crate::limits`] bounds the STACK a query can claim, because a stack overflow aborts the
//! whole host. It says nothing about time, and time is the cheaper attack: on oxigraph
//! 0.5.11, release build, measured 2026-10-09 by `tests/sparql_time_measure.rs`,
//!
//! | query | bytes | time |
//! | --- | --- | --- |
//! | `FILTER(1‖1‖…)`, 10,000 terms | 30 KB | 1.4 s |
//! | the same, 40,000 terms | 120 KB | 30 s |
//! | a 1,000-step property path `:p/:p/…` | 3 KB | 19 s |
//! | a 2,000-step property path | 6 KB | > 60 s, killed |
//! | 250 triple patterns `?s <p> ?o0 . ?s <p> ?o1 …` | 4.7 KB | 13 s |
//! | 500 triple patterns | 9 KB | > 30 s, killed |
//! | a cross product of 6 patterns `?s0 ?p0 ?o0 . …` over 120 quads | 118 B | > 30 s, killed |
//!
//! — all inside [`crate::limits`]' byte and nesting bounds, and all reachable by any caller
//! that may read. Three layers now stand between a caller and that, at every door that
//! evaluates caller SPARQL (the eight query IRIs and both update IRIs).
//!
//! # 1. The algebra is bounded before oxigraph plans it
//!
//! **oxigraph checks its cancellation token only where the evaluator touches the dataset**
//! (a quad-pattern scan, a named-graph scan, internalizing a term). Its PLANNER touches none:
//! `sparopt`'s greedy join reordering is about cubic in the operands of one join, and an
//! `OPTIONAL` chain or a long `‖` is quadratic. Measured, a 1,000-step path whose token
//! fired at 1 s returned "cancelled" 18 s later, and a 40,000-term `‖` chain finished 29 s
//! after it. So the parsed query is measured first — [`MAX_JOIN_OPERANDS`] in any one join,
//! [`MAX_ALGEBRA_NODES`] in the whole query or update — and refused past either with a typed
//! `InvalidArgument` naming the bound, like the stack bounds. Inside both, the worst plan
//! measured is ~125 ms. ([`check_query`], [`check_update`]; the walk and the constants are
//! kept identical to `ikigai-sparql`'s, from which they come.)
//!
//! # 2. A deadline, and the caller is answered at it
//!
//! - **The caller waits at most the budget.** The evaluation runs on another thread (sized as
//!   [`crate::limits::on_sparql_stack`] sizes one): a query on one spawned for it, an update on
//!   the store's one long-lived writer thread, because a write committed on a freshly spawned
//!   thread degrades RocksDB's memtable (ledger #1127, `Writer`). Past the budget the caller
//!   gets a typed [`Error::OverBudget`] naming it — never a partial answer: a bound refuses,
//!   it does not truncate — which nothing in a retry chain repeats and no circuit breaker
//!   counts (ledger #4504). An update's budget includes any time it waited behind another;
//!   one refused while still waiting for the writes ahead of it, before it took the write
//!   lock, is answered [`Error::Timeout`] instead, because what ran out was that wait.
//! - **The evaluation is told to stop** through oxigraph's [`CancellationToken`], and this
//!   crate's serializers check the same token on every row, so a query whose cost is in its
//!   rows stops between two of them.
//! - **An update that ran out of time writes nothing**, then or later. Its commit happens
//!   under the same lock the caller takes to give up (`Deadline::settle`), so either the
//!   caller is told it succeeded, or it is told it timed out and the transaction is dropped
//!   uncommitted. A write never lands after its caller was told it did not.
//!
//! # 3. What still cannot be stopped is counted and capped
//!
//! Inside the algebra bounds, oxigraph's operators that consume their whole input before
//! yielding — an aggregate, `ORDER BY`, the build side of a join, and its cross-product and
//! hash-join loops over rows already in memory — do not check the token either: a 4-way
//! cross product under `COUNT(*)` ran seconds past its cancellation, and a 6-way one was still
//! running when killed at 30 s. **There is no way to stop a Rust thread from outside it.** So:
//!
//! - **The caller is still answered at the budget**, and an async executor thread is not held
//!   for the life of the evaluation.
//! - **It is counted.** An evaluation still running after its caller gave up is OVERDUE;
//!   [`DurableStore::overdue_evaluations`](crate::DurableStore::overdue_evaluations) says how
//!   many there are right now.
//! - **It is capped, and the cap is on what is IN FLIGHT** (ledger #1427). A read reserves one
//!   of [`TimeBudget::max_overdue`] slots before its thread starts and gives it back when the
//!   thread ends, however it ends. So at most that many reads evaluate on one store at once,
//!   and so at most that many can outlive their callers: **one store's callers can pin at most
//!   `max_overdue` cores with reads, and as many again with updates** (an update takes no read
//!   slot, and one waiting in the writer's queue holds nothing, but a refused update oxigraph
//!   cannot stop keeps a writer thread while another takes the queue, so at most `max_overdue`
//!   updates run at once, the host's included: see `Writer::replace`, ledger #3271). A read
//!   that finds every slot taken WAITS for one, within its own budget
//!   (the wait counts against it), and is refused with a transient [`Error::Unavailable`] if
//!   none comes free; while `max_overdue` evaluations are OVERDUE, every new one, read or
//!   update, is refused at once with an `Unavailable` saying why. The price is that SPARQL
//!   reads on one store run at most `max_overdue` at a time. Through 0.2.20 nothing was
//!   reserved and the cap was checked against the overdue count alone, which rises only at a
//!   timeout: eight requests arriving together at a cap of 1 all started, and all eight
//!   outlived their callers. Through an [`EvaluationBudget`] the same holds for a consumer's
//!   evaluations, which are all reads.
//! - **No one caller can fill it, and the host always has room** (ledger #1002). Through
//!   0.2.23 the cap was one pool: a caller that could start evaluations oxigraph cannot stop
//!   (gonk's anonymous HTTP door could) filled it, and every evaluation was then refused, the
//!   host's own reads and its backup included. Now a [reserve](TimeBudget::with_reserve) of
//!   the cap's slots is used only by root and by a capability holding [`CAP_RESERVE`], every
//!   other caller together holds at most the rest, and ONE caller holds at most its
//!   [share](TimeBudget::with_caller_share) of that. One caller is one principal, and every
//!   capability that names none, every anonymous request among them, is ONE caller: a
//!   fingerprint of the scopes would be a key the caller can rotate (see `Caller`). A read
//!   past its share or the pool waits within its budget and is refused at once while what it
//!   may use is all overdue, naming whose share it was and how a host raises it.
//! - **A host may give some callers a lane page reads cannot take** (ledger #5078). An
//!   [agent lane](TimeBudget::with_lane) of the cap's slots is taken from the pool, and only a
//!   capability holding exactly [`CAP_LANE_AGENT`] uses it, before the pool: gonk's agents,
//!   whose short reads would otherwise wait behind page reads that fill the pool. A full lane
//!   falls back to the pool, and a holder keeps to its own principal's share: a priority on
//!   slots, never an exemption. With no lane (the default) admission is 0.7.2's.
//!
//! The real fix for this layer is upstream: `spareval` checking its token in those loops.
//!
//! **A consumer's own evaluations get all three through [`EvaluationBudget`]** (ledger #1327):
//! intray's `rd match=` asks a caller's ASK of a dataset of its own, never through a door, and
//! until 0.2.18 got the stack bound and nothing about time. Layer 1 is [`check_query`], which
//! the consumer calls itself.
//!
//! # The wait an evaluation notes (ledger #4728)
//!
//! Every evaluation that goes through admission notes how long it waited before its own work
//! began, as the trace note [`WAIT_NOTE`] (`wait=<ms>`) on the invocation that asked for it,
//! answered or refused. It is the measurement ikigai-log's access wait reads (design:
//! ikigai-log `docs/design/access-wait.md`, ledger #4721). In whole milliseconds:
//!
//! - **A read** waits from when its door asked to when it took a slot: **0** if it got one on
//!   its first look, otherwise rounded **up**, so any wait at all notes at least 1. One refused
//!   for want of a slot waited its whole budget; one refused at once at the cap waited 0.
//! - **An update** waits until it takes the store's write lock (`WriteLock::lock_for`),
//!   measured on the writer thread and carried back with the job, rounded up: an update that
//!   queued behind nothing notes the few microseconds it took to reach the lock as 1. One
//!   refused while still queued ([`Error::Timeout`]) waited its whole budget.
//!
//! Its own evaluation is never counted: a read that waited 200 ms and then evaluated for a
//! second notes `wait=200`. A request refused before admission (a malformed `budget=`) notes
//! nothing, and neither does an evaluation on wasm, which has no admission. `trace_note` is a
//! no-op off the trace path, so an untraced request records nothing and costs nothing more.
//! [`EvaluationBudget::run`] has no invocation and notes nothing; it is unchanged.
//!
//! # The evaluation an evaluation notes (ledger #5123)
//!
//! Beside `wait`, an evaluation whose own work began notes how long that work ran, as the
//! trace note [`EVAL_NOTE`] (`eval=<ms>`) on the same invocation. ikigai-log sums it the way it
//! sums `wait`, so a door line splits slot wait from evaluation (design: ikigai-gonk
//! `docs/design/door-tracing.md`, section 9, step 9). It is measured, never derived from a
//! request's duration less its wait: that duration also holds the door's own work, the
//! transport, and, for a streamed answer, the stream.
//!
//! **Unit and rounding**: whole milliseconds, rounded **up** as `wait` is, so any evaluation
//! at all notes at least 1 and `eval=0` is never written. It runs from the end of the wait
//! (a read's work starting on its thread; an update taking the write lock, or its job
//! starting when its work never takes it) until the caller heard, answered or refused; both
//! are read from the same clock, so `wait + eval` is the time spent in admission and
//! evaluation, give or take the 1 ms each rounding adds. One note covers one evaluation:
//!
//! - **Answered**: parsing, planning, evaluation and, for a door that serializes inside its
//!   evaluation, serialization, until the answer reached the caller.
//! - **Answered from the cache**: no note. The kernel answers without invoking the door, so
//!   nothing here runs and neither `wait` nor `eval` is written.
//! - **Refused before its work began**: no note. That is a request refused before admission
//!   (a malformed `budget=`, a lane too big), a read refused for want of a slot or at the
//!   cap, an update refused at the cap or while still queued for the writer
//!   ([`Error::Timeout`]), and a read whose thread could not start. Those still note `wait`
//!   where they went through admission.
//! - **Stopped by its time limit**: from the start of its work until its caller was refused
//!   ([`Error::OverBudget`]): the rest of its budget. The work oxigraph goes on with after
//!   its caller gave up is overdue, not the caller's, and is not counted.
//! - **Refused by its own work** (a query that does not parse, a `SERVICE`, an answer past
//!   its size bound): from the start of its work until that refusal.
//! - **Evaluated in several parts**: one note per evaluation, on the invocation that asked
//!   for it. A door that evaluates twice for one request carries two `eval` notes, as it
//!   carries two `wait` notes, and a request that reaches the store through several doors
//!   (a composite, a reissued canonical read) carries one on each door's event: the reader
//!   sums them. The durable store's streamed dump notes only taking its snapshot; the
//!   stream that follows is the door's answer, not an evaluation.
//!
//! Like `wait`, nothing is noted on wasm, off the trace path, or by
//! [`EvaluationBudget::run`].
//!
//! # Who sets the budget
//!
//! **The host, and a caller can only tighten it.** A store has a [`TimeBudget`] (set with
//! [`DurableStore::with_time_budget`](crate::DurableStore::with_time_budget)):
//!
//! - a **base** every caller gets;
//! - a capability holding `urn:cap:store:budget:<milliseconds>` ([`cap_budget`]) gets the
//!   largest such grant instead, never above the **ceiling**; **root** gets the ceiling;
//! - and any request may carry `budget=<milliseconds>`, which can only LOWER what its
//!   capability gets ([`effective_budget`], the same rule and wording as `ikigai-sparql`'s).
//!
//! Why the capability: it is the one thing a host already stamps per door that a caller
//! cannot forge, and it follows a request down its sub-requests, attenuated, so a handler
//! querying on its caller's behalf runs on its caller's budget, except an ikigai-script run:
//! its capability is narrowed to the script's authority, so a runner's budget grant never
//! follows it on its own; a script DECLARES a budget at publish, and its run gets the least of
//! that, its publisher's grant at publish, the host's ceiling and the runner's own grant
//! (ledger #1384). A per-space
//! option (`ikigai-sparql`'s `space_with_budget`) cannot tell two doors on ONE kernel apart,
//! and two spaces over one store forfeit caching (see
//! [`DurableStore::spaces_bound`](crate::DurableStore::spaces_bound)) — which is why this
//! crate's answer differs from that one's in where the ceiling comes from.
//!
//! ★ **It is monotone in grants, so a caller cannot raise its own budget.** Attenuating a
//! capability can only REMOVE grants, and removing a budget grant can only lower the budget
//! towards the base; `budget=` takes the smaller. That is why the grants raise and nothing in
//! the capability lowers: a "you get less" grant would be one a caller could drop. So an
//! anonymous door gets a small budget by the host setting a small BASE and giving its trusted
//! doors a grant (or root) — or by the door stamping `budget=`, overwriting the caller's.
//!
//! # 4. The SIZE of the answer is bounded too (ledger #970)
//!
//! A deadline bounds how long, not how much: a 49-byte three-pattern cross product over a
//! 120-quad graph serializes 1,728,000 rows — 567 MB of JSON — in 2.2 s, well inside a 5 s
//! budget, all of it held in memory before the first byte leaves (release build,
//! `tests/answer_size_measure.rs`; it is now refused after ~100 ms). So the answer is bounded
//! as well, by the contract this crate shares with `ikigai-sparql`, whose items it copies
//! verbatim ([`DEFAULT_MAX_ROWS`] through [`CappedWriter`]):
//!
//! - **What is counted:** rows for a SELECT, triples for a CONSTRUCT or DESCRIBE, and the
//!   serialized BYTES for every form. **ASK is exempt** (its answer is one boolean). Counting
//!   happens WHILE serializing: the row past the bound is refused before it is written, and
//!   the serializer writes into a [`CappedWriter`], which refuses the write that would cross
//!   the byte bound. Nothing is collected first and measured after.
//! - **Refuse, never truncate.** Past either bound the request is refused with
//!   [`Error::InvalidArgument`] on `query` ([`too_large`]); no partial body ever leaves.
//! - **The base** every caller gets is [`AnswerBound::DEFAULT`] ([`DEFAULT_MAX_ROWS`],
//!   [`DEFAULT_MAX_BYTES`]); **the ceiling** is [`AnswerBound::CEILING`] ([`CEILING_MAX_ROWS`],
//!   [`CEILING_MAX_BYTES`]), and root gets it. Both are a host's to lower ([`AnswerBudget`],
//!   set with [`DurableStore::with_answer_budget`](crate::DurableStore::with_answer_budget)).
//! - **A grant raises it** — this crate's half, where `ikigai-sparql` takes the bound from the
//!   space — monotone in grants for the reason the time budget is:
//!   `urn:cap:store:answer:<rows>` ([`cap_answer`]) and `urn:cap:store:answer:bytes:<bytes>`
//!   ([`cap_answer_bytes`]), each never above its ceiling. "Ask the host for more", in the
//!   refusal, means one of these.
//! - **A request can only lower it**, with `max_rows=` and `max_bytes=` ([`effective_answer`]),
//!   read with [`inline_bound`] as `budget=` is: present but not inline is refused, never
//!   ignored, because ignoring it would answer under the capability's bound where a host's
//!   door meant to stamp a smaller one.
//!
//! ⚠ **What it does not bound: memory oxigraph spends BEFORE the first row.** An `ORDER BY`,
//! `DISTINCT`, `GROUP BY` or the build side of a join materializes its input inside the
//! evaluator, where this crate cannot count it; that is bounded by time (above), not by this.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ikigai_core::{ArgRef, Capability, Error, Invocation, Result};
use oxigraph::sparql::CancellationToken;
use spargebra::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression, PropertyPathExpression,
};
use spargebra::{GraphUpdateOperation, Query, Update};
use std::io::Write;

/// The budget every caller gets unless the host says otherwise: **5 seconds**, the same as
/// `ikigai-sparql`'s.
///
/// The evidence, measured 2026-10-09 (release build) over a copy of gonk's live dataset —
/// 361,607 quads, the largest store in the ecosystem — on the RocksDB backing gonk runs: the
/// ledger's bulk reads (a 43 KB `VALUES` of all 902 items) take 44–232 ms, and reading the
/// whole 348,232-quad browse graph 1.4 s. Every query a caller-facing door issues is inside
/// that, so 5 s is 3.5 times the heaviest and over 20 times the ledger's, and ends an attack
/// in seconds instead of minutes.
///
/// ⚠ **Whole-dataset owner work is NOT inside it, and is not meant to be.** gonk's BACKUP
/// query — every quad, `ORDER BY ?g ?s ?p ?o`, 121 MB of JSON — takes **24.6 s** on that
/// RocksDB copy (0.44 s in memory). It runs under a scoped job capability, so it gets the
/// base unless the host grants more: a host running such a job grants it
/// [`cap_budget`] (or runs it as root, which gets the [`DEFAULT_CEILING`]).
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(5);

/// The trace note naming how long an evaluation waited before its own work began, in whole
/// milliseconds rounded up (ledger #4728): `wait=<ms>` on the invocation that asked for it.
/// See the module docs, "The wait an evaluation notes".
pub const WAIT_NOTE: &str = "wait";

/// The trace note naming how long an evaluation's own work ran, from the end of its
/// [`WAIT_NOTE`] until its caller heard, in whole milliseconds rounded up (ledger #5123):
/// `eval=<ms>` beside `wait=<ms>` on the invocation that asked for it, and only when its work
/// began. See the module docs, "The evaluation an evaluation notes".
pub const EVAL_NOTE: &str = "eval";

/// How long one evaluation that reached admission waited, and how long its own work ran:
/// what [`run`] hands back beside its result, for [`WAIT_NOTE`] and [`EVAL_NOTE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timed {
    /// From when the caller asked until its own work began (ledger #4728).
    pub(crate) waited: Duration,
    /// From the end of that wait until the caller heard, answered or refused; `None` when
    /// its work never began (ledger #5123).
    pub(crate) evaluated: Option<Duration>,
}

/// `waited` in whole milliseconds, rounded UP, as [`WAIT_NOTE`] carries it: any wait at all
/// notes at least 1, so only an evaluation that did not wait notes 0.
pub(crate) fn whole_ms_up(waited: Duration) -> u128 {
    waited.as_nanos().div_ceil(1_000_000)
}

/// The most any caller may get, and what root gets, unless the host says otherwise:
/// **120 seconds** — about five times gonk's whole-dataset backup on RocksDB today.
pub const DEFAULT_CEILING: Duration = Duration::from_secs(120);

/// The family of budget grants: `urn:cap:store:budget:<milliseconds>`. Not a requirement of
/// any endpoint — holding none is the ordinary case, and gets the base.
pub const CAP_BUDGET: &str = "urn:cap:store:budget:*";

/// The grant that lets an evaluation run up to `millis` milliseconds (clamped to the
/// store's ceiling).
///
/// ```
/// assert_eq!(ikigai_store::budget::cap_budget(30_000), "urn:cap:store:budget:30000");
/// ```
pub fn cap_budget(millis: u64) -> String {
    format!("{}{millis}", CAP_BUDGET.trim_end_matches('*'))
}

/// The grant that lets an evaluation use the slots a store RESERVES for its host (ledger
/// #1002): `urn:cap:store:reserve`. Root holds it; a host gives it to its own scoped jobs
/// (a backup, a scheduled read) so they always find room however many evaluations its
/// callers have left running. Not a requirement of any endpoint, and like [`CAP_BUDGET`] it
/// only RAISES: a holder that attenuates it away is an ordinary caller again, so no caller
/// gains anything by shedding it. See [`TimeBudget::with_reserve`].
pub const CAP_RESERVE: &str = "urn:cap:store:reserve";

/// How many of a store's slots only the host may use, unless the host says otherwise: **1**
/// (ledger #1002). See [`TimeBudget::with_reserve`].
pub const DEFAULT_RESERVE: usize = 1;

/// The grant that puts a caller in the store's AGENT LANE (ledger #5078):
/// `urn:cap:store:lane:name:agent`. A host gives it to the clients whose short reads should
/// not wait behind page reads (gonk's agents, design note `docs/design/working-reserve.md` in
/// ikigai-gonk), and sizes the lane with [`TimeBudget::with_lane`].
///
/// ★ **Matched EXACTLY**, as [`CAP_RESERVE`] is ([`Capability::allows`]): no wildcard
/// (`urn:cap:store:*`, `urn:cap:*`, `urn:cap:store:lane:*`) reaches it. Root is the host and
/// never needs it. It is not in the reserve family and grants no authority, only a PRIORITY
/// on slots: a holder may take a free lane slot before the pool, and is still bounded by its
/// own principal's [share](TimeBudget::with_caller_share). A holder of [`CAP_RESERVE`] too is
/// the host. Like [`CAP_RESERVE`] it only raises: attenuating it away makes an ordinary
/// caller again. A store older than 0.7.3 ignores it, which loses only the priority.
pub const CAP_LANE_AGENT: &str = "urn:cap:store:lane:name:agent";

/// The most operands one join may have after the planner flattens it: **32** — the same
/// number, walk and reasoning as `ikigai-sparql`'s.
///
/// A join's operands are its triple patterns (a sequence path `:a/:b/:c` is parsed into one
/// triple pattern per step) and every nested group, sub-`SELECT` and path pattern joined beside
/// them, counted as the planner will see them AFTER its normalization: a wrapper it can erase
/// (`GRAPH`, `FILTER`, `BIND`, an `OPTIONAL`'s or `MINUS`'s left side, …) is not one operand,
/// so its patterns count toward the enclosing join (ledger #1426, #1429; the rule is on
/// `Cost::join`); a `UNION` branch and an `OPTIONAL` or `MINUS` right side are joins of their
/// own. oxigraph's greedy join
/// reordering is about cubic in this number: measured (by the `ikigai-sparql` arc), 32
/// patterns plan in ~4 ms, 64 in ~70 ms, 100 in ~350 ms, 200 in 7 s, and 1,000 path steps in
/// 19 s. The largest join the ecosystem runs has 11 patterns (survey, 2026-10-09). 32 rather
/// than 64 because joins multiply under [`MAX_ALGEBRA_NODES`]: sixteen 63-pattern UNION
/// branches planned in 0.78 s, thirty-two 31-pattern ones in 0.1 s.
pub const MAX_JOIN_OPERANDS: usize = 32;

/// The most algebra nodes a query or update may have: **1024** — as `ikigai-sparql`'s.
///
/// A node is a triple pattern, a path operator, a graph-pattern operator (`OPTIONAL`, `UNION`,
/// `FILTER`, `BIND`, a group, …) or an expression operator (`||`, `=`, a function call, …).
/// Variables, IRIs and literals cost nothing, and neither do `VALUES` rows, `IN (…)` members
/// that are constants, `INSERT DATA`/`DELETE DATA` quads or template triples: those are flat
/// and cost the planner nothing measurable. What this bounds is the shapes the planner is
/// quadratic in: at 4,096 of each, an `OPTIONAL` chain planned in 5 s, an `?o = <x> || …`
/// chain in 3 s, a `BIND` list in 0.5 s. Inside both bounds the worst measured plan is
/// ~125 ms. The largest query the ecosystem runs has about 60 (the work ledger's listing).
pub const MAX_ALGEBRA_NODES: usize = 1024;

/// The budget that applies to one request: what its capability gets (`ceiling` here), or
/// the request's own `budget=` milliseconds when that is SMALLER. A request cannot raise its
/// budget above what its capability gets; a budget that is not a positive whole number of
/// milliseconds is refused, naming the argument. Identical to `ikigai-sparql`'s.
///
/// ```
/// use ikigai_store::budget::effective_budget;
/// use std::time::Duration;
///
/// let ceiling = Duration::from_secs(10);
/// assert_eq!(effective_budget(None, ceiling).unwrap(), ceiling);
/// assert_eq!(effective_budget(Some("250"), ceiling).unwrap(), Duration::from_millis(250));
/// // Asking for more than the ceiling gets the ceiling.
/// assert_eq!(effective_budget(Some("3600000"), ceiling).unwrap(), ceiling);
/// assert!(effective_budget(Some("0"), ceiling).is_err());
/// assert!(effective_budget(Some("1s"), ceiling).is_err());
/// ```
pub fn effective_budget(requested: Option<&str>, ceiling: Duration) -> Result<Duration> {
    let Some(text) = requested else {
        return Ok(ceiling);
    };
    match text.trim().parse::<u64>() {
        Ok(ms) if ms > 0 => Ok(ceiling.min(Duration::from_millis(ms))),
        _ => Err(Error::InvalidArgument {
            name: "budget".to_string(),
            detail: format!(
                "`{text}` is not a time budget: give a positive whole number of milliseconds. \
                 It can only lower the budget this space applies ({} ms), never raise it",
                ceiling.as_millis()
            ),
        }),
    }
}

/// How long a store's SPARQL evaluations may run, and how many may still be running after
/// their callers gave up. See the module docs.
///
/// Two budgets are equal when they allow the same: whether `max_overdue`, the reserve or the
/// caller share was left at its default or set to the same number is not compared (it
/// changes only a refusal's wording).
#[derive(Clone, Copy, Debug)]
pub struct TimeBudget {
    base: Duration,
    ceiling: Duration,
    max_overdue: OverdueCap,
    /// The host's reserve as the host set it, or `None` for [`DEFAULT_RESERVE`].
    reserve: Option<usize>,
    /// One caller's share as the host set it, or `None` for the default (half the pool).
    share: Option<usize>,
    /// The agent lane's slots as the host set them ([`TimeBudget::with_lane`]); 0 is no lane.
    lane: usize,
}

impl PartialEq for TimeBudget {
    fn eq(&self, other: &Self) -> bool {
        let (mine, theirs) = (self.limits(), other.limits());
        self.base == other.base
            && self.ceiling == other.ceiling
            && mine.cap.max == theirs.cap.max
            && mine.reserve == theirs.reserve
            && mine.share == theirs.share
            && self.lane == other.lane
    }
}

impl Eq for TimeBudget {}

impl Default for TimeBudget {
    /// [`DEFAULT_BUDGET`], [`DEFAULT_CEILING`], and [`default_max_overdue`].
    fn default() -> Self {
        TimeBudget {
            base: DEFAULT_BUDGET,
            ceiling: DEFAULT_CEILING,
            max_overdue: OverdueCap {
                max: default_max_overdue(),
                set_by_host: false,
            },
            reserve: None,
            share: None,
            lane: 0,
        }
    }
}

/// A quarter of this machine's available parallelism, and at least TWO: how many reads one
/// store evaluates at once, and so how many cores its runaway evaluations may hold (ledger
/// #1427; see the module docs).
///
/// ★ **At least 2 after 0.2.23** (ledger #1002), so that a store on a small machine (anything
/// under 12 cores) still has room for the host's [reserve](TimeBudget::with_reserve) beside
/// its callers: one slot for callers, one for the host. Through 0.2.23 it was at least 1, and
/// there one evaluation oxigraph cannot stop, still running after its caller was answered,
/// refused every other evaluation, the host's own included, until it ended. A host that wants
/// a different number sets it with [`TimeBudget::with_max_overdue`]; the refusal names the cap,
/// whether it is this default, and the machine's available parallelism (ledger #1500).
pub fn default_max_overdue() -> usize {
    available_parallelism().map_or(2, |n| (n / 4).max(2))
}

/// This machine's available parallelism, or `None` when it cannot be read.
fn available_parallelism() -> Option<usize> {
    std::thread::available_parallelism().ok().map(|n| n.get())
}

/// The cap on reads in flight and on updates running (and so on overdue evaluations of each),
/// and whether the host set it,
/// for the refusal at the cap to say where the number came from (ledger #1500).
#[derive(Clone, Copy, Debug)]
pub(crate) struct OverdueCap {
    max: usize,
    /// `false` while it is [`default_max_overdue`]'s, `true` once
    /// [`TimeBudget::with_max_overdue`] set it (even to the same number).
    set_by_host: bool,
}

impl OverdueCap {
    /// The sentence a refusal at this cap ends with: the cap, where it came from, this
    /// machine's available parallelism, and how a host raises it.
    #[cfg_attr(target_family = "wasm", allow(dead_code))] // nothing is refused on wasm
    fn origin(&self) -> String {
        self.origin_for(false)
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn origin_for(&self, consumer: bool) -> String {
        let max = self.max;
        let parallelism = match available_parallelism() {
            Some(n) => n.to_string(),
            None => "unknown".to_string(),
        };
        let raise = if consumer {
            "A host raises it with `TimeBudget::with_max_overdue` on the `EvaluationBudget` \
             the work ran through; each `EvaluationBudget::new` keeps a count of its own"
        } else {
            "A host raises it with `TimeBudget::with_max_overdue`, on the store \
                     (`DurableStore::with_time_budget`) or on the `EvaluationBudget` the \
                     evaluation ran through; each `EvaluationBudget::new` keeps a count of its \
                     own"
        };
        if self.set_by_host {
            format!(
                "The cap of {max} was set by the host (`TimeBudget::with_max_overdue`); this \
                 machine's available parallelism is {parallelism}. {raise}"
            )
        } else {
            format!(
                "The cap of {max} is the default: a quarter of this machine's available \
                 parallelism ({parallelism}), and at least 2 (`budget::default_max_overdue`). \
                 {raise}"
            )
        }
    }
}

/// What a store (or one [`EvaluationBudget`]) lets run at once, as the counts read it: the
/// store-wide cap, the slots in it only the host may use, and the most one caller may hold
/// (ledger #1002). Built by [`TimeBudget::limits`], which clamps the three against each other.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// The outer bound: reads in flight, all callers and the host together.
    cap: OverdueCap,
    /// Slots only the host ([`Caller::Host`]) may use: at most `cap.max - 1`.
    reserve: usize,
    reserve_set_by_host: bool,
    /// The most one caller may hold: at least 1, at most [`pool`](Self::pool).
    share: usize,
    share_set_by_host: bool,
    /// Slots taken from the pool for holders of [`CAP_LANE_AGENT`] ([`Caller::Lane`]): at
    /// most `cap.max - reserve - 1`, so the pool keeps one (ledger #5078). 0 is no lane.
    lane: usize,
}

impl Limits {
    /// A cap of `max` the host set, with no reserve and one caller allowed all of it: the
    /// limits as they were through 0.2.23, for a unit test of the cap alone.
    #[cfg(test)]
    pub(crate) fn only_the_cap(max: usize) -> Self {
        TimeBudget::default()
            .with_max_overdue(max)
            .with_reserve(0)
            .with_caller_share(max)
            .limits()
    }

    /// The slots every caller but the host shares: the cap less the reserve and the agent
    /// lane, at least 1. A lane holder may use these too, once the lane is full.
    fn pool(&self) -> usize {
        self.cap.max - self.reserve - self.lane
    }

    /// How the refusal at the pool says what the pool is: `the cap of 4 less 1 reserved for
    /// the host`, and with a lane `... and 2 for the agent lane`. Without one it is the
    /// sentence it was through 0.7.2.
    #[cfg_attr(target_family = "wasm", allow(dead_code))] // nothing is refused on wasm
    fn pool_from(&self) -> String {
        let (max, reserve, lane) = (self.cap.max, self.reserve, self.lane);
        if lane == 0 {
            format!("the cap of {max} less {reserve} reserved for the host")
        } else {
            format!(
                "the cap of {max} less {reserve} reserved for the host and {lane} for the \
                 agent lane"
            )
        }
    }

    /// The sentence a refusal at the shared pool or at one caller's share ends with: the
    /// share, the pool, the reserve, where each came from, and how a host changes them.
    #[cfg_attr(target_family = "wasm", allow(dead_code))] // nothing is refused on wasm
    fn shares(&self) -> String {
        self.shares_for(false)
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn shares_for(&self, consumer: bool) -> String {
        let (max, reserve, share, pool) = (self.cap.max, self.reserve, self.share, self.pool());
        let share_from = if self.share_set_by_host {
            "set by the host (`TimeBudget::with_caller_share`)".to_string()
        } else {
            format!("the default: half of the {pool} left to callers, and at least 1")
        };
        let reserve_from = if self.reserve_set_by_host {
            "set by the host (`TimeBudget::with_reserve`)".to_string()
        } else {
            format!("the default ({DEFAULT_RESERVE}, and at most the cap less 1)")
        };
        let owner = if consumer {
            "this evaluation budget's"
        } else {
            "this store's"
        };
        let lane = match self.lane {
            0 => String::new(),
            lane => format!(
                "{lane} more is the agent lane (`TimeBudget::with_lane`), used first by a \
                 capability holding `{CAP_LANE_AGENT}`, which still keeps to its own share. "
            ),
        };
        format!(
            "One caller is one principal, and every capability that names none (every \
             anonymous request among them) is ONE caller. One caller's share of {share} is \
             {share_from}; of {owner} cap of {max}, {reserve} is reserved for the host, \
             {reserve_from}, and is used only by root and by a capability holding \
             `{CAP_RESERVE}`. {lane}A host raises a caller's share with \
             `TimeBudget::with_caller_share` and gives its own jobs `{CAP_RESERVE}`. {}",
            self.cap.origin_for(consumer)
        )
    }
}

/// Who is asking for an evaluation, and the limits it is admitted under (ledger #1002).
#[derive(Clone, Debug)]
pub(crate) struct Admission {
    pub(crate) limits: Limits,
    pub(crate) caller: Caller,
}

/// Who an evaluation is counted against (ledger #1002).
///
/// ★ **Keyed by the capability's PRINCIPAL, and every capability that names none is ONE
/// caller.** Not by a fingerprint of its scopes, because a key the caller can vary is a key it
/// can rotate: any holder may [`attenuate`](Capability::attenuate) its own capability to a
/// subset, and a peer may carry any subset of its ceiling over a wire (`clamp` keeps it), so
/// `n` grants are `2^n` fingerprints and as many shares. Even one door's anonymous capability
/// varies: gonk's HTTP door computes a different scope set for a foreign page's navigation
/// than for its own, from headers a caller writes. A principal is minted by a door and
/// survives a clamp, so it cannot be varied; shedding it (attenuation may) only moves the
/// caller into the one principal-less share.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(target_family = "wasm", allow(dead_code))] // nothing is counted on wasm
pub(crate) enum Caller {
    /// Root, or a capability holding [`CAP_RESERVE`]: may use the reserve, and is bounded
    /// only by the store-wide cap.
    Host,
    /// One principal's share.
    Named(Arc<str>),
    /// The one share every capability without a principal counts against.
    Unnamed,
    /// A holder of [`CAP_LANE_AGENT`] (ledger #5078): may use a free slot of the agent lane
    /// before the pool, and is counted against the SAME share as its principal would be
    /// without it (`None` for the one principal-less share). The lane is a priority on slots,
    /// never an exemption from the share.
    Lane(Option<Arc<str>>),
}

impl Caller {
    /// Who `capability` is, for the counts.
    pub(crate) fn of(capability: &Capability) -> Caller {
        if capability.allows(CAP_RESERVE) {
            return Caller::Host;
        }
        let principal = capability.principal().map(Arc::from);
        // EXACT, as the reserve's: no wildcard reaches the lane (ledger #5078).
        if capability.allows(CAP_LANE_AGENT) {
            return Caller::Lane(principal);
        }
        match principal {
            Some(principal) => Caller::Named(principal),
            None => Caller::Unnamed,
        }
    }

    /// The key in [`Counts::callers`], or `None` for the host, which has no share.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn key(&self) -> Option<Option<Arc<str>>> {
        match self {
            Caller::Host => None,
            Caller::Named(principal) => Some(Some(Arc::clone(principal))),
            Caller::Unnamed => Some(None),
            Caller::Lane(principal) => Some(principal.clone()),
        }
    }

    /// How a refusal names this caller.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn describe(&self) -> String {
        match self {
            Caller::Host => "the host".to_string(),
            Caller::Named(principal) => format!("the principal <{principal}>"),
            Caller::Unnamed => "callers that name no principal (one caller together)".to_string(),
            Caller::Lane(Some(principal)) => format!("the principal <{principal}>"),
            Caller::Lane(None) => {
                "callers that name no principal (one caller together)".to_string()
            }
        }
    }
}

impl TimeBudget {
    /// A budget of `base` for every caller; the ceiling is [`DEFAULT_CEILING`] or `base`,
    /// whichever is larger.
    pub fn new(base: Duration) -> Self {
        TimeBudget {
            base,
            ceiling: base.max(DEFAULT_CEILING),
            ..TimeBudget::default()
        }
    }

    /// Set the ceiling: what root gets, and the most a budget grant can lift a caller to. A
    /// ceiling below the base lowers the base to it, so no caller ever gets more than this.
    pub fn with_ceiling(mut self, ceiling: Duration) -> Self {
        self.ceiling = ceiling;
        self.base = self.base.min(ceiling);
        self
    }

    /// How many reads may evaluate at once, and so how many may still be running after their
    /// callers gave up (at least 1); at that many overdue, new evaluations are refused at once.
    /// See the module docs for what that trades (ledger #1427). It is also how many updates
    /// may run at once, each holding a writer thread if its caller gives up and oxigraph cannot
    /// stop it; at that many, new updates are refused at once, the host's too (ledger #3271).
    /// The default is
    /// [`default_max_overdue`]; a refusal at the cap says which of the two it is (ledger #1500).
    pub fn with_max_overdue(mut self, n: usize) -> Self {
        self.max_overdue = OverdueCap {
            max: n.max(1),
            set_by_host: true,
        };
        self
    }

    /// What every caller gets.
    pub fn base(&self) -> Duration {
        self.base
    }

    /// What root gets, and the most anyone gets.
    pub fn ceiling(&self) -> Duration {
        self.ceiling
    }

    /// How many of the [`max_overdue`](Self::max_overdue) slots only the HOST may use: root,
    /// and a capability holding [`CAP_RESERVE`] (ledger #1002). Every other caller together
    /// may hold at most `max_overdue - n`, so however many evaluations they leave running, the
    /// host's own reads and its backup find room. The default is [`DEFAULT_RESERVE`].
    ///
    /// It is clamped to `max_overdue - 1`, so callers always keep at least one slot: on a
    /// store whose cap the host set to 1 there is no reserve at all, and one caller's runaway
    /// refuses everyone, as it did through 0.2.23.
    ///
    /// ```
    /// use ikigai_store::budget::TimeBudget;
    /// use std::time::Duration;
    ///
    /// let budget = TimeBudget::new(Duration::from_millis(500)).with_max_overdue(4);
    /// assert_eq!(budget.reserve(), 1);
    /// assert_eq!(budget.with_reserve(2).reserve(), 2);
    /// assert_eq!(budget.with_reserve(9).reserve(), 3, "callers keep one slot");
    /// assert_eq!(budget.with_max_overdue(1).reserve(), 0, "no room for a reserve");
    /// ```
    pub fn with_reserve(mut self, n: usize) -> Self {
        self.reserve = Some(n);
        self
    }

    /// The most evaluations ONE caller may have in flight, and so overdue (ledger #1002): at
    /// that many, its next read waits (within its budget) for one of its own to end, and
    /// while that many of its own are overdue it is refused at once, naming its share. Other
    /// callers are not held up by it. One caller is one principal
    /// ([`Capability::principal`]), and every capability that names none, every anonymous
    /// request among them, is ONE caller: see the module docs for why not a fingerprint.
    /// Root and a capability holding [`CAP_RESERVE`] have no share; the cap bounds them.
    ///
    /// The default is half of what the cap leaves after the [reserve](Self::with_reserve)
    /// and the [agent lane](Self::with_lane), and at least 1; a share the host sets is clamped
    /// to between 1 and that remainder, so it is always below the cap whenever there is a
    /// reserve. A lane holder keeps to the same share.
    ///
    /// ```
    /// use ikigai_store::budget::TimeBudget;
    /// use std::time::Duration;
    ///
    /// let budget = TimeBudget::new(Duration::from_millis(500)).with_max_overdue(8);
    /// assert_eq!(budget.caller_share(), 3, "half of the 7 the reserve of 1 leaves");
    /// assert_eq!(budget.with_caller_share(5).caller_share(), 5);
    /// assert_eq!(budget.with_caller_share(50).caller_share(), 7, "at most what callers share");
    /// assert_eq!(budget.with_caller_share(0).caller_share(), 1);
    /// ```
    pub fn with_caller_share(mut self, n: usize) -> Self {
        self.share = Some(n);
        self
    }

    /// How many of the pool's slots are the AGENT LANE (ledger #5078): slots a holder of
    /// [`CAP_LANE_AGENT`] takes first, which no other caller may take, so an agent's short
    /// read does not wait behind page reads that fill the pool. The pool every other caller
    /// shares becomes `max_overdue - reserve - n`.
    ///
    /// - A holder takes a free lane slot, and once the lane is full falls back to the pool.
    /// - A holder stays bounded by its OWN principal's [share](Self::with_caller_share); the
    ///   lane is a priority on slots, never an exemption from the share.
    /// - The host's [reserve](Self::with_reserve) is unchanged, and the host may use any slot.
    /// - 0, the default, is no lane: the pool, the shares and the refusals are 0.7.2's.
    ///
    /// ★ **Refused, naming `lane`, when it would leave the pool no slot**: the lane may be at
    /// most `max_overdue - reserve - 1`, whatever order the settings are made in. The lane
    /// is never shrunk to fit. The same [`Error::InvalidArgument`] naming `lane` comes:
    ///
    /// - from `with_lane` itself, against the cap and reserve this budget has when it is
    ///   called;
    /// - from [`validate`](Self::validate), against the final configuration, so a host
    ///   checks it at startup however the builder calls were ordered;
    /// - from every evaluation the store admits under it (through
    ///   [`DurableStore::with_time_budget`](crate::DurableStore::with_time_budget) or
    ///   [`EvaluationBudget::new`]), before any work runs, when a later
    ///   [`with_max_overdue`](Self::with_max_overdue) or [`with_reserve`](Self::with_reserve)
    ///   left the lane too big. Nothing is admitted under such a configuration.
    ///
    /// ```
    /// use ikigai_store::budget::TimeBudget;
    /// use std::time::Duration;
    ///
    /// let budget = TimeBudget::new(Duration::from_millis(500))
    ///     .with_max_overdue(6)
    ///     .with_reserve(1);
    /// assert_eq!(budget.lane(), 0, "no lane unless the host sets one");
    /// assert_eq!(budget.with_lane(2).unwrap().lane(), 2);
    /// assert_eq!(budget.with_lane(4).unwrap().lane(), 4, "the pool keeps one slot");
    /// let refused = budget.with_lane(5).unwrap_err().to_string();
    /// assert!(refused.contains("lane"), "{refused}");
    ///
    /// // A smaller cap set AFTER the lane does not shrink it: the configuration is refused.
    /// let late = budget.with_lane(2).unwrap().with_max_overdue(3);
    /// assert_eq!(late.lane(), 2);
    /// let refused = late.validate().unwrap_err().to_string();
    /// assert!(refused.contains("lane") && refused.contains("3 - 1 - 1 = 1"), "{refused}");
    /// ```
    pub fn with_lane(mut self, n: usize) -> Result<Self> {
        self.lane = n;
        self.validate()?;
        Ok(self)
    }

    /// The agent lane's slots as the host set them with [`with_lane`](Self::with_lane),
    /// never shrunk: a lane too big for the cap and reserve is refused, not clamped.
    pub fn lane(&self) -> usize {
        self.lane
    }

    /// Check this budget's final configuration: refused with [`Error::InvalidArgument`]
    /// naming `lane` when the [agent lane](Self::with_lane) leaves the callers' pool no slot
    /// (`lane > max_overdue - reserve - 1`), whatever order the settings were made in. The
    /// store makes the same check before it admits any evaluation under this budget; a host
    /// calls this at startup to fail there instead. Every other setting is clamped, never
    /// refused, so a budget with no lane always passes.
    ///
    /// ```
    /// use ikigai_store::budget::TimeBudget;
    /// use std::time::Duration;
    ///
    /// let budget = TimeBudget::new(Duration::from_millis(500)).with_max_overdue(6);
    /// assert!(budget.validate().is_ok());
    /// let lane = budget.with_lane(2).unwrap();
    /// assert!(lane.validate().is_ok());
    /// assert!(lane.with_reserve(4).validate().is_err(), "6 - 4 - 1 leaves room for 1");
    /// ```
    pub fn validate(&self) -> Result<()> {
        self.admission_limits().map(|_| ())
    }

    /// [`limits`](Self::limits) for admission: refused, naming `lane`, when the lane leaves
    /// the pool no slot, so no evaluation is ever admitted under a silently shrunk lane.
    pub(crate) fn admission_limits(&self) -> Result<Limits> {
        let (max, reserve, n) = (self.max_overdue.max, self.reserve(), self.lane);
        let most = max - reserve - 1;
        if n > most {
            return Err(Error::InvalidArgument {
                name: "lane".to_string(),
                detail: format!(
                    "an agent lane of {n} slots leaves the callers' pool none: the lane may be \
                     at most the cap less the host's reserve less 1, here {max} - {reserve} - 1 \
                     = {most}, so at least one slot is always left to callers without \
                     `{CAP_LANE_AGENT}`. Lower the lane (`TimeBudget::with_lane`), raise the \
                     cap (`TimeBudget::with_max_overdue`), or lower the reserve \
                     (`TimeBudget::with_reserve`)"
                ),
            });
        }
        Ok(self.limits())
    }

    /// The cap on reads in flight, and so on overdue evaluations.
    pub fn max_overdue(&self) -> usize {
        self.max_overdue.max
    }

    /// The slots only the host may use, as clamped. See [`with_reserve`](Self::with_reserve).
    pub fn reserve(&self) -> usize {
        self.limits().reserve
    }

    /// The most one caller may have in flight, as clamped. See
    /// [`with_caller_share`](Self::with_caller_share).
    pub fn caller_share(&self) -> usize {
        self.limits().share
    }

    /// The cap, reserve and share, clamped against each other, and whether the host set
    /// each, for the counts and the refusals at them. The lane is clamped here only so the
    /// arithmetic cannot underflow for [`reserve`](Self::reserve) and
    /// [`caller_share`](Self::caller_share); admission goes through
    /// [`admission_limits`](Self::admission_limits), which refuses such a lane instead.
    pub(crate) fn limits(&self) -> Limits {
        let cap = self.max_overdue;
        let reserve = self
            .reserve
            .unwrap_or(DEFAULT_RESERVE)
            .min(cap.max.saturating_sub(1));
        let lane = self.lane.min(cap.max - reserve - 1);
        let pool = cap.max - reserve - lane;
        let share = match self.share {
            Some(n) => n.clamp(1, pool),
            None => (pool / 2).max(1),
        };
        Limits {
            cap,
            reserve,
            reserve_set_by_host: self.reserve.is_some(),
            share,
            share_set_by_host: self.share.is_some(),
            lane,
        }
    }

    /// The budget a caller holding `capability` gets: the ceiling for root; otherwise the
    /// largest `urn:cap:store:budget:<ms>` grant it holds, never below the base and never
    /// above the ceiling.
    ///
    /// ```
    /// use ikigai_core::Capability;
    /// use ikigai_store::budget::{cap_budget, TimeBudget};
    /// use std::time::Duration;
    ///
    /// let budget = TimeBudget::new(Duration::from_millis(500)).with_ceiling(Duration::from_secs(60));
    /// let anonymous = Capability::scoped(["urn:cap:store:read"]);
    /// let signed_in = Capability::scoped(["urn:cap:store:read".to_string(), cap_budget(5_000)]);
    /// let greedy = Capability::scoped([cap_budget(3_600_000)]);
    /// assert_eq!(budget.for_capability(&anonymous), Duration::from_millis(500));
    /// assert_eq!(budget.for_capability(&signed_in), Duration::from_secs(5));
    /// assert_eq!(budget.for_capability(&greedy), Duration::from_secs(60));
    /// assert_eq!(budget.for_capability(&Capability::root()), Duration::from_secs(60));
    /// ```
    pub fn for_capability(&self, capability: &Capability) -> Duration {
        let Some(scopes) = capability.scopes() else {
            return self.ceiling;
        };
        let prefix = CAP_BUDGET.trim_end_matches('*');
        let granted = scopes
            .iter()
            .filter(|scope| capability.allows(scope))
            .filter_map(|scope| scope.strip_prefix(prefix)?.parse::<u64>().ok())
            .max()
            .map(Duration::from_millis)
            .unwrap_or_default();
        granted.max(self.base).min(self.ceiling)
    }
}

/// The time budget for SPARQL a CONSUMER evaluates itself, over a dataset of its own rather
/// than through this store's doors (ledger #1327).
///
/// A crate that builds its own oxigraph evaluation (intray's `rd match=`, which asks a
/// caller's ASK of every pending tuple's graph; any crate following [`crate::service`]) gets
/// the stack bound from [`crate::limits`] and nothing about time. The store's doors already run
/// every evaluation within a [`TimeBudget`]; this hands the same machinery out, so a consumer
/// gets the same three promises with no copy of it:
///
/// - **The caller is answered at the budget** with a typed [`Error::OverBudget`] naming it, never
///   later and never with a partial answer. `work` runs on a thread of its own, sized for
///   `text` as [`crate::limits::on_sparql_stack`] sizes one, so `run` REPLACES that call.
/// - **The evaluation is told to stop**: `work` gets the oxigraph [`CancellationToken`] to hand
///   `with_cancellation_token`, and a loop of the consumer's own (one evaluation per tuple)
///   checks `is_cancelled()` between steps.
/// - **What still cannot be stopped is counted and capped.** oxigraph checks the token only
///   where it touches the dataset, so a cross product over rows already in memory runs on past
///   it: measured here, an ASK of 8 unconstrained patterns over a 7-triple graph, cancelled
///   at 200 ms, returned 6.3 s later (debug build; `tests/match_time_budget.rs`). There is no
///   way to stop a Rust thread from outside it, so such an evaluation goes on holding a core
///   after its caller was answered. So at most [`TimeBudget::max_overdue`] run at once (a
///   `run` waits within its budget for one to end), and while that many are overdue, `run`
///   refuses at once with a transient [`Error::Unavailable`] rather than start another.
///
/// ★ **Make ONE per host (or per space) and clone it**: the clones share the overdue count,
/// which is what caps the cores. One made per request caps nothing.
///
/// ★ **And each [`EvaluationBudget::new`] counts on its own, under its own cap**, apart from
/// the store's doors and from every other consumer's budget (ledger #1500). So a consumer can
/// state its cap rather than inherit [`default_max_overdue`], which is 1 on any machine under
/// 8 cores: there, one evaluation oxigraph cannot stop refuses every other one through the
/// same budget until it ends. `EvaluationBudget::new(TimeBudget::new(base).with_max_overdue(n))`
/// lets `n` run at once, and so lets `n` cores be held by runaways; the refusal at the cap
/// names the cap, whether it is the default, and the machine's available parallelism.
///
/// The budget a request gets is chosen as the store's doors choose it: the
/// [`TimeBudget`]'s base, raised by a `urn:cap:store:budget:<ms>` grant ([`cap_budget`]) the
/// caller's capability holds, the ceiling for root, and lowered (never raised) by a
/// `requested` milliseconds, which a consumer reads from an argument of its own if it has one
/// ([`effective_budget`]); [`with_argument`](Self::with_argument) names that argument in a
/// timeout's advice, which otherwise names none (ledger #1383).
///
/// ```
/// use ikigai_core::{Capability, Error};
/// use ikigai_store::budget::{check_query, EvaluationBudget, TimeBudget};
/// use ikigai_store::service::{evaluator, refuse_service};
/// use oxigraph::io::RdfFormat;
/// use oxigraph::sparql::QueryResults;
/// use oxigraph::store::Store;
/// use std::time::Duration;
///
/// // Once, when the host builds the space; every request shares it.
/// let budget = EvaluationBudget::new(TimeBudget::new(Duration::from_millis(500)));
///
/// let template = "ASK { ?s <urn:p> \"v\" }".to_string();
/// let tuple = b"<urn:s> <urn:p> \"v\" .".to_vec();
/// let caller = Capability::scoped(["urn:cap:space:read"]);
/// let endpoint = |e: &dyn std::fmt::Display| Error::Endpoint(format!("match: {e}"));
/// let matched = budget.run(&template.clone(), &caller, None, move |token| {
///     // Everything that touches the text happens in here: the parse recurses too.
///     let query = spargebra::SparqlParser::new().parse_query(&template).map_err(|e| {
///         Error::InvalidArgument { name: "match".into(), detail: e.to_string() }
///     })?;
///     check_query(&query, "match")?;
///     refuse_service(&query, "match")?;
///     let store = Store::new().map_err(|e| endpoint(&e))?;
///     store.load_from_slice(RdfFormat::Turtle, &tuple[..]).map_err(|e| endpoint(&e))?;
///     match evaluator()
///         .with_cancellation_token(token.clone())
///         .for_query(query)
///         .on_store(&store)
///         .execute()
///         .map_err(|e| endpoint(&e))?
///     {
///         QueryResults::Boolean(b) => Ok(b),
///         _ => Ok(false),
///     }
/// })?;
/// assert!(matched);
/// assert_eq!(budget.overdue_evaluations(), 0);
/// # Ok::<_, Error>(())
/// ```
#[derive(Clone, Debug, Default)]
pub struct EvaluationBudget {
    budget: TimeBudget,
    evaluations: Arc<Evaluations>,
    /// The consumer's own argument that lowers the budget, for a timeout's advice; `None`
    /// leaves the advice out (ledger #1383).
    argument: Option<Arc<str>>,
    work: Option<Arc<WorkDescription>>,
}

#[derive(Clone, Debug)]
struct WorkDescription {
    singular: Arc<str>,
    #[cfg_attr(target_family = "wasm", allow(dead_code))] // no capacity refusals on wasm
    plural: Arc<str>,
    remedy: Arc<str>,
}

impl EvaluationBudget {
    /// Evaluations within `budget`. [`EvaluationBudget::default`] is [`TimeBudget::default`]:
    /// the store's own 5 s base and 120 s ceiling.
    pub fn new(budget: TimeBudget) -> Self {
        EvaluationBudget {
            budget,
            evaluations: Arc::default(),
            argument: None,
            work: None,
        }
    }

    /// Name the argument of the consumer's OWN that lowers the budget, for the advice in a
    /// timeout's sentence: `Some("match_budget")` tells the caller "a request's
    /// `match_budget=` can only lower it", and `None` (the default) leaves that clause out
    /// (ledger #1383).
    ///
    /// ★ **Name only an argument your caller can actually pass**, the one whose value you
    /// hand [`run`](Self::run) as `requested`. The store's own doors say `budget=` because
    /// they take it; a consumer that does not take one says nothing rather than send its
    /// caller looking for an argument that is refused. Clones keep the name, as they keep the
    /// overdue count.
    ///
    /// ```
    /// use ikigai_core::{Capability, Error};
    /// use ikigai_store::budget::{EvaluationBudget, TimeBudget};
    /// use std::time::Duration;
    ///
    /// let timeout = |budget: &EvaluationBudget| {
    ///     let (release, held) = std::sync::mpsc::channel::<()>();
    ///     let caller = Capability::scoped(["urn:cap:space:read"]);
    ///     // Work that waits to be released, so it can only time out.
    ///     let result = budget.run("ASK {}", &caller, None, move |_| {
    ///         let _ = held.recv();
    ///         Ok(())
    ///     });
    ///     let _ = release.send(());
    ///     match result {
    ///         Err(Error::OverBudget { detail }) => detail,
    ///         other => panic!("expected OverBudget, got {other:?}"),
    ///     }
    /// };
    ///
    /// // Room for both timeouts below to be overdue at once, so the second is not refused
    /// // while the first one's released worker is still ending: one caller makes both, so
    /// // its share is 2 as well (ledger #1002).
    /// let budget = EvaluationBudget::new(
    ///     TimeBudget::new(Duration::from_millis(50))
    ///         .with_max_overdue(4)
    ///         .with_caller_share(2),
    /// );
    /// // By default the sentence names no argument: this consumer takes none.
    /// let sentence = timeout(&budget);
    /// assert!(sentence.ends_with("The budget is set by the host."));
    /// assert!(sentence.starts_with("Narrow the query"));
    /// // A consumer that reads `requested` from its own `match_budget=` says so.
    /// let budget = budget.with_argument(Some("match_budget"));
    /// assert!(timeout(&budget)
    ///     .contains("The budget is set by the host, and a request's `match_budget=` can only lower it."));
    /// ```
    #[must_use]
    pub fn with_argument(mut self, argument: Option<&str>) -> Self {
        self.argument = argument.map(Arc::from);
        self
    }

    /// Name the work in timeout and capacity refusals instead of SPARQL queries and
    /// evaluations on a store. `singular` follows "this"; `plural` follows a count.
    /// `remedy` is an imperative phrase without final punctuation, followed by
    /// "or ask the host for a larger budget" in a timeout.
    ///
    /// For example, a validator can use
    /// `with_work("SHACL validation", "SHACL validations", "Validate a smaller data graph")`.
    /// The default keeps the store's SPARQL wording. Clones keep these descriptions and
    /// share the same evaluation counts, even if a clone changes its descriptions.
    /// This changes only refusal text, never the budget, cancellation, or capacity rules.
    #[must_use]
    pub fn with_work(mut self, singular: &str, plural: &str, remedy: &str) -> Self {
        self.work = Some(Arc::new(WorkDescription {
            singular: singular.into(),
            plural: plural.into(),
            remedy: remedy.into(),
        }));
        self
    }

    /// The time budget these evaluations run under.
    pub fn time_budget(&self) -> TimeBudget {
        self.budget
    }

    /// How many evaluations run through this (or a clone of it) are still running after their
    /// callers were answered with a timeout, right now. See [`EvaluationBudget`].
    pub fn overdue_evaluations(&self) -> usize {
        self.evaluations.overdue()
    }

    /// Run `work`, the evaluation of the SPARQL `text`, for a caller holding `capability`,
    /// within the budget that capability gets, or `requested` milliseconds when that is
    /// smaller (a `requested` that is not a positive whole number is refused on `budget`).
    ///
    /// `text` sizes the thread's stack and nothing else: parse it inside `work`. `work` must
    /// own what it uses (`'static`), because its thread may outlive this call.
    ///
    /// Refused with [`Error::OverBudget`] naming the budget when it runs past it, and with
    /// [`Error::Unavailable`] at once while [`TimeBudget::max_overdue`] are overdue, or when
    /// that many are running and none ends within the budget. On wasm there are no threads and
    /// `work` runs inline, unbounded in time. Refused with [`Error::InvalidArgument`] naming
    /// `lane`, before `work` runs, when the budget's [agent lane](TimeBudget::with_lane) leaves
    /// the pool no slot ([`TimeBudget::validate`]).
    pub fn run<T, F>(
        &self,
        text: &str,
        capability: &Capability,
        requested: Option<&str>,
        work: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&CancellationToken) -> Result<T> + Send + 'static,
    {
        // A lane a later cap or reserve left too big is refused, never shrunk (ledger #5078).
        let limits = self.budget.admission_limits()?;
        let budget = effective_budget(requested, self.budget.for_capability(capability))?;
        let deadline = Deadline {
            token: CancellationToken::new(),
            state: Arc::new(Mutex::new(State::Running)),
            budget,
            write: false,
            writing: Arc::default(),
            argument: self.argument.clone(),
            work: self.work.clone(),
            #[cfg(not(target_family = "wasm"))]
            started: std::time::Instant::now(),
            #[cfg(not(target_family = "wasm"))]
            locked: Arc::default(),
            #[cfg(not(target_family = "wasm"))]
            began: Arc::default(),
        };
        on_its_own_thread(
            text,
            &self.evaluations,
            limits,
            Caller::of(capability),
            None,
            deadline,
            move |deadline| work(&deadline.token),
        )
        .0
    }
}

/// Where one evaluation stands, shared by its worker and the caller waiting for it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    /// The worker reached its commit point (or ended) while the caller was still waiting:
    /// the caller takes its answer, whatever the clock says now.
    Settled,
    /// The caller gave up: the worker's answer is discarded and it must not commit.
    Abandoned,
}

/// What an evaluation is given: the token to hand oxigraph, and the commit point.
pub(crate) struct Deadline {
    token: CancellationToken,
    state: Arc<Mutex<State>>,
    budget: Duration,
    /// Whether this evaluation is an update, for the refusal's wording.
    write: bool,
    /// Whether an update holds the store's write lock (ledger #4504): set by
    /// [`WriteLock::lock_for`]. An update refused before it holds it was still waiting for the
    /// writes ahead of it, which is a wait ([`Error::Timeout`], worth repeating); one refused
    /// while holding it ran its own evaluation past the budget ([`Error::OverBudget`]). Unused
    /// for a read, which waits for nothing but its slot and is refused as `OverBudget`.
    writing: Arc<std::sync::atomic::AtomicBool>,
    /// The argument the refusal tells its caller lowers the budget, if the caller has one
    /// (ledger #1383): `budget` at this store's doors, the consumer's own name (or none)
    /// through an [`EvaluationBudget`].
    argument: Option<Arc<str>>,
    work: Option<Arc<WorkDescription>>,
    /// When the caller asked: the start of the wait this evaluation notes (ledger #4728).
    #[cfg(not(target_family = "wasm"))]
    started: std::time::Instant,
    /// How long an update waited for [`WriteLock::lock_for`], measured on the writer thread
    /// when it took the lock, and carried back with the job to the caller that notes it.
    #[cfg(not(target_family = "wasm"))]
    locked: Arc<std::sync::OnceLock<Duration>>,
    /// When its work began on its worker (a read's thread, an update's job on the writer
    /// thread), as an offset from `started`: where a read's [`EVAL_NOTE`] starts, and an
    /// update's when its work never takes the write lock (ledger #5123).
    #[cfg(not(target_family = "wasm"))]
    began: Arc<std::sync::OnceLock<Duration>>,
}

impl Deadline {
    /// A deadline nobody gives up on, for a unit test that calls an evaluation step directly.
    #[cfg(test)]
    pub(crate) fn never() -> Deadline {
        Deadline {
            token: CancellationToken::new(),
            state: Arc::new(Mutex::new(State::Running)),
            budget: Duration::from_secs(3600),
            write: true,
            writing: Arc::default(),
            argument: Some(DOOR_ARGUMENT.into()),
            work: None,
            #[cfg(not(target_family = "wasm"))]
            started: std::time::Instant::now(),
            #[cfg(not(target_family = "wasm"))]
            locked: Arc::default(),
            #[cfg(not(target_family = "wasm"))]
            began: Arc::default(),
        }
    }

    /// Where this evaluation stands, for the class and wording of its refusal.
    fn phase(&self) -> Phase {
        phase(self.write, &self.writing)
    }

    /// The token, for `SparqlEvaluator::with_cancellation_token` and for a serializer to
    /// check between rows.
    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Refuse if the caller has given up: for a loop this crate owns (a serializer) to call
    /// between rows.
    pub(crate) fn check(&self) -> Result<()> {
        if self.token.is_cancelled() {
            return Err(timeout(
                self.budget,
                self.phase(),
                self.argument.as_deref(),
                self.work.as_deref(),
            ));
        }
        Ok(())
    }

    /// Run `commit` only if the caller is still waiting, and hold the caller off while it
    /// runs. An update's transaction commits through this, so a write lands exactly when its
    /// caller is told it did.
    pub(crate) fn settle<R>(&self, commit: impl FnOnce() -> Result<R>) -> Result<R> {
        let mut state = lock(&self.state);
        if *state == State::Abandoned {
            return Err(timeout(
                self.budget,
                self.phase(),
                self.argument.as_deref(),
                self.work.as_deref(),
            ));
        }
        *state = State::Settled;
        commit()
    }
}

/// A store's write lock, which a write refused at its budget gives up (ledger #3271).
///
/// ★ **Why a plain mutex was not enough.** Oxigraph cannot stop every evaluation at its
/// cancellation token (section 3), so an update refused at its budget may run on for as long
/// as its evaluation takes, and it held the lock all that time: at 1B quads a scoped write
/// queued behind refused broad ones waited out its own 120 s and was refused too. An update
/// whose caller gave up can never commit (its commit goes through [`Deadline::settle`], which
/// refuses once the state is `Abandoned`, and that state is final), so the lock it holds
/// orders nothing any more: the next writer takes it over. The refused update's own guard,
/// when it finally drops, releases nothing it no longer holds.
#[derive(Default)]
pub(crate) struct WriteLock {
    holding: Mutex<Holding>,
    freed: std::sync::Condvar,
}

#[derive(Default)]
struct Holding {
    /// Bumped on every take, so a guard releases only the hold it took.
    generation: u64,
    /// `None` when free; `Some(None)` held by a write with no deadline (a load, a host's
    /// write); `Some(Some(state))` held by an update with one.
    holder: Option<Option<Arc<Mutex<State>>>>,
}

/// One hold of a [`WriteLock`], released when dropped unless another writer took it over.
pub(crate) struct WriteGuard<'a> {
    lock: &'a WriteLock,
    generation: u64,
}

impl WriteLock {
    /// Take the lock for a write with no deadline: it is never given up.
    pub(crate) fn lock(&self) -> WriteGuard<'_> {
        self.take(None)
    }

    /// Take the lock for an update under `deadline`: another writer takes it over once the
    /// update's caller has given up on it.
    pub(crate) fn lock_for(&self, deadline: &Deadline) -> WriteGuard<'_> {
        let guard = self.take(Some(Arc::clone(&deadline.state)));
        // The update's wait ends here, on the writer thread (ledger #4728). Only the first
        // take counts, should an update ever lock twice.
        #[cfg(not(target_family = "wasm"))]
        let _ = deadline.locked.set(deadline.started.elapsed());
        // From here what runs is the update's own evaluation (ledger #4504).
        deadline
            .writing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        guard
    }

    fn take(&self, holder: Option<Arc<Mutex<State>>>) -> WriteGuard<'_> {
        let mut holding = self.holding.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let free = match &holding.holder {
                None => true,
                Some(None) => false,
                Some(Some(state)) => *lock(state) == State::Abandoned,
            };
            if free {
                holding.generation += 1;
                holding.holder = Some(holder);
                return WriteGuard {
                    lock: self,
                    generation: holding.generation,
                };
            }
            // A holder's caller gives up on its own thread, which knows nothing of this lock,
            // so a waiter looks again now and then as well as when the lock is freed.
            holding = self
                .freed
                .wait_timeout(holding, std::time::Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        let mut holding = self.lock.holding.lock().unwrap_or_else(|e| e.into_inner());
        if holding.generation == self.generation {
            holding.holder = None;
            self.lock.freed.notify_one();
        }
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    // A panic in `commit` poisons this; the state it guards is a plain enum that is valid
    // either way, so poisoning carries no meaning here.
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// The argument this store's own doors read a request's lower bound from (`budget=`).
const DOOR_ARGUMENT: &str = "budget";

/// Where an evaluation stood when its budget ran out, which decides its refusal's class.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// A read, evaluating.
    Reading,
    /// An update still waiting for the writes ahead of it: in the writer's queue, or for the
    /// write lock. It has not started its own work.
    Waiting,
    /// An update holding the write lock, evaluating.
    Writing,
}

fn phase(write: bool, writing: &std::sync::atomic::AtomicBool) -> Phase {
    match (write, writing.load(std::sync::atomic::Ordering::SeqCst)) {
        (false, _) => Phase::Reading,
        (true, false) => Phase::Waiting,
        (true, true) => Phase::Writing,
    }
}

/// The words every refusal of an evaluation past its time budget carries, so a door that
/// rewords one for what it scanned can tell it from a size bound's `OverBudget`.
const RAN_PAST: &str = "ran past its time budget of";

/// Whether `error` is this module's refusal of an evaluation that ran past its time budget
/// (an [`Error::OverBudget`] built by [`timeout`]), and not some other bound's.
pub(crate) fn is_past_time_budget(error: &Error) -> bool {
    matches!(error, Error::OverBudget { detail } if detail.contains(RAN_PAST))
}

/// The refusal of an evaluation at its time budget (ledger #4504).
///
/// ★ **`OverBudget`, not `Timeout`, for the work itself.** A read or an update whose own
/// evaluation ran past the budget costs the same and fails the same when sent again under the
/// same budget, so it is [`Error::OverBudget`], which nothing in a retry chain repeats and no
/// circuit breaker counts against the store. An update refused while still WAITING for the
/// writes ahead of it (in the writer's queue, or for the write lock) did none of its own
/// work: what ran out was a wait on something else, which may clear, so it stays
/// [`Error::Timeout`], with words that say it waited.
fn timeout(
    budget: Duration,
    phase: Phase,
    argument: Option<&str>,
    work: Option<&WorkDescription>,
) -> Error {
    // At the doors `argument` is `budget`. Through an `EvaluationBudget` it names the consumer's
    // own argument, or none: a caller cannot pass an argument its door does not take
    // (ledger #1383).
    let lower = match argument {
        Some(arg) => format!(", and a request's `{arg}=` can only lower it"),
        None => String::new(),
    };
    let subject = match work {
        Some(work) => format!("This {}", work.singular),
        None if phase == Phase::Reading => "This SPARQL query".into(),
        None => "This SPARQL update".into(),
    };
    let ms = budget.as_millis();
    if phase == Phase::Waiting {
        return Error::Timeout(format!(
            "Send it again once the writes ahead of it have finished, or ask the host for a \
             larger budget. {subject} waited for the store's writer past its time budget of \
             {ms} ms and never started. Nothing was written. The budget is set by the \
             host{lower}."
        ));
    }
    let remedy = work.map_or(
        "Narrow the query — fewer joins, a bound subject, a LIMIT —",
        |work| work.remedy.as_ref(),
    );
    Error::OverBudget {
        detail: format!(
            "{remedy} or ask the host for a larger budget. {subject} {RAN_PAST} {ms} ms and \
             was stopped.{} The budget is set by the host{lower}.",
            if phase == Phase::Writing {
                " Nothing was written."
            } else {
                ""
            },
        ),
    }
}

/// Run one evaluation of `text` within `budget`, on a thread sized for it: a read on a
/// thread of its own, an update on `writer`'s thread when one is given (ledger #1127 — see
/// [`Writer`]).
///
/// `evaluations` is the store's count of reads in flight and of evaluations still running
/// after their callers gave up: a read takes one of `max_overdue` slots before it starts
/// (waiting within its budget for one), and while `max_overdue` are overdue this refuses
/// before starting anything. See [`Evaluations`] and the module docs.
///
/// A timeout's advice names the doors' `budget=`; [`EvaluationBudget::run`] names its own.
///
/// Handed back with the result, `Ok` or `Err`: how long the evaluation waited before its own
/// work began and how long that work ran until its caller heard ([`Timed`]), `None` when it
/// never reached admission (on wasm, where there is none). See the module docs, "The wait an
/// evaluation notes" and "The evaluation an evaluation notes".
pub(crate) fn run<T, F>(
    text: &str,
    write: bool,
    budget: Duration,
    evaluations: &Arc<Evaluations>,
    admission: Admission,
    writer: Option<&Writer>,
    work: F,
) -> (Result<T>, Option<Timed>)
where
    T: Send + 'static,
    F: FnOnce(&Deadline) -> Result<T> + Send + 'static,
{
    let deadline = Deadline {
        token: CancellationToken::new(),
        state: Arc::new(Mutex::new(State::Running)),
        budget,
        write,
        writing: Arc::default(),
        argument: Some(DOOR_ARGUMENT.into()),
        work: None,
        #[cfg(not(target_family = "wasm"))]
        started: std::time::Instant::now(),
        #[cfg(not(target_family = "wasm"))]
        locked: Arc::default(),
        #[cfg(not(target_family = "wasm"))]
        began: Arc::default(),
    };
    let Admission { limits, caller } = admission;
    on_its_own_thread(text, evaluations, limits, caller, writer, deadline, work)
}

/// The one long-lived thread a store's UPDATES and LOADS run on (ledger #1127, #1209).
///
/// ★ **Why a write may not run on a thread spawned for it.** RocksDB draws the height of
/// every memtable skiplist node from a THREAD-LOCAL generator seeded from a hash of the
/// thread's id (`Random::GetTLSInstance`). A thread spawned after the previous one exited
/// usually gets the same id back — the C library reuses its memory — so a store that commits
/// each write on a fresh thread draws the same few heights for every transaction, and the
/// memtable's skiplists stop growing upper levels. Every lookup then walks a long top level:
/// measured on gonk's 750-append fill (debug, oxigraph 0.5.11), a read right after the writes
/// took 2.3x to 20x what it took on a fresh copy of the same data, depending on which seed the
/// run reused, until the memtable flushed. Committing every write on ONE thread lets its
/// generator advance across transactions, and the same replay measured 1.0x
/// (`tests/post_bulk_read.rs` has the measurement and the bound).
///
/// - **Writes were already one at a time** — every write door takes the store's write lock
///   — so running them on one thread serializes nothing that ran in parallel before; a write
///   waits in this queue where it used to wait on that lock.
/// - **Reads stay on threads of their own.** A read inserts nothing into a memtable, and
///   reads do run in parallel.
/// - **The stack grows, never shrinks.** The thread is started with a stack that fits the
///   first update ([`crate::limits::sparql_stack_size`], rounded up to a power of two); an
///   update that needs more replaces it with a larger one, and the old thread finishes what
///   was queued on it and exits. A stack is reserved address space and only touched as deep
///   as an update recurses, but what was touched stays resident for the thread's life.
/// - **A write whose caller gave up while it waited is not run**, and leaves the overdue
///   count when it is skipped.
/// - **One per store**, shared by every clone of it, and gone with the last clone: dropping
///   the store drops the queue's sender and the thread exits once it is empty. It never holds
///   the dataset itself, so a store can be reopened at the same path as soon as it is dropped.
/// - On wasm there are no threads, and an update runs inline like everything else.
///
/// - **A refused write may leave its thread behind, and only so many may** (ledger #3271). A
///   write oxigraph cannot stop keeps its thread after its caller gave up, and another takes
///   the queue ([`replace`](Writer::replace)). Each running update takes one of the
///   [`max_overdue`](TimeBudget::max_overdue) places as it starts, every caller's, the host's
///   too ([`Evaluations::start_write`]), so at most that many threads are held this way, beside
///   the one taking the queue.
///
/// - **A job may not queue another on the thread it runs on.** It would wait for a job queued
///   behind itself (a host's write forever, an update until its budget ran out), so
///   [`submit`](Writer::submit) refuses at once instead.
///
/// ⚠ It covers the writes THIS crate performs (`urn:iki:store:load` since 0.2.15, ledger
/// #1209), and the host's own writes when it makes them through
/// [`SharedWriter`](crate::SharedWriter) (ledger #1207), which runs them here, or on a
/// writer the handle owns for [`SharedWriter::over`](crate::SharedWriter::over) on a store the
/// host opened itself, one per handle however many `over` writers it has (ledger #1324; on a
/// handle a shared constructor gave out, `over` runs them here too, ledger #1276). A host
/// that writes through the raw handle (`open_shared`) or commits inside
/// [`crate::limits::on_sparql_stack`], which spawns a thread per call, on a fresh thread per
/// write meets the same degeneration, and the fix is the same: write from a thread that lives.
#[derive(Default)]
pub(crate) struct Writer {
    #[cfg(not(target_family = "wasm"))]
    thread: Mutex<Option<WriterThread>>,
}

#[cfg(not(target_family = "wasm"))]
struct WriterThread {
    jobs: std::sync::mpsc::Sender<Job>,
    /// The queue's receiving end, shared by a thread and the one that replaces it when it is
    /// stuck on a refused write (ledger #3271), so what was queued behind that write moves.
    queue: Arc<Mutex<std::sync::mpsc::Receiver<Job>>>,
    /// Set on a thread that was replaced: it exits after the job it is running.
    retired: Arc<std::sync::atomic::AtomicBool>,
    stack: usize,
    /// The thread's id: a job running on it that queues another here is refused.
    id: std::thread::ThreadId,
}

#[cfg(not(target_family = "wasm"))]
type Job = Box<dyn FnOnce() + Send + 'static>;

#[cfg(not(target_family = "wasm"))]
impl Writer {
    /// Queue `job` on the writer thread, first starting one — or a larger one, when the
    /// current stack is smaller than `stack` — if need be.
    fn submit(&self, stack: usize, job: Job) -> Result<()> {
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        let job = match slot.as_ref() {
            // From a job already running on this thread, the new one would wait behind the
            // job that waits for it. (When the stack does not fit, the job goes to a NEW
            // thread below, and nothing waits on itself.)
            Some(current)
                if current.stack >= stack && current.id == std::thread::current().id() =>
            {
                return Err(Error::Endpoint(
                    "a write on this store was asked for from inside another write on its \
                     writer thread, and would wait for itself: finish the first write, then make \
                     the second"
                        .into(),
                ));
            }
            Some(current) if current.stack >= stack => match current.jobs.send(job) {
                Ok(()) => return Ok(()),
                // The thread is gone, which nothing here does on purpose (a job catches its own
                // panic): start another rather than lose the write.
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            _ => job,
        };
        let size = stack
            .checked_next_power_of_two()
            .unwrap_or(stack)
            .min(crate::limits::sparql_stack_size_for_len(
                crate::limits::MAX_SPARQL_BYTES,
            ))
            .max(stack);
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        let queue = Arc::new(Mutex::new(queue));
        let (id, retired) = start_writer_thread(size, &queue)?;
        jobs.send(job)
            .map_err(|_| Error::Endpoint("internal: a new store writer thread ended".into()))?;
        *slot = Some(WriterThread {
            jobs,
            queue,
            retired,
            stack: size,
            id,
        });
        Ok(())
    }

    /// Give the writer's queue to a new thread when the current one is running a write whose
    /// caller gave up (ledger #3271): oxigraph may not stop it for as long as its evaluation
    /// takes, and every write queued behind it would wait that long. The stuck thread finishes
    /// that write, which cannot commit, and exits. A write's thread changes only here and when
    /// the stack grows, so commits still come from one thread at a time (ledger #1127).
    ///
    /// `running` names the thread while the write runs, and the job empties it, under this same
    /// lock, as the evaluation ends. ★ Held throughout, so there are two orders and no third:
    /// the write ended first and there is nothing to replace, or it cannot end until the thread
    /// is marked retired, and so it can never reach the queue again and take a job beside its
    /// replacement.
    fn replace(&self, running: &Mutex<Option<std::thread::ThreadId>>) {
        let running = running.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stuck) = *running else { return };
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        let Some(current) = slot.as_mut() else { return };
        if current.id != stuck {
            return;
        }
        // If no thread can be started the queue stays with the stuck one, as before.
        if let Ok((id, retired)) = start_writer_thread(current.stack, &current.queue) {
            current
                .retired
                .store(true, std::sync::atomic::Ordering::SeqCst);
            current.id = id;
            current.retired = retired;
        }
    }

    /// Run `work` on the writer thread and wait for its answer, with no deadline: the door
    /// for a host's own writes ([`SharedWriter`](crate::SharedWriter), ledger #1207). A panic
    /// in `work` is caught there, so the thread lives on, and resumed here.
    pub(crate) fn call<T: Send + 'static>(
        &self,
        stack: usize,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let (answer, answered) = std::sync::mpsc::sync_channel(1);
        self.submit(
            stack,
            Box::new(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
                // The caller waits for this; it can only be gone if it panicked itself.
                let _ = answer.send(outcome);
            }),
        )?;
        match answered.recv() {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => Err(Error::Endpoint(
                "internal: the store's writer thread ended without answering".into(),
            )),
        }
    }

    /// The writer thread's stack, or `None` before the first write. For tests.
    #[cfg(test)]
    fn stack(&self) -> Option<usize> {
        let slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().map(|current| current.stack)
    }
}

/// Start a writer thread of `size` taking jobs from `queue`, until the queue closes (the
/// store is gone) or the thread is retired (replaced while stuck, [`Writer::replace`]).
#[cfg(not(target_family = "wasm"))]
fn start_writer_thread(
    size: usize,
    queue: &Arc<Mutex<std::sync::mpsc::Receiver<Job>>>,
) -> Result<(std::thread::ThreadId, Arc<std::sync::atomic::AtomicBool>)> {
    let retired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (queue, done) = (Arc::clone(queue), Arc::clone(&retired));
    let started = std::thread::Builder::new()
        .name(WRITER_THREAD_NAME.to_string())
        .stack_size(size)
        .spawn(move || loop {
            // The receiver is locked only while waiting, never while a job runs, so a thread
            // stuck in a job leaves the queue to the one that replaced it.
            let job = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
            let Ok(job) = job else { return };
            job();
            if done.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
        })
        .map_err(|e| {
            Error::Unavailable(format!(
                "could not start a {} MiB thread to run this store's writes on: {e}",
                size >> 20
            ))
        })?;
    Ok((started.thread().id(), retired))
}

/// The name of a store's writer thread, which a host can see in a profile or a panic message.
#[cfg(not(target_family = "wasm"))]
pub(crate) const WRITER_THREAD_NAME: &str = "ikigai-store-writer";

/// On wasm there are no threads: a host's write runs inline.
#[cfg(target_family = "wasm")]
impl Writer {
    pub(crate) fn call<T>(&self, stack: usize, work: impl FnOnce() -> T) -> Result<T> {
        let _ = stack;
        Ok(work())
    }
}

/// On wasm there are no threads: the work runs inline, and so is unbounded in time. The
/// README says so.
#[cfg(target_family = "wasm")]
fn on_its_own_thread<T, F>(
    text: &str,
    evaluations: &Arc<Evaluations>,
    limits: Limits,
    caller: Caller,
    writer: Option<&Writer>,
    deadline: Deadline,
    work: F,
) -> (Result<T>, Option<Timed>)
where
    F: FnOnce(&Deadline) -> Result<T>,
{
    let _ = (text, evaluations, limits, caller, writer);
    // No admission on wasm, so no wait to note.
    (work(&deadline), None)
}

#[cfg(not(target_family = "wasm"))]
fn on_its_own_thread<T, F>(
    text: &str,
    evaluations: &Arc<Evaluations>,
    limits: Limits,
    caller: Caller,
    writer: Option<&Writer>,
    mut deadline: Deadline,
    work: F,
) -> (Result<T>, Option<Timed>)
where
    T: Send + 'static,
    F: FnOnce(&Deadline) -> Result<T> + Send + 'static,
{
    let budget = deadline.budget;
    deadline.started = std::time::Instant::now();
    let started = deadline.started;
    // ★ A read reserves its slot BEFORE it starts (ledger #1427); see `Evaluations`. An update
    // takes no read slot; it is refused here while the cap is filled by overdue work, and takes
    // its place among the running updates when its job starts (`Evaluations::start_write`).
    if writer.is_none() {
        let waited = match evaluations.reserve(&limits, &caller, budget, deadline.work.as_deref()) {
            Ok(false) => Duration::ZERO,
            Ok(true) => started.elapsed(),
            Err((refusal, waited)) => {
                return (
                    Err(refusal),
                    Some(Timed {
                        waited,
                        evaluated: None,
                    }),
                )
            }
        };
        let began = Arc::clone(&deadline.began);
        let result = admitted(
            text,
            evaluations,
            limits,
            caller,
            writer,
            deadline,
            work,
            true,
        );
        // ★ A read's evaluation runs from when its work began on its thread until its caller
        // heard: answered, refused by its work, or refused at its budget (ledger #5123). One
        // whose work never began (its thread could not start) evaluated nothing.
        let evaluated = began.get().map(|at| started.elapsed().saturating_sub(*at));
        return (result, Some(Timed { waited, evaluated }));
    }
    if let Err(refusal) = evaluations.refuse_at_the_cap(&limits, &caller, deadline.work.as_deref())
    {
        return (
            Err(refusal),
            Some(Timed {
                waited: Duration::ZERO,
                evaluated: None,
            }),
        );
    }
    let locked = Arc::clone(&deadline.locked);
    let began = Arc::clone(&deadline.began);
    let result = admitted(
        text,
        evaluations,
        limits,
        caller,
        writer,
        deadline,
        work,
        false,
    );
    let answered = started.elapsed();
    // ★ An update's wait runs until it took the write lock (ledger #4728). One refused while
    // still queued waited its whole budget; one that never took the lock (its work did not ask
    // for it) waited until its job began; one refused on the writer thread before its job
    // began, until the caller heard. ★ Its evaluation runs from the end of that wait until its
    // caller heard (ledger #5123); one refused while still queued, or before its job began,
    // evaluated nothing.
    let timed = match &result {
        Err(Error::Timeout(_)) => Timed {
            waited: budget,
            evaluated: None,
        },
        _ => match locked.get().or(began.get()).copied() {
            Some(at) => Timed {
                waited: at,
                evaluated: Some(answered.saturating_sub(at)),
            },
            None => Timed {
                waited: answered,
                evaluated: None,
            },
        },
    };
    (result, Some(timed))
}

/// The rest of [`on_its_own_thread`], once admitted: a read holding its slot (`slot`), or an
/// update not refused at the cap.
#[cfg(not(target_family = "wasm"))]
#[allow(clippy::too_many_arguments)]
fn admitted<T, F>(
    text: &str,
    evaluations: &Arc<Evaluations>,
    limits: Limits,
    caller: Caller,
    writer: Option<&Writer>,
    deadline: Deadline,
    work: F,
    slot: bool,
) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Deadline) -> Result<T> + Send + 'static,
{
    use std::sync::mpsc::RecvTimeoutError;

    let (budget, write, started) = (deadline.budget, deadline.write, deadline.started);
    // What is left of the caller's budget after waiting for a slot: the wait counts, as an
    // update's wait in the writer's queue counts.
    let remaining = budget.saturating_sub(started.elapsed());
    let argument = deadline.argument.clone();
    let description = deadline.work.clone();
    let writing = Arc::clone(&deadline.writing);
    let stack = crate::limits::sparql_stack_size(text);
    let (tx, rx) = std::sync::mpsc::channel();
    let state = Arc::clone(&deadline.state);
    let token = deadline.token.clone();
    // Released when the worker ends, however it ends, including when it never runs.
    let hold = Hold {
        evaluations: Arc::clone(evaluations),
        state: Arc::clone(&deadline.state),
        slot,
        caller: caller.clone(),
        write: false,
        ran: false,
    };
    // The writer thread the job is running on, once it runs: a refused write's thread is
    // replaced (ledger #3271).
    let running_on: Arc<Mutex<Option<std::thread::ThreadId>>> = Arc::default();
    let running = Arc::clone(&running_on);
    let on_writer = writer.is_some();
    let body = move || {
        let mut hold = hold;
        // ★ Here and not at admission (ledger #3271): a write admitted while the writer was
        // healthy can reach its turn after the writes ahead of it were refused and left their
        // threads pinned.
        if on_writer {
            match hold.evaluations.start_write(&limits, &deadline.state) {
                Ok(true) => hold.write = true,
                Ok(false) => return,
                Err(refusal) => {
                    let _ = tx.send(Ok(Err(refusal)));
                    return;
                }
            }
        }
        // A write can wait in the writer's queue past its caller's budget: then the caller has
        // already been answered and counted it overdue, and running it would only be work
        // whose commit `settle` refuses. `hold` leaves the count when it drops.
        {
            let state = lock(&deadline.state);
            if *state == State::Abandoned {
                return;
            }
            // Under the state lock, so a caller that gives up sees it either way.
            if on_writer {
                *running.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(std::thread::current().id());
                hold.ran = true;
            }
        }
        // Its own work begins here: the end of a read's wait and the start of its evaluation,
        // and an update's when its work never takes the write lock (ledgers #4728, #5123).
        let _ = deadline.began.set(deadline.started.elapsed());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&deadline)));
        {
            let mut state = lock(&deadline.state);
            if *state != State::Abandoned {
                *state = State::Settled;
            }
            // Under the state lock too: a caller that gives up before this counted the write
            // as pinned, and one after it finds nothing to replace (`Writer::replace`).
            *running.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        // The slot is free before the caller hears, so a caller that asks again at once
        // never finds its own last evaluation still holding it.
        drop(hold);
        // The caller may be gone (it gave up); that is the case `Abandoned` counted.
        let _ = tx.send(outcome);
    };
    match writer {
        // ★ Never on a fresh thread: see `Writer` (ledger #1127).
        Some(writer) => writer.submit(stack, Box::new(body))?,
        None => {
            std::thread::Builder::new()
                .name("ikigai-store-sparql".to_string())
                .stack_size(stack)
                .spawn(body)
                .map_err(|e| {
                    Error::Unavailable(format!(
                        "could not start a {} MiB thread to evaluate this SPARQL text on: {e}",
                        stack >> 20
                    ))
                })?;
        }
    }
    let lost = || Error::Endpoint("internal: a SPARQL worker ended without answering".into());
    let outcome = match rx.recv_timeout(remaining) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Timeout) => {
            {
                let mut state = lock(&state);
                if *state == State::Running {
                    *state = State::Abandoned;
                    // Counted under the state lock, so the worker's `Hold` sees `Abandoned`
                    // only once the count holds it.
                    let pinned = running_on
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some();
                    evaluations.abandoned(&caller, slot, pinned);
                    token.cancel();
                    drop(state);
                    // ★ A write oxigraph does not stop keeps its thread (ledger #3271): the
                    // queue behind it moves to another, and its write lock is taken over by
                    // the next writer (`WriteLock`). It can never commit.
                    if let Some(writer) = writer {
                        writer.replace(&running_on);
                    }
                    return Err(timeout(
                        budget,
                        phase(write, &writing),
                        argument.as_deref(),
                        description.as_deref(),
                    ));
                }
            }
            // Settled: it reached its commit point in time, and its answer is on the way.
            rx.recv().map_err(|_| lost())?
        }
        Err(RecvTimeoutError::Disconnected) => return Err(lost()),
    };
    match outcome {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The evaluations one store (or one [`EvaluationBudget`] and its clones) has running: how
/// many READS hold a slot, and how many evaluations of any kind are overdue (ledger #1427),
/// in all and per caller (ledger #1002).
///
/// ★ **Why a slot is reserved at the START.** The cap exists to bound how many cores runaway
/// evaluations can pin, and any evaluation may turn out to be one: oxigraph cannot always stop
/// one partway, and nothing can stop a Rust thread from outside it. Until 0.2.21 the cap was
/// checked against the OVERDUE count, which rises only when a caller gives up, and nothing was
/// reserved; so every request that arrived before the first timeout passed the check, and
/// eight concurrent requests at a cap of 1 left eight evaluations overdue at once
/// (`tests/overdue_cap_in_flight.rs`). Counting what is IN FLIGHT is the only count that can
/// keep the promise, since the overdue ones are a subset of it.
///
/// So a read takes a slot before its thread starts and gives it back when the thread ends,
/// whether it answered, timed out or panicked. A read that finds every slot it may use taken
/// WAITS for one, within its own budget (the wait counts against it), rather than being
/// refused: slots held by evaluations still inside their budgets are ordinary concurrency,
/// and refusing it would refuse the second of two simultaneous fast reads on a store whose
/// cap is 1. While the slots it may use are filled by OVERDUE evaluations, a new one is
/// refused at once, as it always was.
///
/// ★ **Which slots a read may use** (ledger #1002). Through 0.2.23 every caller drew on the
/// whole cap, so one caller's runaways refused everyone, the host included. Now:
///
/// - **the host** ([`Caller::Host`]: root, or a holder of [`CAP_RESERVE`]) may use any of
///   the cap's slots;
/// - **every other caller together** may hold at most the cap less the host's reserve
///   ([`Limits::pool`]), so the reserve is always free for the host;
/// - **one caller** (one principal, or the one share of every capability without a
///   principal) may hold at most its share ([`Limits::share`]), so one caller leaves the
///   others room;
/// - **a holder of [`CAP_LANE_AGENT`]** ([`Caller::Lane`], ledger #5078) may also use the
///   agent lane's slots ([`Limits::lane`]), which are taken out of the pool and which no other
///   caller may use; it takes a lane slot first, the pool once the lane is full, and is
///   still bounded by its share.
///
/// Updates hold no slot but are counted overdue against their caller and the shared pool like
/// reads, and refused at once on the same terms. The STORE-WIDE at-once refusal reads only
/// overdue READS, the evaluations that hold slots: an overdue update holds no read slot, so it
/// never refuses the host's read.
///
/// ★ **The running updates have a cap of their own** (ledger #3271), the same number, and no
/// caller is exempt from it. The host's reserve and its freedom from the shares do not reach
/// it: they say whose reads go first, and this says how many threads refused updates can hold.
/// While that many running updates are overdue a new one is refused as its job starts
/// ([`writers_full`]), not made to wait: an update oxigraph cannot stop can run for far longer
/// than a budget, so waiting would only spend the budget and then refuse it anyway, as the
/// overdue reads' refusal already reasons.
#[derive(Debug, Default)]
// On wasm an evaluation runs inline, so nothing waits on `changed` or reads `running`.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub(crate) struct Evaluations {
    counts: Mutex<Counts>,
    /// Signaled whenever a slot is released or an evaluation becomes overdue.
    changed: std::sync::Condvar,
}

#[derive(Debug, Default)]
#[cfg_attr(target_family = "wasm", allow(dead_code))] // as `Evaluations`
struct Counts {
    /// Reads holding a slot, everyone's: started (or about to), not yet ended.
    running: usize,
    /// Evaluations (reads or updates) still running after their callers were answered with a
    /// timeout, or updates still queued after theirs were. What
    /// [`DurableStore::overdue_evaluations`](crate::DurableStore::overdue_evaluations) reports.
    overdue: usize,
    /// The reads among `overdue`, each of which holds a slot.
    overdue_reads: usize,
    /// Updates running on a writer thread, everyone's, the host's too: at most `cap.max`.
    writes: usize,
    /// The updates among `writes` whose callers gave up, each holding its thread.
    overdue_writes: usize,
    /// Every caller but the host, together, lane holders included. What [`Limits::pool`]
    /// bounds is this less what the agent lane holds ([`Counts::pool_used`]).
    shared: Tally,
    /// The holders of [`CAP_LANE_AGENT`] ([`Caller::Lane`]) among `shared` (ledger #5078).
    /// They take lane slots first, so up to [`Limits::lane`] of theirs are on the lane and
    /// the rest on the pool. Counting it so, rather than recording which slot each read took,
    /// moves a holder's pool read onto a lane slot the moment one comes free, which only
    /// frees the pool sooner.
    lane: Tally,
    /// Each caller but the host: what [`Limits::share`] bounds. Keyed by principal, `None`
    /// for the one share of every capability without one; an entry goes when it is empty.
    callers: HashMap<Option<Arc<str>>, Tally>,
}

/// One caller's (or the shared pool's) reads holding a slot, and evaluations overdue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(target_family = "wasm", allow(dead_code))] // as `Evaluations`
struct Tally {
    running: usize,
    overdue: usize,
}

/// Why an evaluation may not start now.
#[cfg_attr(target_family = "wasm", allow(dead_code))] // as `Evaluations`
enum Full {
    /// Every slot of the store's is held by an overdue read.
    Store,
    /// Every slot the callers share is taken by evaluations of theirs.
    Pool,
    /// This caller's share is taken by evaluations of its own.
    Share,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))] // as `Evaluations`
impl Counts {
    fn tally(&self, caller: &Caller) -> Tally {
        caller
            .key()
            .and_then(|key| self.callers.get(&key).copied())
            .unwrap_or_default()
    }

    /// Apply `change` to `caller`'s tally and to the shared pool's (nothing for the host),
    /// dropping the caller's entry once it is empty.
    fn adjust(&mut self, caller: &Caller, change: impl Fn(&mut Tally)) {
        let Some(key) = caller.key() else {
            return;
        };
        change(&mut self.shared);
        if matches!(caller, Caller::Lane(_)) {
            change(&mut self.lane);
        }
        let tally = self.callers.entry(key.clone()).or_default();
        change(tally);
        if *tally == Tally::default() {
            self.callers.remove(&key);
        }
    }

    /// What the callers hold of the POOL: all of theirs but what the agent lane holds. With
    /// no lane it is `shared`, as it was through 0.7.2.
    fn pool_used(&self, limits: &Limits) -> Tally {
        Tally {
            running: self.shared.running - self.lane.running.min(limits.lane),
            overdue: self.shared.overdue - self.lane.overdue.min(limits.lane),
        }
    }

    /// Whether `caller` may not use the pool now, by `count` of what is in it: for a lane
    /// holder only while the lane is full too, by the same count of its own.
    fn pool_full(&self, limits: &Limits, caller: &Caller, count: impl Fn(&Tally) -> usize) -> bool {
        let pool_full = count(&self.pool_used(limits)) >= limits.pool();
        match caller {
            Caller::Lane(_) => pool_full && count(&self.lane) >= limits.lane,
            _ => pool_full,
        }
    }

    /// Whether `caller` must be refused AT ONCE: what it may use is all held by overdue
    /// evaluations, so waiting is unlikely to help within a budget. Store first, then the
    /// pool (and, for a lane holder, the lane), then the caller's own share, so a full store
    /// reads as a full store.
    fn overdue_full(&self, limits: &Limits, caller: &Caller) -> Option<Full> {
        if self.overdue_reads >= limits.cap.max {
            return Some(Full::Store);
        }
        if *caller == Caller::Host {
            return None;
        }
        if self.pool_full(limits, caller, |t| t.overdue) {
            return Some(Full::Pool);
        }
        if self.tally(caller).overdue >= limits.share {
            return Some(Full::Share);
        }
        None
    }

    /// Whether every slot `caller` may use is taken, in the same order.
    fn running_full(&self, limits: &Limits, caller: &Caller) -> Option<Full> {
        if self.running >= limits.cap.max {
            return Some(Full::Store);
        }
        if *caller == Caller::Host {
            return None;
        }
        if self.pool_full(limits, caller, |t| t.running) {
            return Some(Full::Pool);
        }
        if self.tally(caller).running >= limits.share {
            return Some(Full::Share);
        }
        None
    }
}

impl Evaluations {
    fn counts(&self) -> std::sync::MutexGuard<'_, Counts> {
        // Plain counters, valid whatever a panicking holder left: poisoning means nothing.
        self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many evaluations are overdue right now.
    pub(crate) fn overdue(&self) -> usize {
        self.counts().overdue
    }

    /// How many reads hold a slot right now. For tests.
    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        self.counts().running
    }

    /// Refuse an update at once while what `caller` may use is filled by overdue work.
    #[cfg(not(target_family = "wasm"))]
    fn refuse_at_the_cap(
        &self,
        limits: &Limits,
        caller: &Caller,
        work: Option<&WorkDescription>,
    ) -> Result<()> {
        let counts = self.counts();
        match counts.overdue_full(limits, caller) {
            Some(full) => Err(at_the_cap(&counts, full, limits, caller, work)),
            None => Ok(()),
        }
    }

    /// Take a running update's place, on the writer thread as its job starts. `Ok(false)` when
    /// its caller gave up while it waited, and a refusal while the cap is full of overdue
    /// updates. It waits only for updates still inside their budgets, which overlap only when
    /// the writer moved to a larger stack.
    #[cfg(not(target_family = "wasm"))]
    fn start_write(&self, limits: &Limits, state: &Mutex<State>) -> Result<bool> {
        loop {
            {
                let mut counts = self.counts();
                if counts.overdue_writes >= limits.cap.max {
                    return Err(writers_full(&counts, limits));
                }
                if counts.writes < limits.cap.max {
                    counts.writes += 1;
                    return Ok(true);
                }
                // Its own caller can give up between the look below and this wait, so look
                // again now and then, as `WriteLock::take` does.
                drop(self.changed.wait_timeout(counts, Duration::from_millis(10)));
            }
            // Outside the counts: the lock order is state, then counts.
            if *lock(state) == State::Abandoned {
                return Ok(false);
            }
        }
    }

    /// Take a slot for `caller`'s read, waiting at most `budget` for one. Refused at once while
    /// what it may use is filled by overdue evaluations, and when no slot came free within the
    /// budget.
    ///
    /// `Ok(true)` when it BLOCKED, `Ok(false)` when it took a slot on its first look (ledger
    /// #4728). A refusal comes with the wait it cost: the whole budget when no slot came free
    /// in it, nothing when refused at once at the cap, and what it had waited when the cap
    /// filled with overdue work while it waited.
    #[cfg(not(target_family = "wasm"))]
    fn reserve(
        &self,
        limits: &Limits,
        caller: &Caller,
        budget: Duration,
        work: Option<&WorkDescription>,
    ) -> std::result::Result<bool, (Error, Duration)> {
        let asked = std::time::Instant::now();
        let until = asked + budget;
        let mut counts = self.counts();
        let mut blocked = false;
        loop {
            if let Some(full) = counts.overdue_full(limits, caller) {
                let waited = if blocked {
                    asked.elapsed()
                } else {
                    Duration::ZERO
                };
                return Err((at_the_cap(&counts, full, limits, caller, work), waited));
            }
            let Some(full) = counts.running_full(limits, caller) else {
                counts.running += 1;
                counts.adjust(caller, |t| t.running += 1);
                return Ok(blocked);
            };
            let now = std::time::Instant::now();
            if now >= until {
                return Err((no_slot(&counts, full, limits, caller, budget, work), budget));
            }
            blocked = true;
            counts = self
                .changed
                .wait_timeout(counts, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// `caller` gave up on its evaluation (a read when `read`, an update running on a writer
    /// thread when `pinned`), which is still running (or queued).
    #[cfg(not(target_family = "wasm"))]
    fn abandoned(&self, caller: &Caller, read: bool, pinned: bool) {
        {
            let mut counts = self.counts();
            counts.overdue += 1;
            if read {
                counts.overdue_reads += 1;
            }
            if pinned {
                counts.overdue_writes += 1;
            }
            counts.adjust(caller, |t| t.overdue += 1);
        }
        self.changed.notify_all();
    }
}

/// The refusal while what `caller` may use is filled by overdue evaluations. Its wording is a
/// contract consumers test ("the most it allows is", "still running"): at the STORE's cap it
/// is the sentence it always was, and ends with [`OverdueCap::origin`] (the cap, whether it is
/// the default, the machine's available parallelism and how a host raises it, ledger #1500).
/// At the shared pool or one caller's share it says whose, and ends with [`Limits::shares`]
/// (ledger #1002).
#[cfg(not(target_family = "wasm"))]
fn at_the_cap(
    counts: &Counts,
    full: Full,
    limits: &Limits,
    caller: &Caller,
    work: Option<&WorkDescription>,
) -> Error {
    if let Some(work) = work {
        return capacity_refusal(counts, full, limits, caller, work, None);
    }
    let partway = "oxigraph cannot always stop one partway, so";
    Error::Unavailable(match full {
        Full::Store => format!(
            "Retry shortly. {} SPARQL evaluations on this store are still running after their \
             callers' time budgets ran out (the most it allows is {}); {partway} new ones are \
             refused until one finishes, rather than letting each request hold another core. \
             {}",
            counts.overdue,
            limits.cap.max,
            limits.cap.origin()
        ),
        Full::Pool => format!(
            "Retry shortly. {} SPARQL evaluations by this store's callers are still running \
             after their callers' time budgets ran out (the most its callers may have together \
             is {}, {}); {partway} callers' new ones are refused until one finishes. The \
             host's own are not. {}",
            counts.pool_used(limits).overdue,
            limits.pool(),
            limits.pool_from(),
            limits.shares()
        ),
        Full::Share => format!(
            "Retry shortly. {} SPARQL evaluations by {} on this store are still running after \
             their time budgets ran out (the most one caller may have is {}); {partway} this \
             caller's new ones are refused until one of its own finishes. Other callers are \
             not held up by them. {}",
            counts.tally(caller).overdue,
            caller.describe(),
            limits.share,
            limits.shares()
        ),
    })
}

/// The refusal of an update while the cap is full of updates still running after their callers
/// gave up (ledger #3271). The same for every caller: the host has no reserve here.
#[cfg(not(target_family = "wasm"))]
fn writers_full(counts: &Counts, limits: &Limits) -> Error {
    Error::Unavailable(format!(
        "Retry shortly. {} SPARQL updates on this store are still running after their callers' \
         time budgets ran out (the most it allows is {}); oxigraph cannot always stop one \
         partway, so this update was refused before it started rather than given another \
         thread. Nothing was written. {}",
        counts.overdue_writes,
        limits.cap.max,
        limits.cap.origin()
    ))
}

/// The refusal when no slot `caller` may use came free within its `budget`.
#[cfg(not(target_family = "wasm"))]
fn no_slot(
    counts: &Counts,
    full: Full,
    limits: &Limits,
    caller: &Caller,
    budget: Duration,
    work: Option<&WorkDescription>,
) -> Error {
    if let Some(work) = work {
        return capacity_refusal(counts, full, limits, caller, work, Some(budget));
    }
    let ms = budget.as_millis();
    Error::Unavailable(match full {
        Full::Store => format!(
            "Retry shortly. {} SPARQL evaluations are running on this store, and the most it \
             runs at once is {}, so that work oxigraph cannot stop partway can hold no more \
             than that many cores; none ended within this request's time budget of {ms} ms. {}",
            counts.running,
            limits.cap.max,
            limits.cap.origin()
        ),
        Full::Pool => format!(
            "Retry shortly. {} SPARQL evaluations by this store's callers are running, and the \
             most its callers may run together is {} ({}); none ended within this request's \
             time budget of {ms} ms. {}",
            counts.pool_used(limits).running,
            limits.pool(),
            limits.pool_from(),
            limits.shares()
        ),
        Full::Share => format!(
            "Retry shortly. {} SPARQL evaluations by {} are running on this store, and the \
             most one caller may run at once is {}; none of them ended within this request's \
             time budget of {ms} ms. {}",
            counts.tally(caller).running,
            caller.describe(),
            limits.share,
            limits.shares()
        ),
    })
}

/// Consumer wording for both capacity refusals; the store keeps its existing sentences.
#[cfg(not(target_family = "wasm"))]
fn capacity_refusal(
    counts: &Counts,
    full: Full,
    limits: &Limits,
    caller: &Caller,
    work: &WorkDescription,
    waited: Option<Duration>,
) -> Error {
    let (tally, scope, cap, origin) = match full {
        Full::Store => (
            Tally {
                running: counts.running,
                overdue: counts.overdue,
            },
            "in this evaluation budget".to_string(),
            format!("the most it allows is {}", limits.cap.max),
            limits.cap.origin_for(true),
        ),
        Full::Pool => (
            counts.pool_used(limits),
            "by this evaluation budget's callers".to_string(),
            format!(
                "the most its callers may have together is {}, {}",
                limits.pool(),
                limits.pool_from()
            ),
            limits.shares_for(true),
        ),
        Full::Share => (
            counts.tally(caller),
            format!("by {} in this evaluation budget", caller.describe()),
            format!("the most one caller may have is {}", limits.share),
            limits.shares_for(true),
        ),
    };
    let status = match waited {
        Some(budget) => format!(
            "{} {} {scope} are running ({cap}); none ended within this request's time budget \
             of {} ms",
            tally.running,
            work.plural,
            budget.as_millis(),
        ),
        None => format!(
            "{} {} {scope} are still running after their callers' time budgets ran out ({cap}); \
             work cannot always be stopped partway, so new work using these slots is refused \
             until one finishes",
            tally.overdue, work.plural,
        ),
    };
    Error::Unavailable(format!("Retry shortly. {status}. {origin}"))
}

/// What a worker holds until it ends: its slot (a read's), and its place in the overdue count
/// if its caller gave up, both against its caller's tally too. Released on drop, so a worker
/// that panics, is skipped in the writer's queue, or is never started (a thread that failed
/// to spawn) gives both back.
#[cfg(not(target_family = "wasm"))]
struct Hold {
    evaluations: Arc<Evaluations>,
    state: Arc<Mutex<State>>,
    slot: bool,
    caller: Caller,
    /// Holds a running update's place ([`Evaluations::start_write`]).
    write: bool,
    /// Started on a writer thread: if its caller gave up, it was counted as pinned.
    ran: bool,
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Hold {
    fn drop(&mut self) {
        // Read before the counts are locked: the caller counts `overdue` while holding the
        // state lock, so `Abandoned` seen here was already counted (lock order: state, then
        // counts, never the reverse).
        let abandoned = *lock(&self.state) == State::Abandoned;
        {
            let mut counts = self.evaluations.counts();
            let slot = self.slot;
            if slot {
                counts.running = counts.running.saturating_sub(1);
            }
            if abandoned {
                counts.overdue = counts.overdue.saturating_sub(1);
                if slot {
                    counts.overdue_reads = counts.overdue_reads.saturating_sub(1);
                }
                if self.ran {
                    counts.overdue_writes = counts.overdue_writes.saturating_sub(1);
                }
            }
            if self.write {
                counts.writes = counts.writes.saturating_sub(1);
            }
            counts.adjust(&self.caller, |t| {
                if slot {
                    t.running = t.running.saturating_sub(1);
                }
                if abandoned {
                    t.overdue = t.overdue.saturating_sub(1);
                }
            });
        }
        self.evaluations.changed.notify_all();
    }
}

// ------------------------------------------------------------------ the size of an answer

// ★ COPY: from `ikigai-sparql` 0.1.13's `budget` module (ikigai-rs/ikigai-linkeddata PR #29),
// VERBATIM from `DEFAULT_MAX_ROWS` through `CappedWriter`, apart from the crate name in the
// doctests — so ledger #976 can fold both into one crate mechanically. Change both or neither.
// What is this crate's own is below the copy: where a caller's bound comes from (a capability,
// `AnswerBudget`) rather than from the space.

/// The most rows an answer may hold when its host names no other bound: **100,000**.
///
/// A row is a solution of a `SELECT` or a triple of a `CONSTRUCT` or `DESCRIBE`; an `ASK` has
/// none. The heaviest legitimate query found in the ecosystem (the survey behind
/// [`DEFAULT_BUDGET`]) answers with 11,445 triples, so this is almost nine times that. A
/// caller that wants more pages with `LIMIT` and `OFFSET`, which is what a bound should make
/// it do. Counted while the answer is serialized, and the row past the bound is refused, never
/// dropped.
pub const DEFAULT_MAX_ROWS: u64 = 100_000;

/// The most serialized bytes an answer may hold when its host names no other bound:
/// **16 MiB**.
///
/// Rows vary in width far more than in count, so rows alone do not bound memory: a
/// three-variable `SELECT` row of small literals is about 275 bytes as SPARQL JSON results
/// (measured: 1,000,000 rows, 274,760,059 bytes), and a row of long literals can be any size.
/// At that width this bound binds first, at about 61,000 rows. Counted at every write the
/// serializer makes, and the write past the bound is refused, never cut.
pub const DEFAULT_MAX_BYTES: u64 = 16 << 20;

/// The most rows any host may allow an answer: **10,000,000**. A host asking for more when
/// it builds its bound is refused ([`AnswerBound::new`]).
pub const CEILING_MAX_ROWS: u64 = 10_000_000;

/// The most serialized bytes any host may allow an answer: **1 GiB**. A host asking for more
/// when it builds its bound is refused ([`AnswerBound::new`]).
pub const CEILING_MAX_BYTES: u64 = 1 << 30;

/// How large one answer may be: at most [`rows`](AnswerBound::rows) rows and at most
/// [`bytes`](AnswerBound::bytes) serialized bytes, both at least 1 and at most
/// [`AnswerBound::CEILING`].
///
/// ```
/// use ikigai_store::budget::{AnswerBound, CEILING_MAX_ROWS, DEFAULT_MAX_BYTES};
///
/// let bound = AnswerBound::new(1_000_000, DEFAULT_MAX_BYTES).unwrap();
/// assert_eq!(bound.rows(), 1_000_000);
/// assert!(AnswerBound::new(CEILING_MAX_ROWS + 1, DEFAULT_MAX_BYTES).is_err());
/// assert!(AnswerBound::new(0, DEFAULT_MAX_BYTES).is_err());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnswerBound {
    rows: u64,
    bytes: u64,
}

impl AnswerBound {
    /// [`DEFAULT_MAX_ROWS`] and [`DEFAULT_MAX_BYTES`]: the bound of a space whose host named
    /// none.
    pub const DEFAULT: AnswerBound = AnswerBound {
        rows: DEFAULT_MAX_ROWS,
        bytes: DEFAULT_MAX_BYTES,
    };

    /// [`CEILING_MAX_ROWS`] and [`CEILING_MAX_BYTES`]: the largest bound a host may set.
    pub const CEILING: AnswerBound = AnswerBound {
        rows: CEILING_MAX_ROWS,
        bytes: CEILING_MAX_BYTES,
    };

    /// A bound of `rows` rows and `bytes` bytes. Either one zero or over its ceiling is
    /// refused, naming `max_rows` or `max_bytes`: a host configuration that asks for more than
    /// the ceiling is a mistake to say out loud, not one to quietly clamp.
    pub fn new(rows: u64, bytes: u64) -> Result<Self> {
        let check = |name: &str, value: u64, ceiling: u64, unit: &str| {
            if value == 0 || value > ceiling {
                Err(Error::InvalidArgument {
                    name: name.to_string(),
                    detail: format!(
                        "an answer bound of {value} {unit} is out of range: it must be at least \
                         1 and at most {ceiling} {unit}"
                    ),
                })
            } else {
                Ok(value)
            }
        };
        Ok(AnswerBound {
            rows: check("max_rows", rows, CEILING_MAX_ROWS, "rows")?,
            bytes: check("max_bytes", bytes, CEILING_MAX_BYTES, "bytes")?,
        })
    }

    /// The most rows (solutions, or triples) an answer may hold.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The most serialized bytes an answer may hold.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Default for AnswerBound {
    fn default() -> Self {
        AnswerBound::DEFAULT
    }
}

/// The bound that applies to one answer: the space's, with each of the request's `max_rows=`
/// and `max_bytes=` applied when it is SMALLER. Like [`effective_budget`], a request can only
/// lower its bound, and a value that is not a positive whole number is refused, naming the
/// argument.
///
/// ```
/// use ikigai_store::budget::{effective_answer, AnswerBound};
///
/// let space = AnswerBound::DEFAULT;
/// assert_eq!(effective_answer(None, None, space).unwrap(), space);
/// let lowered = effective_answer(Some("10"), Some("4096"), space).unwrap();
/// assert_eq!((lowered.rows(), lowered.bytes()), (10, 4096));
/// // Asking for more than the space's bound gets the space's bound.
/// let asked = effective_answer(Some("999999999"), None, space).unwrap();
/// assert_eq!(asked.rows(), space.rows());
/// assert!(effective_answer(Some("0"), None, space).is_err());
/// assert!(effective_answer(None, Some("16MiB"), space).is_err());
/// ```
pub fn effective_answer(
    max_rows: Option<&str>,
    max_bytes: Option<&str>,
    space: AnswerBound,
) -> Result<AnswerBound> {
    let lower = |name: &str, requested: Option<&str>, bound: u64, unit: &str| {
        let Some(text) = requested else {
            return Ok(bound);
        };
        match text.trim().parse::<u64>() {
            Ok(n) if n > 0 => Ok(bound.min(n)),
            _ => Err(Error::InvalidArgument {
                name: name.to_string(),
                detail: format!(
                    "`{text}` is not an answer bound: give a positive whole number of {unit}. \
                     It can only lower the bound this space applies ({bound} {unit}), never \
                     raise it"
                ),
            }),
        }
    };
    Ok(AnswerBound {
        rows: lower("max_rows", max_rows, space.rows, "rows")?,
        bytes: lower("max_bytes", max_bytes, space.bytes, "bytes")?,
    })
}

/// A bounding argument (`budget=`, `max_rows=`, `max_bytes=`) as inline text: `None` when
/// the request does not carry it, and a refusal naming it when it is given any other way — by
/// reference, as content, or as bytes that are not UTF-8.
///
/// Refused, not ignored: an ignored bound falls back to the space's own, and a host door that
/// stamps a smaller bound only when the caller sent none would see one present and stamp
/// nothing. The caller would have bypassed the door by sending its bound as a reference.
pub fn inline_bound<'a>(inv: &Invocation<'a>, name: &str) -> Result<Option<&'a str>> {
    let request = inv.request;
    let refuse = |how: &str| Error::InvalidArgument {
        name: name.to_string(),
        detail: format!(
            "Give `{name}=` as inline UTF-8 text. It was given {how}: a bound is read only as \
             an inline value, and one given any other way is refused rather than ignored, \
             because ignoring it would apply this space's own bound in place of the one a \
             host's door meant to stamp"
        ),
    };
    match request.args.get(name) {
        None => Ok(None),
        Some(ArgRef::Inline(bytes)) => std::str::from_utf8(bytes)
            .map(Some)
            .map_err(|_| refuse("as bytes that are not UTF-8 text")),
        Some(ArgRef::Reference(_)) => Err(refuse("by reference")),
        Some(ArgRef::Content(_)) => Err(refuse("as interned content")),
    }
}

/// What an answer bound counts, for [`too_large`]'s wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// Solutions of a `SELECT`.
    Rows,
    /// Triples of a `CONSTRUCT` or `DESCRIBE`; bounded by `max_rows=` all the same.
    Triples,
    /// Serialized bytes, of any form but `ASK`.
    Bytes,
}

/// The refusal for an answer over its [`AnswerBound`]: [`Error::InvalidArgument`] on `query`,
/// naming the bound, its value and the cure. Never cached, like every refusal.
///
/// ```
/// use ikigai_store::budget::{too_large, Measure};
///
/// let text = too_large(Measure::Rows, 100_000).to_string();
/// assert!(text.contains(
///     "Add LIMIT, narrow the query, or ask the host for more: the answer exceeds 100000 rows"
/// ));
/// ```
pub fn too_large(measure: Measure, bound: u64) -> Error {
    let (unit, arg) = match measure {
        Measure::Rows => ("rows", "max_rows"),
        Measure::Triples => ("triples", "max_rows"),
        Measure::Bytes => ("bytes", "max_bytes"),
    };
    Error::InvalidArgument {
        name: "query".to_string(),
        detail: format!(
            "Add LIMIT, narrow the query, or ask the host for more: the answer exceeds {bound} \
             {unit}. It was refused, not truncated: no part of it was sent. A \
             request's `{arg}=` can only lower this bound"
        ),
    }
}

/// A [`Write`] that keeps what is written in memory and refuses the write that would take it
/// past `cap` bytes, remembering that it did. An answer serializer writes into one, so the
/// byte bound is enforced as the answer is produced, not measured after it was all held.
///
/// The serializer's own error for the refused write is not the answer's refusal: check
/// [`over`](CappedWriter::over) and refuse with [`too_large`].
///
/// ```
/// use ikigai_store::budget::CappedWriter;
/// use std::io::Write;
///
/// let mut out = CappedWriter::new(8);
/// out.write_all(b"12345678").unwrap();
/// assert!(!out.over());
/// assert!(out.write_all(b"9").is_err());
/// assert!(out.over());
/// assert_eq!(out.into_bytes(), b"12345678");
/// ```
#[derive(Debug)]
pub struct CappedWriter {
    bytes: Vec<u8>,
    cap: u64,
    over: bool,
}

impl CappedWriter {
    /// An empty writer that holds at most `cap` bytes.
    pub fn new(cap: u64) -> Self {
        CappedWriter {
            bytes: Vec::new(),
            cap,
            over: false,
        }
    }

    /// Whether a write was refused for passing the cap.
    pub fn over(&self) -> bool {
        self.over
    }

    /// What was written, never more than the cap.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for CappedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() as u64 + buf.len() as u64 > self.cap {
            self.over = true;
            return Err(std::io::Error::other(format!(
                "the answer passed its bound of {} bytes",
                self.cap
            )));
        }
        // Grow by doubling, as a Vec would, but never past the cap: the bound is on memory,
        // and a plain Vec's doubling would reserve up to twice the cap.
        let needed = self.bytes.len() + buf.len();
        if needed > self.bytes.capacity() {
            let target = (self.bytes.capacity() * 2)
                .max(needed)
                .min(usize::try_from(self.cap).unwrap_or(usize::MAX));
            self.bytes.reserve_exact(target - self.bytes.len());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ★ END COPY. What follows is this crate's own: the bound comes from the CAPABILITY.

/// The family of answer-size grants: `urn:cap:store:answer:<rows>` and
/// `urn:cap:store:answer:bytes:<bytes>`. Like [`CAP_BUDGET`], required by no endpoint —
/// holding none is the ordinary case, and gets the base.
pub const CAP_ANSWER: &str = "urn:cap:store:answer:*";

/// The grant that lets an answer have up to `rows` rows or triples (clamped to the store's
/// ceiling).
///
/// ```
/// assert_eq!(ikigai_store::budget::cap_answer(500_000), "urn:cap:store:answer:500000");
/// ```
pub fn cap_answer(rows: u64) -> String {
    format!("{}{rows}", CAP_ANSWER.trim_end_matches('*'))
}

/// The grant that lets an answer serialize to up to `bytes` bytes (clamped to the store's
/// ceiling).
///
/// ```
/// assert_eq!(
///     ikigai_store::budget::cap_answer_bytes(268_435_456),
///     "urn:cap:store:answer:bytes:268435456"
/// );
/// ```
pub fn cap_answer_bytes(bytes: u64) -> String {
    format!("{}bytes:{bytes}", CAP_ANSWER.trim_end_matches('*'))
}

/// How large a store's SPARQL answers may be: a base every caller gets, and a ceiling that
/// root gets and grants are clamped to. See the module docs, section 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnswerBudget {
    base: AnswerBound,
    ceiling: AnswerBound,
}

impl Default for AnswerBudget {
    /// [`AnswerBound::DEFAULT`] for every caller, under [`AnswerBound::CEILING`].
    fn default() -> Self {
        AnswerBudget {
            base: AnswerBound::DEFAULT,
            ceiling: AnswerBound::CEILING,
        }
    }
}

impl AnswerBudget {
    /// A base of `base` for every caller, under [`AnswerBound::CEILING`].
    pub fn new(base: AnswerBound) -> Self {
        AnswerBudget {
            base,
            ceiling: AnswerBound::CEILING,
        }
    }

    /// Set the ceiling: what root gets, and the most a grant can lift a caller to. A ceiling
    /// below the base lowers the base to it, so no caller ever gets more than this.
    pub fn with_ceiling(mut self, ceiling: AnswerBound) -> Self {
        self.ceiling = ceiling;
        self.base = AnswerBound {
            rows: self.base.rows.min(ceiling.rows),
            bytes: self.base.bytes.min(ceiling.bytes),
        };
        self
    }

    /// What every caller gets.
    pub fn base(&self) -> AnswerBound {
        self.base
    }

    /// What root gets, and the most anyone gets.
    pub fn ceiling(&self) -> AnswerBound {
        self.ceiling
    }

    /// The bound a caller holding `capability` gets: the ceiling for root; otherwise, for rows
    /// and bytes each, the largest grant it holds ([`cap_answer`], [`cap_answer_bytes`]),
    /// never below the base and never above the ceiling.
    ///
    /// ```
    /// use ikigai_core::Capability;
    /// use ikigai_store::budget::{cap_answer, cap_answer_bytes, AnswerBound, AnswerBudget};
    ///
    /// let budget = AnswerBudget::new(AnswerBound::new(1_000, 1 << 20)?)
    ///     .with_ceiling(AnswerBound::new(50_000, 64 << 20)?);
    /// let anonymous = Capability::scoped(["urn:cap:store:read"]);
    /// let export = Capability::scoped([cap_answer(20_000), cap_answer_bytes(32 << 20)]);
    /// let greedy = Capability::scoped([cap_answer(u64::MAX)]);
    /// assert_eq!(budget.for_capability(&anonymous), budget.base());
    /// assert_eq!(budget.for_capability(&export), AnswerBound::new(20_000, 32 << 20)?);
    /// // A row grant raises rows and nothing else.
    /// assert_eq!(budget.for_capability(&greedy), AnswerBound::new(50_000, 1 << 20)?);
    /// assert_eq!(budget.for_capability(&Capability::root()), budget.ceiling());
    /// # Ok::<(), ikigai_core::Error>(())
    /// ```
    pub fn for_capability(&self, capability: &Capability) -> AnswerBound {
        let Some(scopes) = capability.scopes() else {
            return self.ceiling;
        };
        let prefix = CAP_ANSWER.trim_end_matches('*');
        let (mut rows, mut bytes) = (0u64, 0u64);
        for grant in scopes
            .iter()
            .filter(|scope| capability.allows(scope))
            .filter_map(|scope| scope.strip_prefix(prefix))
        {
            if let Some(n) = grant.strip_prefix("bytes:") {
                if let Ok(n) = n.parse::<u64>() {
                    bytes = bytes.max(n);
                }
            } else if let Ok(n) = grant.parse::<u64>() {
                rows = rows.max(n);
            }
        }
        AnswerBound {
            rows: rows.max(self.base.rows).min(self.ceiling.rows),
            bytes: bytes.max(self.base.bytes).min(self.ceiling.bytes),
        }
    }
}

/// Refuse a parsed query whose algebra exceeds [`MAX_JOIN_OPERANDS`] or [`MAX_ALGEBRA_NODES`],
/// naming the argument `arg` and the bound. Called after parsing and before planning.
pub fn check_query(query: &Query, arg: &str) -> Result<()> {
    query_cost(query).verdict(arg)
}

/// [`check_query`] for an update: the `WHERE` of every `DELETE`/`INSERT` operation counts
/// toward one total, and each join is bounded on its own.
pub fn check_update(update: &Update, arg: &str) -> Result<()> {
    update_cost(update).verdict(arg)
}

/// What [`check_query`] and [`check_update`] measure, as numbers: the widest join and the
/// algebra node count (ledger #1464).
///
/// ★ **For a consumer stating its own number.** A crate whose queries reach this store (or
/// that bounds its own with the same rule) can say how far under [`MAX_JOIN_OPERANDS`] and
/// [`MAX_ALGEBRA_NODES`] its widest query sits, in a test, instead of copying this module's
/// private walk to find out. The numbers are the walk's exactly, so they are what the check
/// compares against the bounds: a query passes [`check_query`] exactly when
/// `widest_join() <= MAX_JOIN_OPERANDS && nodes() <= MAX_ALGEBRA_NODES`.
///
/// ⚠ The join count is an OVER-count by design (the rule is on [`MAX_JOIN_OPERANDS`]): every
/// wrapper the planner can erase is counted as erased, so `GRAPH`, `FILTER`, `BIND` and an
/// `OPTIONAL`'s left side add their patterns to the enclosing join.
///
/// ```
/// use ikigai_store::budget::{measure_query, measure_update, MAX_JOIN_OPERANDS};
///
/// let parse = |text: &str| spargebra::SparqlParser::new().parse_query(text).unwrap();
///
/// // Three patterns in one group: a join of three, and four nodes (one per pattern, and the
/// // SELECT's projection).
/// let cost = measure_query(&parse(
///     "SELECT * WHERE { ?s <urn:a> ?a . ?s <urn:b> ?b . ?s <urn:c> ?c }",
/// ));
/// assert_eq!(cost.widest_join(), 3);
/// assert_eq!(cost.nodes(), 4);
///
/// // A `GRAPH` block is erased by the planner, so its patterns join the enclosing group,
/// // and an OPTIONAL's right side is a join of its own.
/// let cost = measure_query(&parse(
///     "SELECT * WHERE { ?s <urn:a> ?a GRAPH ?g { ?s <urn:b> ?b . ?s <urn:c> ?c } \
///      OPTIONAL { ?s <urn:d> ?d } }",
/// ));
/// assert_eq!(cost.widest_join(), 3);
/// assert!(cost.widest_join() <= MAX_JOIN_OPERANDS);
///
/// // An update's DELETE/INSERT WHERE clauses, each join bounded on its own.
/// let update = spargebra::SparqlParser::new()
///     .parse_update("DELETE { ?s ?p ?o } WHERE { ?s ?p ?o . ?o ?q ?r }")
///     .unwrap();
/// assert_eq!(measure_update(&update).widest_join(), 2);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlgebraCost {
    widest_join: usize,
    nodes: usize,
}

impl AlgebraCost {
    /// The most operands in any one join, as [`MAX_JOIN_OPERANDS`] counts them.
    pub fn widest_join(&self) -> usize {
        self.widest_join
    }

    /// The algebra nodes, as [`MAX_ALGEBRA_NODES`] counts them.
    pub fn nodes(&self) -> usize {
        self.nodes
    }
}

/// [`AlgebraCost`] of a parsed query: what [`check_query`] compares against the bounds.
pub fn measure_query(query: &Query) -> AlgebraCost {
    query_cost(query).measured()
}

/// [`AlgebraCost`] of a parsed update: what [`check_update`] compares against the bounds.
pub fn measure_update(update: &Update) -> AlgebraCost {
    update_cost(update).measured()
}

fn query_cost(query: &Query) -> Cost {
    let mut cost = Cost::default();
    match query {
        Query::Select { pattern, .. }
        | Query::Ask { pattern, .. }
        | Query::Describe { pattern, .. }
        | Query::Construct { pattern, .. } => cost.pattern(pattern),
    }
    cost
}

fn update_cost(update: &Update) -> Cost {
    let mut cost = Cost::default();
    for operation in &update.operations {
        if let GraphUpdateOperation::DeleteInsert { pattern, .. } = operation {
            cost.pattern(pattern);
        }
    }
    cost
}

/// The algebra walk. ★ Kept identical to `ikigai-sparql`'s `budget::Cost` (ledger #964) so
/// the hub can fold the two into one shared module; change both or neither.
///
/// ⚠ The matches are exhaustive over `spargebra`'s enums on purpose, and that is safe here
/// for the reason `endpoints::serialize_solutions` gives: the only feature-gated variants in
/// spargebra 0.4.7 are in `Function` (never matched — a call is walked by its arguments) and
/// `GraphPattern::Lateral`, gated on `sep-0006`, which this crate's manifest enables itself.
#[derive(Default)]
struct Cost {
    nodes: usize,
    widest_join: usize,
}

impl Cost {
    fn measured(&self) -> AlgebraCost {
        AlgebraCost {
            widest_join: self.widest_join,
            nodes: self.nodes,
        }
    }

    fn verdict(&self, arg: &str) -> Result<()> {
        if self.widest_join > MAX_JOIN_OPERANDS {
            return Err(Error::InvalidArgument {
                name: arg.to_string(),
                detail: format!(
                    "Split the query, or move a list of values into VALUES. This SPARQL text \
                     joins {} patterns in one group, and this endpoint refuses more than \
                     {MAX_JOIN_OPERANDS} (MAX_JOIN_OPERANDS) before planning: the planner's \
                     join ordering grows about with the cube of that number and cannot be \
                     interrupted. A sequence path counts one pattern a step.",
                    self.widest_join
                ),
            });
        }
        if self.nodes > MAX_ALGEBRA_NODES {
            return Err(Error::InvalidArgument {
                name: arg.to_string(),
                detail: format!(
                    "Use constants in VALUES and IN (…) for long lists, or split the query. \
                     This SPARQL text has {} algebra operators (patterns, \
                     OPTIONAL/UNION/FILTER/BIND, path and expression operators), and this \
                     endpoint refuses more than {MAX_ALGEBRA_NODES} (MAX_ALGEBRA_NODES) before \
                     planning: the planner is quadratic in several of them and cannot be \
                     interrupted. Constants in VALUES and IN (…) cost nothing.",
                    self.nodes
                ),
            });
        }
        Ok(())
    }

    // The walk is kept identical to ikigai-sparql's `budget.rs`, which this copies (ledger #970):
    // change both or neither. The design is the doc comment on `join` below, copied verbatim; the
    // one difference is the `Service` arm, which records nothing here (ikigai-sparql's records
    // `first_service` for its egress check).

    /// Walk `pattern` as a join of its own (the root of a query or an update's `WHERE`, a
    /// `UNION` branch, the right side of an `OPTIONAL` or a `MINUS`, the inside of a
    /// sub-`SELECT`, a `GROUP`, a `SERVICE` or an `EXISTS`), and record how wide it is.
    fn pattern(&mut self, pattern: &GraphPattern) {
        let operands = self.join(pattern);
        self.widest_join = self.widest_join.max(operands);
    }

    /// How many operands `pattern` can put into the join it sits in, AS THE PLANNER WILL SEE
    /// THEM: never fewer, and only as many more as the rule below costs.
    ///
    /// # What is counted, and why (ledger #964, #1426, #1429)
    ///
    /// oxigraph plans a query with sparopt's `Optimizer::optimize_graph_pattern`, which runs
    /// three passes: `normalize_pattern`, then `reorder_joins`, then `push_filters`.
    /// `reorder_joins` FLATTENS each tree of `Join`s into one list and orders it greedily, about
    /// cubic in the list's length, and nothing in it checks a cancellation token. So the number
    /// that must be bounded is the length of each flattened list AFTER normalization, not the
    /// width of each group as written. Normalization erases wrappers, and an erased wrapper's
    /// patterns join the ENCLOSING list:
    ///
    /// - `GRAPH <g> { … }` / `GRAPH ?g { … }` always (`from_sparql_algebra` pushes the graph
    ///   name into each quad pattern; ledger #1426);
    /// - a `FILTER` whose expression normalizes to a constant true (`FILTER(true)`,
    ///   `FILTER(1)`, `FILTER(BOUND(?s))` where `?s` is always bound, …);
    /// - an `OPTIONAL` whose right side is empty or never matches (`OPTIONAL {}`,
    ///   `OPTIONAL { … FILTER(false) }`), which returns its left side;
    /// - a `BIND` whose expression has no possible value (`BIND(?unbound AS ?x)`), which
    ///   returns its inner;
    /// - a `MINUS` whose right side never matches, which returns its left side;
    /// - a `LATERAL` with an empty side, which returns the other side;
    /// - an `ORDER BY` with no keys and an `OFFSET 0` with no `LIMIT`, which return their inner.
    ///
    /// Whether most of these erase depends on sparopt's TYPE INFERENCE over the inner pattern,
    /// and neither `normalize_pattern` nor the type inference is public (sparopt 0.3.7; the
    /// only public entry, `optimize_graph_pattern`, also runs `reorder_joins`, the very thing
    /// being bounded). So the walk does not decide: **every wrapper that normalization CAN
    /// erase is counted as erased.** A `GRAPH`, `FILTER`, `BIND`, `ORDER BY` or `OFFSET`/`LIMIT`
    /// passes its inner's operands through to the enclosing join; an `OPTIONAL` or a `MINUS`
    /// passes its LEFT side through, and its right side is a join of its own; a `LATERAL`
    /// passes through the wider of its two sides. Adding wrappers one at a time did not
    /// converge (the three in ledger #1429 were found after the fix for `GRAPH`); this rule
    /// covers every wrapper by construction, including ones nobody has measured.
    ///
    /// Counting a wrapper as erased never UNDER-counts. If the wrapper survives, it is one
    /// operand of the enclosing list and its inner is a list of its own; both are at most what
    /// this walk adds to the enclosing join, because every pattern counts at least one operand
    /// here (an empty group counts one, though it may vanish). The cost is an over-count: two
    /// groups of 20 patterns each closed by a real `FILTER` are counted as one join of 40 and
    /// refused, where the planner orders two joins of 20. Split such a query, or move a
    /// pattern into a sub-`SELECT`.
    ///
    /// Never erased, so one operand each, with a join of their own inside: a sub-`SELECT`
    /// (its `Project`), `DISTINCT`, `REDUCED`, `GROUP BY`, `UNION` (a union keeps its wrapper
    /// even when one branch is empty), `SERVICE`, `VALUES`, and a property path that is not a
    /// sequence (a sequence path `:a/:b/:c` is parsed into one pattern a step).
    ///
    /// Iterative over the join and its erasable wrappers, so a long `OPTIONAL` or `BIND` chain
    /// is a loop, not a recursion.
    fn join(&mut self, pattern: &GraphPattern) -> usize {
        let mut operands = 0;
        let mut todo = vec![pattern];
        while let Some(next) = todo.pop() {
            match next {
                GraphPattern::Bgp { patterns } => {
                    self.nodes += patterns.len();
                    operands += patterns.len().max(1);
                }
                GraphPattern::Join { left, right } => {
                    self.nodes += 1;
                    todo.push(left);
                    todo.push(right);
                }
                GraphPattern::Graph { inner, .. } | GraphPattern::Slice { inner, .. } => {
                    self.nodes += 1;
                    todo.push(inner);
                }
                GraphPattern::Filter { expr, inner } => {
                    self.nodes += 1;
                    self.expression(expr);
                    todo.push(inner);
                }
                GraphPattern::Extend {
                    inner, expression, ..
                } => {
                    self.nodes += 1;
                    self.expression(expression);
                    todo.push(inner);
                }
                GraphPattern::OrderBy { inner, expression } => {
                    self.nodes += 1;
                    for order in expression {
                        match order {
                            OrderExpression::Asc(e) | OrderExpression::Desc(e) => {
                                self.expression(e)
                            }
                        }
                    }
                    todo.push(inner);
                }
                GraphPattern::LeftJoin {
                    left,
                    right,
                    expression,
                } => {
                    self.nodes += 1;
                    todo.push(left);
                    self.pattern(right);
                    if let Some(expression) = expression {
                        self.expression(expression);
                    }
                }
                GraphPattern::Minus { left, right } => {
                    self.nodes += 1;
                    todo.push(left);
                    self.pattern(right);
                }
                GraphPattern::Lateral { left, right } => {
                    self.nodes += 1;
                    let left = self.join(left);
                    let right = self.join(right);
                    operands += left.max(right);
                }
                GraphPattern::Path { path, .. } => {
                    operands += 1;
                    self.path(path);
                }
                GraphPattern::Union { left, right } => {
                    self.nodes += 1;
                    operands += 1;
                    self.pattern(left);
                    self.pattern(right);
                }
                GraphPattern::Group {
                    inner, aggregates, ..
                } => {
                    self.nodes += 1;
                    operands += 1;
                    for (_, aggregate) in aggregates {
                        if let AggregateExpression::FunctionCall { expr, .. } = aggregate {
                            self.expression(expr);
                        }
                    }
                    self.pattern(inner);
                }
                GraphPattern::Service { inner, .. } => {
                    self.nodes += 1;
                    operands += 1;
                    self.pattern(inner);
                }
                GraphPattern::Project { inner, .. }
                | GraphPattern::Distinct { inner }
                | GraphPattern::Reduced { inner } => {
                    self.nodes += 1;
                    operands += 1;
                    self.pattern(inner);
                }
                GraphPattern::Values { .. } => {
                    self.nodes += 1;
                    operands += 1;
                }
            }
        }
        operands
    }

    fn path(&mut self, path: &PropertyPathExpression) {
        self.nodes += 1;
        match path {
            PropertyPathExpression::NamedNode(_)
            | PropertyPathExpression::NegatedPropertySet(_) => {}
            PropertyPathExpression::Reverse(p)
            | PropertyPathExpression::ZeroOrMore(p)
            | PropertyPathExpression::OneOrMore(p)
            | PropertyPathExpression::ZeroOrOne(p) => self.path(p),
            PropertyPathExpression::Sequence(a, b) | PropertyPathExpression::Alternative(a, b) => {
                self.path(a);
                self.path(b);
            }
        }
    }

    fn expression(&mut self, expression: &Expression) {
        match expression {
            Expression::NamedNode(_)
            | Expression::Literal(_)
            | Expression::Variable(_)
            | Expression::Bound(_) => {}
            Expression::In(e, members) => {
                self.nodes += 1;
                self.expression(e);
                for member in members {
                    self.expression(member);
                }
            }
            Expression::Exists(pattern) => {
                self.nodes += 1;
                self.pattern(pattern);
            }
            Expression::Coalesce(args) | Expression::FunctionCall(_, args) => {
                self.nodes += 1;
                for arg in args {
                    self.expression(arg);
                }
            }
            Expression::If(a, b, c) => {
                self.nodes += 1;
                self.expression(a);
                self.expression(b);
                self.expression(c);
            }
            Expression::UnaryPlus(e) | Expression::UnaryMinus(e) | Expression::Not(e) => {
                self.nodes += 1;
                self.expression(e);
            }
            Expression::Or(a, b)
            | Expression::And(a, b)
            | Expression::Equal(a, b)
            | Expression::SameTerm(a, b)
            | Expression::Greater(a, b)
            | Expression::GreaterOrEqual(a, b)
            | Expression::Less(a, b)
            | Expression::LessOrEqual(a, b)
            | Expression::Add(a, b)
            | Expression::Subtract(a, b)
            | Expression::Multiply(a, b)
            | Expression::Divide(a, b) => {
                self.nodes += 1;
                self.expression(a);
                self.expression(b);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// What the runner answers when a read runs past a budget of `ms`, for tests elsewhere in
    /// the crate that reword it.
    pub(crate) fn past_budget_refusal(ms: u64) -> Error {
        timeout(
            Duration::from_millis(ms),
            Phase::Reading,
            Some(DOOR_ARGUMENT),
            None,
        )
    }

    fn counter() -> Arc<Evaluations> {
        Arc::default()
    }

    /// [`super::run`] without the wait it hands back, for the tests about everything else.
    fn run<T, F>(
        text: &str,
        write: bool,
        budget: Duration,
        evaluations: &Arc<Evaluations>,
        admission: Admission,
        writer: Option<&Writer>,
        work: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Deadline) -> Result<T> + Send + 'static,
    {
        super::run(text, write, budget, evaluations, admission, writer, work).0
    }

    #[test]
    fn a_wait_is_noted_in_whole_milliseconds_rounded_up() {
        assert_eq!(whole_ms_up(Duration::ZERO), 0);
        assert_eq!(whole_ms_up(Duration::from_nanos(1)), 1);
        assert_eq!(whole_ms_up(Duration::from_micros(1_000)), 1);
        assert_eq!(whole_ms_up(Duration::from_micros(1_001)), 2);
        assert_eq!(whole_ms_up(Duration::from_millis(120)), 120);
    }

    /// Ledger #4728: the wait handed back with a refusal. A read past its budget that took its
    /// slot on its first look waited 0 (its own evaluation is not a wait), and so did one
    /// refused at once at the cap; one refused for want of a slot waited its budget. Ledger
    /// #5123: only the first of them evaluated anything.
    #[test]
    fn a_refusal_hands_back_what_it_waited() {
        let evaluations = counter();
        let admission = || Admission {
            limits: Limits::only_the_cap(1),
            caller: Caller::Unnamed,
        };
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (err, waited) = super::run(
            "q",
            false,
            Duration::from_millis(50),
            &evaluations,
            admission(),
            None,
            move |_| {
                let _ = held.recv();
                Ok(())
            },
        );
        assert!(matches!(err, Err(Error::OverBudget { .. })), "{err:?}");
        let waited = waited.expect("it went through admission");
        assert_eq!(waited.waited, Duration::ZERO);
        // ★ Ledger #5123: its work began, so it evaluated until its caller was refused.
        let evaluated = waited.evaluated.expect("its work began");
        assert!(
            (Duration::from_millis(40)..Duration::from_millis(1000)).contains(&evaluated),
            "{evaluated:?}"
        );
        let (refused, waited) = super::run(
            "q",
            false,
            Duration::from_secs(5),
            &evaluations,
            admission(),
            None,
            |_| Ok(()),
        );
        assert!(matches!(refused, Err(Error::Unavailable(_))), "{refused:?}");
        assert_eq!(
            waited,
            Some(Timed {
                waited: Duration::ZERO,
                evaluated: None,
            }),
            "refused at once at the cap, before its work began"
        );
        release.send(()).unwrap();
        let wait = Instant::now();
        while evaluations.overdue() != 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }

        // A slot held inside its budget: the next read waits for it, and is refused when none
        // comes free within its 60 ms.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let holder = {
            let evaluations = Arc::clone(&evaluations);
            std::thread::spawn(move || {
                run(
                    "q",
                    false,
                    Duration::from_secs(30),
                    &evaluations,
                    Admission {
                        limits: Limits::only_the_cap(1),
                        caller: Caller::Unnamed,
                    },
                    None,
                    move |_| {
                        let _ = held.recv();
                        Ok(())
                    },
                )
            })
        };
        while evaluations.running() != 1 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        let (refused, waited) = super::run(
            "q",
            false,
            Duration::from_millis(60),
            &evaluations,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            None,
            |_| Ok(()),
        );
        assert!(matches!(refused, Err(Error::Unavailable(_))), "{refused:?}");
        assert_eq!(
            waited,
            Some(Timed {
                waited: Duration::from_millis(60),
                evaluated: None,
            }),
            "no slot: its budget, and no evaluation"
        );
        release.send(()).unwrap();
        holder.join().unwrap().unwrap();
    }

    #[test]
    fn grants_raise_the_budget_and_nothing_lowers_it() {
        let budget = TimeBudget::new(Duration::from_millis(200));
        let held = |grants: &[String]| budget.for_capability(&Capability::scoped(grants.to_vec()));
        assert_eq!(held(&[]), Duration::from_millis(200));
        // A grant below the base is not a way to get less: the base is the floor.
        assert_eq!(held(&[cap_budget(50)]), Duration::from_millis(200));
        assert_eq!(
            held(&[cap_budget(1_000), cap_budget(4_000)]),
            Duration::from_secs(4)
        );
        assert_eq!(held(&[cap_budget(u64::MAX)]), DEFAULT_CEILING);
        // Not a number: not a budget grant.
        assert_eq!(
            held(&["urn:cap:store:budget:forever".to_string()]),
            Duration::from_millis(200)
        );
        assert_eq!(budget.for_capability(&Capability::root()), budget.ceiling());
    }

    #[test]
    fn a_ceiling_below_the_base_lowers_the_base() {
        let budget = TimeBudget::new(Duration::from_secs(30)).with_ceiling(Duration::from_secs(5));
        assert_eq!(budget.base(), Duration::from_secs(5));
        assert_eq!(
            budget.for_capability(&Capability::root()),
            Duration::from_secs(5)
        );
        assert_eq!(TimeBudget::default().with_max_overdue(0).max_overdue(), 1);
    }

    #[test]
    fn an_answer_inside_the_budget_is_returned() {
        let overdue = counter();
        let got = run(
            "q",
            false,
            Duration::from_secs(5),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            None,
            |_| Ok(7),
        )
        .unwrap();
        assert_eq!(got, 7);
        assert_eq!(overdue.overdue(), 0);
    }

    #[test]
    fn past_the_budget_the_caller_is_answered_with_a_timeout_and_the_work_is_told_to_stop() {
        let overdue = counter();
        let start = Instant::now();
        let err = run(
            "q",
            false,
            Duration::from_millis(100),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(4),
                caller: Caller::Unnamed,
            },
            None,
            |deadline| {
                // Cooperative work: stops when told.
                while deadline.check().is_ok() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::OverBudget { detail } if detail.contains("100 ms")),
            "{err}"
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        // The worker sees the token and ends; the count goes back to zero.
        let wait = Instant::now();
        while overdue.overdue() != 0 {
            assert!(
                wait.elapsed() < Duration::from_secs(5),
                "worker never ended"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn work_that_cannot_be_stopped_is_counted_and_caps_new_work() {
        let overdue = counter();
        let (release, held) = std::sync::mpsc::channel::<()>();
        // Ignores the token entirely, like oxigraph's optimizer.
        let err = run(
            "q",
            false,
            Duration::from_millis(50),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            None,
            move |_| {
                let _ = held.recv();
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::OverBudget { .. }));
        assert_eq!(overdue.overdue(), 1);
        let refused = run(
            "q",
            false,
            Duration::from_secs(5),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            None,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(
            matches!(&refused, Error::Unavailable(m) if m.contains("still running")),
            "{refused}"
        );
        release.send(()).unwrap();
        let wait = Instant::now();
        while overdue.overdue() != 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        run(
            "q",
            false,
            Duration::from_secs(5),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            None,
            |_| Ok(()),
        )
        .unwrap();
    }

    /// ★ Ledger #1427: the cap bounds reads IN FLIGHT. Six concurrent reads at a cap of 2
    /// never run more than two at once, and all six are answered: the rest wait for a slot.
    #[test]
    fn reads_in_flight_never_exceed_the_cap_and_the_rest_wait() {
        let evaluations = counter();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let (evaluations, active, peak) = (
                    Arc::clone(&evaluations),
                    Arc::clone(&active),
                    Arc::clone(&peak),
                );
                std::thread::spawn(move || {
                    run(
                        "q",
                        false,
                        Duration::from_secs(10),
                        &evaluations,
                        Admission {
                            limits: Limits::only_the_cap(2),
                            caller: Caller::Unnamed,
                        },
                        None,
                        move |_| {
                            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(50));
                            active.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        },
                    )
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= 2, "{peak:?} at once");
        assert_eq!(evaluations.running(), 0, "every slot was given back");
        assert_eq!(evaluations.overdue(), 0);
    }

    /// A read that waits its whole budget for a slot is refused, transiently, saying why, and
    /// its work never runs.
    #[test]
    fn a_read_that_waits_past_its_budget_for_a_slot_is_refused() {
        let evaluations = counter();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let holder = {
            let evaluations = Arc::clone(&evaluations);
            std::thread::spawn(move || {
                run(
                    "q",
                    false,
                    Duration::from_secs(30),
                    &evaluations,
                    Admission {
                        limits: Limits::only_the_cap(1),
                        caller: Caller::Unnamed,
                    },
                    None,
                    move |_| {
                        let _ = held.recv();
                        Ok(())
                    },
                )
            })
        };
        let wait = Instant::now();
        while evaluations.running() == 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        let ran = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&ran);
        let start = Instant::now();
        let refused = run(
            "q",
            false,
            Duration::from_millis(50),
            &evaluations,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            None,
            move |_| {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(start.elapsed() >= Duration::from_millis(50), "it waited");
        assert!(
            matches!(&refused, Error::Unavailable(m) if m.contains("the most it runs at once is 1")
                && m.contains("50 ms")),
            "{refused}"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0, "the refused work never ran");
        assert_eq!(evaluations.overdue(), 0, "waiting is not overdue");
        release.send(()).unwrap();
        holder.join().unwrap().unwrap();
        assert_eq!(evaluations.running(), 0);
    }

    #[test]
    fn a_commit_after_the_caller_gave_up_does_not_happen() {
        let deadline = Arc::new(Deadline::never());
        let worker_deadline = Arc::clone(&deadline);
        let committed = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&committed);
        let (gave_up, abandoned) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // Noncooperative work tries to commit only after its caller has given up.
            // Start it directly: run() may correctly skip work whose caller times out
            // before the worker starts, dropping the old test's result sender without
            // ever exercising settle(). Neither thread's scheduling controls this test.
            abandoned.recv().unwrap();
            worker_deadline.settle(|| {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        // The timeout path makes abandonment final under this mutex, then cancels the
        // token. Reproduce that transition without racing worker startup against a timer;
        // the timeout and queued-work tests exercise the dispatcher's transition itself.
        *lock(&deadline.state) = State::Abandoned;
        deadline.token.cancel();
        gave_up.send(()).unwrap();
        let outcome = worker.join().unwrap();
        assert!(matches!(outcome, Err(Error::Timeout(m)) if m.contains("Nothing was written")));
        assert_eq!(committed.load(Ordering::SeqCst), 0);
    }

    /// ★ Ledger #1002: who an evaluation counts against. Root and a holder of the reserve
    /// grant are the host; a principal is its own caller; every capability without one is
    /// ONE caller whatever its scopes, so attenuating to another subset buys no new share.
    #[test]
    fn a_caller_is_its_principal_and_every_principal_less_capability_is_one() {
        assert_eq!(Caller::of(&Capability::root()), Caller::Host);
        assert_eq!(
            Caller::of(&Capability::scoped(["urn:cap:store:read", CAP_RESERVE])),
            Caller::Host
        );
        let anonymous = Capability::scoped(["urn:cap:store:read", "urn:x:door"]);
        assert_eq!(Caller::of(&anonymous), Caller::Unnamed);
        assert_eq!(
            Caller::of(&anonymous.attenuate(["urn:cap:store:read"])),
            Caller::Unnamed
        );
        let alice = anonymous
            .with_principal("urn:example:person:alice")
            .unwrap();
        assert_eq!(
            Caller::of(&alice),
            Caller::Named(Arc::from("urn:example:person:alice"))
        );
        // Attenuating the grant away makes an ordinary caller again: it only ever raises.
        let job = Capability::scoped(["urn:cap:store:read", CAP_RESERVE]);
        assert_eq!(
            Caller::of(&job.attenuate(["urn:cap:store:read"])),
            Caller::Unnamed
        );
    }

    /// An overdue UPDATE holds no slot of the cap's, so it counts against its caller's share
    /// and the callers' pool (and refuses them) but never refuses the host's read; and every
    /// caller's entry is gone once its evaluations end.
    #[test]
    fn an_overdue_update_counts_against_its_caller_but_never_refuses_the_hosts_read() {
        let evaluations = counter();
        let writer = Arc::new(Writer::default());
        // Cap 2: reserve 1, so callers share 1 and one caller's share is 1.
        let limits = TimeBudget::default().with_max_overdue(2).limits();
        assert_eq!((limits.reserve, limits.pool(), limits.share), (1, 1, 1));
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let blocker = {
            let (evaluations, writer) = (Arc::clone(&evaluations), Arc::clone(&writer));
            std::thread::spawn(move || {
                run(
                    "q",
                    true,
                    Duration::from_secs(30),
                    &evaluations,
                    Admission {
                        limits,
                        caller: Caller::Host,
                    },
                    Some(&writer),
                    move |_| {
                        hold.recv().unwrap();
                        Ok(())
                    },
                )
            })
        };
        let started = Instant::now();
        while writer.stack().is_none() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        // An anonymous update queues behind the host's and times out: overdue, no slot.
        let queued = run(
            "q",
            true,
            Duration::from_millis(50),
            &evaluations,
            Admission {
                limits,
                caller: Caller::Unnamed,
            },
            Some(&writer),
            |_| Ok(()),
        );
        assert!(matches!(queued, Err(Error::Timeout(_))), "{queued:?}");
        assert_eq!(evaluations.overdue(), 1);
        // The callers' pool is full of it, so another caller is refused at once …
        let bob = Caller::Named(Arc::from("urn:example:person:bob"));
        let refused = run(
            "q",
            false,
            Duration::from_secs(5),
            &evaluations,
            Admission {
                limits,
                caller: bob,
            },
            None,
            |_| Ok(()),
        );
        assert!(
            matches!(&refused, Err(Error::Unavailable(m))
                if m.contains("the most its callers may have together is 1")),
            "{refused:?}"
        );
        // … and the host's read is answered: no slot is held.
        let host = run(
            "q",
            false,
            Duration::from_secs(5),
            &evaluations,
            Admission {
                limits,
                caller: Caller::Host,
            },
            None,
            |_| Ok(7),
        );
        assert_eq!(host, Ok(7));
        release.send(()).unwrap();
        blocker.join().unwrap().unwrap();
        let wait = Instant::now();
        while evaluations.overdue() != 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let counts = evaluations.counts();
        assert!(counts.callers.is_empty(), "{:?}", counts.callers);
        assert_eq!(counts.shared, Tally::default());
        assert_eq!((counts.running, counts.overdue_reads), (0, 0));
    }

    #[test]
    fn a_panic_in_the_work_reaches_the_caller() {
        let overdue = counter();
        let caught = std::panic::catch_unwind(|| {
            let _ = run(
                "q",
                false,
                Duration::from_secs(5),
                &overdue,
                Admission {
                    limits: Limits::only_the_cap(1),
                    caller: Caller::Unnamed,
                },
                None,
                |_| -> Result<()> { panic!("boom") },
            );
        });
        assert!(caught.is_err());
        assert_eq!(overdue.overdue(), 0);
    }

    /// ★ The deterministic half of ledger #1127 (`tests/post_bulk_read.rs` measures the
    /// symptom, whose size depends on luck): every update on one store runs on the SAME
    /// thread, never one spawned for it, so RocksDB's thread-local skiplist generator keeps
    /// advancing across commits. A read still gets a thread of its own.
    #[test]
    fn every_write_on_a_store_runs_on_one_thread() {
        let overdue = counter();
        let writer = Writer::default();
        let on = |write: bool| {
            run(
                "q",
                write,
                Duration::from_secs(5),
                &overdue,
                Admission {
                    limits: Limits::only_the_cap(1),
                    caller: Caller::Unnamed,
                },
                write.then_some(&writer),
                |_| Ok(std::thread::current().id()),
            )
            .unwrap()
        };
        let first = on(true);
        assert_ne!(first, std::thread::current().id());
        for _ in 0..5 {
            assert_eq!(on(true), first, "an update ran on a thread of its own");
        }
        assert_ne!(on(false), first, "a read waited for the writer");
    }

    #[test]
    fn an_update_needing_more_stack_moves_the_writer_to_a_larger_thread() {
        let overdue = counter();
        let writer = Writer::default();
        let write = |text: &str| {
            run(
                text,
                true,
                Duration::from_secs(5),
                &overdue,
                Admission {
                    limits: Limits::only_the_cap(1),
                    caller: Caller::Unnamed,
                },
                Some(&writer),
                |_| Ok(std::thread::current().id()),
            )
            .unwrap()
        };
        let small = write("q");
        let first_stack = writer.stack().unwrap();
        assert!(first_stack >= crate::limits::sparql_stack_size("q"));
        assert!(first_stack.is_power_of_two());
        // Short enough that its rounded-up stack still fits the first thread: same thread.
        assert_eq!(write("qq"), small);
        let long = "q".repeat(64 << 10);
        let large = write(&long);
        assert_ne!(large, small);
        assert!(writer.stack().unwrap() >= crate::limits::sparql_stack_size(&long));
        // And the larger thread serves the smaller updates from then on.
        assert_eq!(write("q"), large);
    }

    #[test]
    fn a_queued_write_whose_caller_gave_up_is_not_run() {
        let overdue = counter();
        let writer = Arc::new(Writer::default());
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let blocker = {
            let (overdue, writer) = (Arc::clone(&overdue), Arc::clone(&writer));
            std::thread::spawn(move || {
                run(
                    "q",
                    true,
                    Duration::from_secs(30),
                    &overdue,
                    Admission {
                        limits: Limits::only_the_cap(4),
                        caller: Caller::Unnamed,
                    },
                    Some(&writer),
                    move |_| {
                        hold.recv().unwrap();
                        Ok(())
                    },
                )
            })
        };
        // Wait until the blocker holds the writer thread.
        let started = Instant::now();
        while writer.stack().is_none() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let ran = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&ran);
        let err = run(
            "q",
            true,
            Duration::from_millis(50),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(4),
                caller: Caller::Unnamed,
            },
            Some(&writer),
            move |_| {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        // ★ Ledger #4504: it never left the queue, so what ran out was a wait on the writes
        // ahead of it, which may clear: `Timeout`, worded as that wait, never `OverBudget`.
        assert!(
            matches!(&err, Error::Timeout(m) if m.contains("Nothing was written")
                && m.contains("waited for the store's writer past its time budget of 50 ms")
                && m.starts_with("Send it again once the writes ahead of it have finished")),
            "{err}"
        );
        assert_eq!(overdue.overdue(), 1);
        release.send(()).unwrap();
        blocker.join().unwrap().unwrap();
        let wait = Instant::now();
        while overdue.overdue() != 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ran.load(Ordering::SeqCst), 0, "an abandoned write was run");
    }

    /// ★ Ledger #4504: an update that holds the write lock when its budget runs out ran its
    /// own evaluation past the budget. Sent again under the same budget it costs the same, so
    /// it is `OverBudget` (never retried, never counted by a breaker), with nothing written.
    #[test]
    fn an_update_evaluating_under_the_write_lock_past_its_budget_is_over_budget() {
        let overdue = counter();
        let writer = Writer::default();
        let writes = Arc::new(WriteLock::default());
        let held = Arc::clone(&writes);
        let err = run(
            "u",
            true,
            Duration::from_millis(50),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(4),
                caller: Caller::Unnamed,
            },
            Some(&writer),
            move |deadline| {
                let _guard = held.lock_for(deadline);
                // Cooperative work under the lock: stops when told.
                while deadline.check().is_ok() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err.class(), ikigai_core::FailureClass::OverBudget, "{err}");
        assert!(
            matches!(&err, Error::OverBudget { detail } if detail.contains("50 ms")
                && detail.contains("This SPARQL update ran past its time budget")
                && detail.contains("Nothing was written")
                && detail.starts_with("Narrow the query")),
            "{err}"
        );
        let wait = Instant::now();
        while overdue.overdue() != 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// ★ Ledger #4504: an update whose job started but is still waiting for the write lock
    /// (a load holds it) has done none of its own work: it is a wait, `Timeout`.
    #[test]
    fn an_update_still_waiting_for_the_write_lock_past_its_budget_is_a_timeout() {
        let overdue = counter();
        let writer = Writer::default();
        let writes = Arc::new(WriteLock::default());
        let load = writes.lock();
        let held = Arc::clone(&writes);
        let err = run(
            "u",
            true,
            Duration::from_millis(50),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(4),
                caller: Caller::Unnamed,
            },
            Some(&writer),
            move |deadline| {
                let _guard = held.lock_for(deadline);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.is_transient(), "{err}");
        assert!(
            matches!(&err, Error::Timeout(m) if m.contains("waited for the store's writer")
                && m.contains("50 ms") && m.contains("Nothing was written")),
            "{err}"
        );
        drop(load);
        let wait = Instant::now();
        while overdue.overdue() != 0 {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn only_a_time_refusal_reads_as_past_the_time_budget() {
        assert!(is_past_time_budget(&past_budget_refusal(5)));
        assert!(!is_past_time_budget(&Error::OverBudget {
            detail: "the dataset exceeds this dump's bound of 10 bytes".into()
        }));
        assert!(!is_past_time_budget(&Error::Timeout(
            "ran past its time budget of 5 ms".into()
        )));
    }

    #[test]
    fn a_panic_in_a_write_reaches_its_caller_and_the_writer_lives_on() {
        let overdue = counter();
        let writer = Writer::default();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run(
                "q",
                true,
                Duration::from_secs(5),
                &overdue,
                Admission {
                    limits: Limits::only_the_cap(1),
                    caller: Caller::Unnamed,
                },
                Some(&writer),
                |_| -> Result<()> { panic!("boom") },
            );
        }));
        assert!(caught.is_err());
        let got = run(
            "q",
            true,
            Duration::from_secs(5),
            &overdue,
            Admission {
                limits: Limits::only_the_cap(1),
                caller: Caller::Unnamed,
            },
            Some(&writer),
            |_| Ok(7),
        )
        .unwrap();
        assert_eq!(got, 7);
        assert_eq!(overdue.overdue(), 0);
    }

    #[test]
    fn review_host_refused_writes_are_bounded_by_the_overdue_cap() {
        let evaluations = Arc::new(Evaluations::default());
        let writer = Writer::default();
        let active = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(WriteLock::default());
        let mut releases = Vec::new();
        let mut outcomes = Vec::new();
        for _ in 0..3 {
            let (release, wait) = std::sync::mpsc::channel();
            releases.push(release);
            let active = Arc::clone(&active);
            let writes = Arc::clone(&writes);
            outcomes.push(run(
                "q",
                true,
                Duration::from_millis(100),
                &evaluations,
                Admission {
                    limits: Limits::only_the_cap(1),
                    caller: Caller::Host,
                },
                Some(&writer),
                move |deadline| {
                    let _guard = writes.lock_for(deadline);
                    active.fetch_add(1, Ordering::SeqCst);
                    let _ = wait.recv_timeout(Duration::from_secs(10));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                },
            ));
        }
        let pinned = active.load(Ordering::SeqCst);
        let overdue = evaluations.overdue();
        for release in releases {
            let _ = release.send(());
        }
        let until = Instant::now() + Duration::from_secs(5);
        while evaluations.overdue() != 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(pinned <= 1, "cap=1 but {pinned} separate writer threads are pinned; overdue={overdue}; answers={outcomes:?}");
    }

    #[test]
    fn a_taken_over_guard_releases_nothing_when_it_drops() {
        let writes = Arc::new(WriteLock::default());
        let first = Deadline::never();
        let old = writes.lock_for(&first);
        *lock(&first.state) = State::Abandoned;
        let next = writes.lock();
        drop(old);
        assert!(writes.holding.lock().unwrap().holder.is_some());
        let (tx, rx) = std::sync::mpsc::channel();
        let other = Arc::clone(&writes);
        let waiter = std::thread::spawn(move || {
            let _guard = other.lock();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(next);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn abandonment_and_commit_are_mutually_exclusive() {
        let deadline = Arc::new(Deadline::never());
        let committing = Arc::clone(&deadline);
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let commit = std::thread::spawn(move || {
            committing.settle(|| {
                entered.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            deadline.state.try_lock().is_err(),
            "commit must retain the state mutex"
        );
        release.send(()).unwrap();
        commit.join().unwrap().unwrap();
        assert!(*lock(&deadline.state) == State::Settled);
        *lock(&deadline.state) = State::Abandoned;
        assert!(matches!(
            deadline.settle::<()>(|| panic!("abandoned commit ran")),
            Err(Error::Timeout(_))
        ));
        assert!(*lock(&deadline.state) == State::Abandoned);
    }

    #[test]
    fn a_replaced_writer_keeps_queued_jobs_in_order_with_their_replies() {
        let writer = Writer::default();
        let (started, started_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        writer
            .submit(
                crate::limits::STACK_BASE,
                Box::new(move || {
                    started.send(std::thread::current().id()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }),
            )
            .unwrap();
        let stuck = started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut answers = Vec::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        for index in 0..20 {
            let (answer, received) = std::sync::mpsc::channel();
            answers.push(received);
            let order = Arc::clone(&order);
            writer
                .submit(
                    crate::limits::STACK_BASE,
                    Box::new(move || {
                        order.lock().unwrap().push(index);
                        answer.send(index).unwrap();
                    }),
                )
                .unwrap();
        }
        writer.replace(&Mutex::new(Some(stuck)));
        for (index, received) in answers.into_iter().enumerate() {
            assert_eq!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                index
            );
        }
        assert_eq!(*order.lock().unwrap(), (0..20).collect::<Vec<_>>());
        release.send(()).unwrap();
    }

    #[test]
    fn a_panicking_guard_releases_the_hold() {
        let writes = WriteLock::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = writes.lock();
            panic!("guard unwind");
        }));
        assert!(result.is_err());
        assert!(writes.holding.lock().unwrap().holder.is_none());
        let _guard = writes.lock();
    }

    /// Queue a job that reports the thread it ran on.
    fn thread_of_next_job(writer: &Writer) -> std::sync::mpsc::Receiver<std::thread::ThreadId> {
        let (answer, received) = std::sync::mpsc::channel();
        writer
            .submit(
                crate::limits::STACK_BASE,
                Box::new(move || answer.send(std::thread::current().id()).unwrap()),
            )
            .unwrap();
        received
    }

    /// One of the two orders `Writer::replace` allows: the write is still running, so its
    /// thread is retired first and never takes another job, before or after the write ends.
    #[test]
    fn a_retired_writer_takes_no_job_after_its_stuck_one() {
        let writer = Writer::default();
        let (started, on) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        writer
            .submit(
                crate::limits::STACK_BASE,
                Box::new(move || {
                    started.send(std::thread::current().id()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }),
            )
            .unwrap();
        let stuck = on.recv_timeout(Duration::from_secs(5)).unwrap();
        let before: Vec<_> = (0..8).map(|_| thread_of_next_job(&writer)).collect();
        writer.replace(&Mutex::new(Some(stuck)));
        release.send(()).unwrap();
        let after: Vec<_> = (0..8).map(|_| thread_of_next_job(&writer)).collect();
        let threads: Vec<_> = before
            .into_iter()
            .chain(after)
            .map(|job| job.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert!(!threads.contains(&stuck), "a retired thread took a job");
        assert!(threads.iter().all(|thread| *thread == threads[0]));
    }

    /// The other order: the write ended before its caller got to `replace`, so the thread is
    /// not stuck and keeps the queue, and no second thread takes jobs beside it.
    #[test]
    fn a_write_that_ended_first_leaves_its_thread_on_the_queue() {
        let writer = Writer::default();
        let first = thread_of_next_job(&writer)
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        writer.replace(&Mutex::new(None));
        for _ in 0..8 {
            let next = thread_of_next_job(&writer)
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            assert_eq!(next, first, "a thread that was not stuck was replaced");
        }
    }

    /// An update under `limits` for the host, whose work ends when `wait` hears or closes.
    fn host_update(
        text: &str,
        budget: Duration,
        evaluations: &Arc<Evaluations>,
        writer: &Writer,
        limits: Limits,
        wait: std::sync::mpsc::Receiver<()>,
    ) -> Result<std::thread::ThreadId> {
        run(
            text,
            true,
            budget,
            evaluations,
            Admission {
                limits,
                caller: Caller::Host,
            },
            Some(writer),
            move |_| {
                let _ = wait.recv_timeout(Duration::from_secs(10));
                Ok(std::thread::current().id())
            },
        )
    }

    /// ★ At the cap the host's next update is refused in plain words, before it starts, and
    /// writes are served again as soon as the pinned one ends.
    #[test]
    fn a_write_at_the_writer_cap_is_refused_naming_the_cap_and_the_writer_recovers() {
        let evaluations = counter();
        let writer = Writer::default();
        let limits = Limits::only_the_cap(1);
        let short = Duration::from_millis(100);
        let (release, wait) = std::sync::mpsc::channel();
        let pinned = host_update("q", short, &evaluations, &writer, limits, wait);
        assert!(matches!(pinned, Err(Error::Timeout(_))), "{pinned:?}");
        let ran = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&ran);
        let refused = run(
            "q",
            true,
            Duration::from_secs(5),
            &evaluations,
            Admission {
                limits,
                caller: Caller::Host,
            },
            Some(&writer),
            move |_| {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        let Err(Error::Unavailable(message)) = &refused else {
            panic!("{refused:?}");
        };
        for words in [
            "Retry shortly. 1 SPARQL updates",
            "still running",
            "the most it allows is 1",
            "Nothing was written.",
            "The cap of 1 was set by the host",
            "TimeBudget::with_max_overdue",
        ] {
            assert!(message.contains(words), "{words}: {message}");
        }
        assert_eq!(ran.load(Ordering::SeqCst), 0, "a refused update ran");
        release.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while evaluations.overdue() != 0 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        let (closed, wait) = std::sync::mpsc::channel();
        drop(closed);
        let next = host_update(
            "q",
            Duration::from_secs(5),
            &evaluations,
            &writer,
            limits,
            wait,
        );
        assert!(next.is_ok(), "{next:?}");
        let counts = evaluations.counts();
        assert_eq!((counts.writes, counts.overdue_writes), (0, 0));
    }

    /// A write admitted while the writer was healthy, whose turn comes after the write ahead of
    /// it was refused and pinned: the check is at its start, so it does not become a second one.
    #[test]
    fn a_write_queued_before_the_cap_filled_is_refused_at_its_turn() {
        let evaluations = counter();
        let writer = Arc::new(Writer::default());
        let limits = Limits::only_the_cap(1);
        let (release, wait) = std::sync::mpsc::channel();
        let first = {
            let (evaluations, writer) = (Arc::clone(&evaluations), Arc::clone(&writer));
            std::thread::spawn(move || {
                host_update(
                    "q",
                    Duration::from_millis(200),
                    &evaluations,
                    &writer,
                    limits,
                    wait,
                )
            })
        };
        let until = Instant::now() + Duration::from_secs(5);
        while evaluations.counts().writes != 1 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        let (_held, wait) = std::sync::mpsc::channel();
        let queued = host_update(
            "q",
            Duration::from_secs(5),
            &evaluations,
            &writer,
            limits,
            wait,
        );
        assert!(
            matches!(&queued, Err(Error::Unavailable(m)) if m.contains("the most it allows is 1")),
            "{queued:?}"
        );
        assert_eq!(evaluations.counts().writes, 1, "a second write ran");
        assert!(matches!(first.join().unwrap(), Err(Error::Timeout(_))));
        release.send(()).unwrap();
    }

    /// The one way two healthy writes overlap is a move to a larger stack: at a cap of 1 the
    /// larger one waits for the first, and is not refused, since nothing is overdue.
    #[test]
    fn a_write_on_a_larger_stack_waits_for_a_healthy_one_at_the_cap() {
        let evaluations = counter();
        let writer = Arc::new(Writer::default());
        let limits = Limits::only_the_cap(1);
        let (release, wait) = std::sync::mpsc::channel();
        let first = {
            let (evaluations, writer) = (Arc::clone(&evaluations), Arc::clone(&writer));
            std::thread::spawn(move || {
                host_update(
                    "q",
                    Duration::from_secs(30),
                    &evaluations,
                    &writer,
                    limits,
                    wait,
                )
            })
        };
        let until = Instant::now() + Duration::from_secs(5);
        while evaluations.counts().writes != 1 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        let ran = Arc::new(AtomicUsize::new(0));
        let larger = {
            let (evaluations, writer, seen) = (
                Arc::clone(&evaluations),
                Arc::clone(&writer),
                Arc::clone(&ran),
            );
            std::thread::spawn(move || {
                run(
                    &"q".repeat(64 << 10),
                    true,
                    Duration::from_secs(30),
                    &evaluations,
                    Admission {
                        limits,
                        caller: Caller::Host,
                    },
                    Some(&writer),
                    move |_| {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                )
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "two writes ran at a cap of 1"
        );
        release.send(()).unwrap();
        assert!(first.join().unwrap().is_ok());
        assert_eq!(larger.join().unwrap(), Ok(()));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn answer_grants_are_monotone_and_clamped() {
        let budget = AnswerBudget::default();
        let held = |grants: &[String]| budget.for_capability(&Capability::scoped(grants.to_vec()));
        assert_eq!(held(&[]), AnswerBound::DEFAULT);
        // A grant below the base is not a way to get less.
        assert_eq!(held(&[cap_answer(10)]).rows(), DEFAULT_MAX_ROWS);
        assert_eq!(
            held(&[cap_answer(200_000), cap_answer(400_000)]).rows(),
            400_000
        );
        assert_eq!(held(&[cap_answer(u64::MAX)]).rows(), CEILING_MAX_ROWS);
        assert_eq!(
            held(&[cap_answer_bytes(u64::MAX)]).bytes(),
            CEILING_MAX_BYTES
        );
        // A byte grant raises bytes and nothing else.
        assert_eq!(held(&[cap_answer_bytes(u64::MAX)]).rows(), DEFAULT_MAX_ROWS);
        // Not a number: not a grant.
        assert_eq!(
            held(&[
                "urn:cap:store:answer:all".to_string(),
                "urn:cap:store:answer:bytes:lots".to_string()
            ]),
            AnswerBound::DEFAULT
        );
        assert_eq!(
            budget.for_capability(&Capability::root()),
            AnswerBound::CEILING
        );
        let tight = AnswerBudget::new(AnswerBound::new(500_000, 1 << 30).unwrap())
            .with_ceiling(AnswerBound::new(1_000, 1 << 20).unwrap());
        assert_eq!(tight.base(), AnswerBound::new(1_000, 1 << 20).unwrap());
    }

    #[test]
    fn the_shared_constants_and_wording_are_the_contracts() {
        // Ledger #970: shared answer bounds; refusal wording is maintained here.
        assert_eq!(DEFAULT_MAX_ROWS, 100_000);
        assert_eq!(DEFAULT_MAX_BYTES, 16 * 1024 * 1024);
        assert_eq!(CEILING_MAX_ROWS, 10_000_000);
        assert_eq!(CEILING_MAX_BYTES, 1024 * 1024 * 1024);
        assert!(!too_large(Measure::Triples, 7)
            .to_string()
            .contains("ledger #"));
        assert!(too_large(Measure::Triples, 7).to_string().contains(
            "Add LIMIT, narrow the query, or ask the host for more: the answer exceeds 7 triples"
        ));
    }

    fn cost(text: &str) -> (usize, usize) {
        let mut cost = Cost::default();
        match spargebra::SparqlParser::new().parse_query(text).unwrap() {
            Query::Select { pattern, .. }
            | Query::Ask { pattern, .. }
            | Query::Describe { pattern, .. }
            | Query::Construct { pattern, .. } => cost.pattern(&pattern),
        }
        (cost.widest_join, cost.nodes)
    }

    fn query(text: &str) -> Result<()> {
        check_query(
            &spargebra::SparqlParser::new().parse_query(text).unwrap(),
            "query",
        )
    }

    fn patterns(n: usize) -> String {
        (0..n).map(|i| format!("?s <urn:p> ?o{i} . ")).collect()
    }

    #[test]
    fn a_join_counts_its_patterns_its_path_steps_and_its_nested_groups() {
        assert_eq!(cost("SELECT * WHERE { ?s ?p ?o }").0, 1);
        assert_eq!(
            cost(&format!("SELECT * WHERE {{ {} }}", patterns(10))).0,
            10
        );
        // A sequence path is parsed into one pattern a step.
        assert_eq!(
            cost("SELECT * WHERE { ?s <urn:a>/<urn:b>/<urn:c> ?o }").0,
            3
        );
        // Nested groups are flattened into one join, as the planner flattens them.
        let nested = format!(
            "SELECT * WHERE {{ {{ {} }} {{ {} }} {{ SELECT * {{ ?x ?y ?z }} }} }}",
            patterns(5),
            patterns(6)
        );
        assert_eq!(cost(&nested).0, 5 + 6 + 1);
        // OPTIONAL and UNION are separate joins: each side is bounded on its own.
        let split = format!(
            "SELECT * WHERE {{ {} OPTIONAL {{ {} }} }}",
            patterns(30),
            patterns(30)
        );
        assert_eq!(cost(&split).0, 30);
    }

    /// `blocks` groups of `per_block` patterns side by side in one group, each group closed
    /// by `wrap` (with `{b}` replaced by the block's number). The shapes of ledger #1429.
    fn wrapped_blocks(blocks: usize, per_block: usize, wrap: &str) -> String {
        let body: String = (0..blocks)
            .map(|b| {
                let inner: String = (0..per_block)
                    .map(|i| format!("?s <urn:p> ?o{b}_{i} . "))
                    .collect();
                format!("{{ {inner} {} }} ", wrap.replace("{b}", &b.to_string()))
            })
            .collect();
        format!("SELECT * WHERE {{ {body} }}")
    }

    /// Every wrapper sparopt's normalization can ERASE before it reorders joins (ledger #1429),
    /// each the way it is erased: a constant-true filter is dropped, a filter whose value is
    /// decided by the inner's variable types becomes constant, an empty or never-matching
    /// OPTIONAL returns its left side, a BIND of an unbound variable returns its inner, a
    /// never-matching MINUS returns its left side, an empty LATERAL returns its left side.
    const ERASED: [&str; 9] = [
        "FILTER(true)",
        "FILTER(1)",
        "FILTER(!false)",
        "FILTER(BOUND(?s))",
        "OPTIONAL {}",
        "OPTIONAL { ?a{b} ?p{b} ?c{b} FILTER(false) }",
        "BIND(?unbound{b} AS ?x{b})",
        "MINUS { ?a{b} ?p{b} ?c{b} FILTER(false) }",
        "LATERAL {}",
    ];

    #[test]
    fn a_wrapper_the_planner_can_erase_does_not_reset_the_join_count() {
        // Measured in ikigai-sparql 0.2.3 (release, empty store): six blocks of 31 under
        // FILTER(true), OPTIONAL {} or BIND(?unbound AS ?x) passed check_query as joins of 31
        // and planned as ONE join of 186, ~4.1 s each, uncancellably. The same shapes passed
        // this store's walk through 0.2.21. They are counted as that join.
        for wrap in ERASED {
            let text = wrapped_blocks(6, 31, wrap);
            assert_eq!(cost(&text).0, 6 * 31, "{wrap}");
            let err = query(&text).unwrap_err();
            assert!(
                matches!(&err, Error::InvalidArgument { name, detail } if name == "query"
                    && detail.contains("MAX_JOIN_OPERANDS")
                    && detail.starts_with("Split the query")
                    && !detail.contains("ledger #")),
                "{wrap}: {err}"
            );
        }
        // Nested erasable wrappers erase all the way down.
        let nested = format!(
            "SELECT * WHERE {{ {{ {{ {{ {} FILTER(true) }} OPTIONAL {{}} }} BIND(?u AS ?x) }} {} }}",
            patterns(20),
            patterns(13)
        );
        assert_eq!(cost(&nested).0, 33);
        assert!(query(&nested).is_err());
    }

    #[test]
    fn wrappers_that_survive_normalization_are_not_over_refused_within_the_bound() {
        // The controls from ledger #1429: a real filter and a sub-SELECT. Within the bound
        // both are admitted, wrapped or not.
        for wrap in [
            "FILTER(?o{b}_0 != 1)",
            "BIND(1 AS ?x{b})",
            "OPTIONAL { ?s <urn:q> ?q{b} }",
        ] {
            let text = wrapped_blocks(2, 16, wrap);
            assert_eq!(cost(&text).0, 32, "{wrap}");
            query(&text).unwrap();
        }
        // A sub-SELECT is a Project, which the planner never erases: one operand, and its own
        // join inside, so six of 31 are seven joins within the bound.
        let subselects: String = (0..6)
            .map(|b| {
                let inner: String = (0..31)
                    .map(|i| format!("?s <urn:p> ?o{b}_{i} . "))
                    .collect();
                format!("{{ SELECT * {{ {inner} }} OFFSET 0 }} ")
            })
            .collect();
        let text = format!("SELECT * WHERE {{ {subselects} }}");
        assert_eq!(cost(&text).0, 31);
        query(&text).unwrap();
        // UNION branches, an OPTIONAL's right side and a MINUS's right side stay joins of
        // their own, under every wrapper.
        let split = format!(
            "SELECT * WHERE {{ {{ {} FILTER(true) }} OPTIONAL {{ {} FILTER(true) }} MINUS {{ {} }} }}",
            patterns(30),
            patterns(30),
            patterns(30)
        );
        assert_eq!(cost(&split).0, 30);
        query(&split).unwrap();
    }

    #[test]
    fn constants_in_values_and_in_lists_cost_nothing() {
        let values = format!(
            "SELECT * WHERE {{ VALUES ?s {{ {} }} ?s ?p ?o }}",
            "<urn:x> ".repeat(5_000)
        );
        assert!(cost(&values).1 < 10);
        let list = format!(
            "SELECT * WHERE {{ ?s ?p ?o FILTER(?o IN ({})) }}",
            vec!["<urn:x>"; 5_000].join(", ")
        );
        assert!(cost(&list).1 < 10);
    }

    /// ★ The public measure IS the check's walk (ledger #1464): at the bound and one past it,
    /// for both bounds, `measure_query` reports the number the check refuses on, and a query
    /// passes exactly when both numbers are within their bounds.
    #[test]
    fn the_public_measure_agrees_with_the_check_at_both_bounds() {
        let parse = |text: &str| spargebra::SparqlParser::new().parse_query(text).unwrap();
        let chain = |terms: usize| format!("SELECT * WHERE {{ FILTER(1{}) }}", "||1".repeat(terms));
        let over_nodes = (0..)
            .map(chain)
            .find(|text| cost(text).1 > MAX_ALGEBRA_NODES)
            .unwrap();
        for text in [
            format!("SELECT * WHERE {{ {} }}", patterns(MAX_JOIN_OPERANDS)),
            format!("SELECT * WHERE {{ {} }}", patterns(MAX_JOIN_OPERANDS + 1)),
            format!(
                "SELECT * WHERE {{ GRAPH ?g {{ {} }} FILTER(true) }}",
                patterns(MAX_JOIN_OPERANDS + 1)
            ),
            over_nodes,
        ] {
            let parsed = parse(&text);
            let measured = measure_query(&parsed);
            assert_eq!(
                (measured.widest_join(), measured.nodes()),
                cost(&text),
                "{text}"
            );
            assert_eq!(
                check_query(&parsed, "query").is_ok(),
                measured.widest_join() <= MAX_JOIN_OPERANDS
                    && measured.nodes() <= MAX_ALGEBRA_NODES,
                "{text}"
            );
        }
        let update = spargebra::SparqlParser::new()
            .parse_update(&format!(
                "DELETE {{ ?s ?p ?o }} WHERE {{ {} }}",
                patterns(MAX_JOIN_OPERANDS + 1)
            ))
            .unwrap();
        assert_eq!(measure_update(&update).widest_join(), MAX_JOIN_OPERANDS + 1);
        assert!(check_update(&update, "content").is_err());
    }

    #[test]
    fn the_algebra_bounds_admit_at_the_bound_and_refuse_one_past_it_by_name() {
        query(&format!(
            "SELECT * WHERE {{ {} }}",
            patterns(MAX_JOIN_OPERANDS)
        ))
        .unwrap();
        let err = query(&format!(
            "SELECT * WHERE {{ {} }}",
            patterns(MAX_JOIN_OPERANDS + 1)
        ))
        .unwrap_err();
        assert!(
            matches!(&err, Error::InvalidArgument { name, detail } if name == "query"
                && detail.contains("MAX_JOIN_OPERANDS")
                && detail.starts_with("Split the query")
                && !detail.contains("ledger #")),
            "{err}"
        );
        // `1||1||…`: n terms are n-1 operators, plus the FILTER and the empty group.
        let chain = |terms: usize| format!("SELECT * WHERE {{ FILTER(1{}) }}", "||1".repeat(terms));
        let (_, nodes) = cost(&chain(0));
        query(&chain(MAX_ALGEBRA_NODES - nodes)).unwrap();
        let err = query(&chain(MAX_ALGEBRA_NODES - nodes + 1)).unwrap_err();
        assert!(err.to_string().contains("MAX_ALGEBRA_NODES"), "{err}");
        assert!(matches!(&err, Error::InvalidArgument { detail, .. }
            if detail.starts_with("Use constants in VALUES") && !detail.contains("ledger #")));
    }

    #[test]
    fn an_update_counts_every_where_clause_toward_one_total() {
        let parse = |text: &str| spargebra::SparqlParser::new().parse_update(text).unwrap();
        let half = MAX_ALGEBRA_NODES / 2 + 1;
        let op = format!(
            "DELETE {{ ?s ?p ?o }} WHERE {{ ?s ?p ?o FILTER({}) }}",
            vec!["?o = 1"; half / 2].join(" || ")
        );
        check_update(&parse(&op), "content").unwrap();
        let err = check_update(&parse(&format!("{op} ; {op} ; {op}")), "content").unwrap_err();
        assert!(err.to_string().contains("MAX_ALGEBRA_NODES"), "{err}");
        // INSERT DATA is flat, however long.
        let data = format!(
            "INSERT DATA {{ {} }}",
            "<urn:s> <urn:p> <urn:o> . ".repeat(10_000)
        );
        check_update(&parse(&data), "content").unwrap();
    }

    // ------------------------------------------------------------ the agent lane (ledger #5078)

    /// Take a slot for `caller` through the real admission path, giving up after a few ms:
    /// `Ok(())` when admitted, the refusal otherwise. Nothing releases it; each test has a
    /// fresh count.
    fn take(evaluations: &Evaluations, limits: &Limits, caller: &Caller) -> Result<()> {
        evaluations
            .reserve(limits, caller, Duration::from_millis(5), None)
            .map(|_| ())
            .map_err(|(refusal, _)| refusal)
    }

    fn named(who: &str) -> Caller {
        Caller::Named(Arc::from(format!("urn:example:person:{who}")))
    }

    fn agent(who: &str) -> Caller {
        Caller::Lane(Some(Arc::from(format!("urn:example:agent:{who}"))))
    }

    /// Cap 6, reserve 1, lane 2: the pool is 3, and the host-set share is 3 so the pool, not
    /// a share, is what fills in the tests that want it full.
    fn lane_limits() -> Limits {
        TimeBudget::default()
            .with_max_overdue(6)
            .with_reserve(1)
            .with_caller_share(3)
            .with_lane(2)
            .unwrap()
            .limits()
    }

    fn pool_refusal(result: Result<()>) -> String {
        match result {
            Err(Error::Unavailable(message)) => {
                assert!(
                    message.contains("its callers may run together"),
                    "{message}"
                );
                message
            }
            other => panic!("expected the pool's refusal, got {other:?}"),
        }
    }

    /// ★ The item's case: page readers hold the whole pool, and an agent's read is admitted
    /// on a lane slot; the refusal the next page reader gets names the lane.
    #[test]
    fn a_lane_holder_is_admitted_on_a_lane_slot_while_non_holders_hold_the_whole_pool() {
        let evaluations = counter();
        let limits = lane_limits();
        assert_eq!((limits.reserve, limits.lane, limits.pool()), (1, 2, 3));
        for who in ["alice", "bob"] {
            take(&evaluations, &limits, &named(who)).unwrap();
        }
        take(&evaluations, &limits, &Caller::Unnamed).unwrap();
        let refused = pool_refusal(take(&evaluations, &limits, &named("carol")));
        assert!(
            refused.contains(
                "is 3 (the cap of 6 less 1 reserved for the host and 2 for the agent lane)"
            ),
            "{refused}"
        );
        assert!(refused.contains(CAP_LANE_AGENT), "{refused}");

        take(&evaluations, &limits, &agent("a")).unwrap();
        let counts = evaluations.counts();
        assert_eq!((counts.running, counts.lane.running), (4, 1));
        assert_eq!(counts.pool_used(&limits).running, 3);
    }

    /// Non-holders never take a lane slot: with the pool full and the whole lane free, they
    /// wait and are refused, and the lane is still free for an agent afterwards. The host's
    /// reserve is untouched by the lane.
    #[test]
    fn non_holders_never_take_a_lane_slot() {
        let evaluations = counter();
        let limits = lane_limits();
        for who in ["alice", "bob", "carol"] {
            take(&evaluations, &limits, &named(who)).unwrap();
        }
        for caller in [named("dave"), Caller::Unnamed, named("alice")] {
            pool_refusal(take(&evaluations, &limits, &caller));
        }
        assert_eq!(evaluations.counts().lane, Tally::default());
        take(&evaluations, &limits, &agent("a")).unwrap();
        take(&evaluations, &limits, &agent("b")).unwrap();
        // Five of six held: the last is the host's reserve, and only the host gets it.
        pool_refusal(take(&evaluations, &limits, &agent("c")));
        take(&evaluations, &limits, &Caller::Host).unwrap();
        assert_eq!(evaluations.running(), 6);
    }

    /// A full lane falls back to the pool, and a lane holder there counts against the pool
    /// like anyone; with both full a holder is refused, naming the pool.
    #[test]
    fn a_full_lane_falls_back_to_the_pool() {
        let evaluations = counter();
        let limits = lane_limits();
        take(&evaluations, &limits, &agent("a")).unwrap();
        take(&evaluations, &limits, &agent("b")).unwrap();
        take(&evaluations, &limits, &agent("c")).unwrap();
        {
            let counts = evaluations.counts();
            assert_eq!(counts.lane.running, 3);
            assert_eq!(
                counts.pool_used(&limits).running,
                1,
                "the third is on the pool"
            );
        }
        take(&evaluations, &limits, &named("alice")).unwrap();
        take(&evaluations, &limits, &named("bob")).unwrap();
        pool_refusal(take(&evaluations, &limits, &named("carol")));
        pool_refusal(take(&evaluations, &limits, &agent("d")));
    }

    /// The lane is a priority on slots, never an exemption from the share: a holder is
    /// bounded by its OWN principal's share with lane slots free, and that share is the one
    /// its principal has without the grant too.
    #[test]
    fn a_lane_holders_own_share_still_binds() {
        let evaluations = counter();
        let limits = TimeBudget::default()
            .with_max_overdue(6)
            .with_reserve(1)
            .with_caller_share(1)
            .with_lane(2)
            .unwrap()
            .limits();
        take(&evaluations, &limits, &agent("a")).unwrap();
        let share = |result: Result<()>| match result {
            Err(Error::Unavailable(message)) => {
                assert!(
                    message.contains("the most one caller may run at once is 1"),
                    "{message}"
                );
                message
            }
            other => panic!("expected the share's refusal, got {other:?}"),
        };
        let refused = share(take(&evaluations, &limits, &agent("a")));
        assert!(refused.contains("<urn:example:agent:a>"), "{refused}");
        assert_eq!(
            evaluations.counts().lane.running,
            1,
            "one lane slot still free"
        );

        // One principal, with and without the grant, is one share.
        let alice = Caller::Lane(Some(Arc::from("urn:example:person:alice")));
        take(&evaluations, &limits, &named("alice")).unwrap();
        share(take(&evaluations, &limits, &alice));
        // And the principal-less share is one share, lane or not.
        take(&evaluations, &limits, &Caller::Unnamed).unwrap();
        share(take(&evaluations, &limits, &Caller::Lane(None)));
    }

    /// A lane holder's slot and overdue place are given back when its evaluation ends,
    /// through the real runner, leaving no tally behind.
    #[test]
    fn a_lane_holders_slot_is_given_back_when_it_ends() {
        let evaluations = counter();
        let limits = lane_limits();
        let answered = run(
            "q",
            false,
            Duration::from_secs(5),
            &evaluations,
            Admission {
                limits,
                caller: agent("a"),
            },
            None,
            |_| Ok(7),
        );
        assert_eq!(answered.unwrap(), 7);
        let counts = evaluations.counts();
        assert_eq!(
            (counts.running, counts.shared, counts.lane),
            (0, Tally::default(), Tally::default())
        );
        assert!(counts.callers.is_empty());
    }

    /// While the lane and the pool are all held by OVERDUE work a holder is refused at once,
    /// as anyone is at a full pool; with a lane slot's work overdue but another lane slot
    /// free, a holder is admitted.
    #[test]
    fn a_lane_holder_is_refused_at_once_only_when_lane_and_pool_are_overdue() {
        let evaluations = counter();
        let limits = lane_limits();
        for caller in [
            agent("a"),
            agent("b"),
            named("alice"),
            named("bob"),
            named("carol"),
        ] {
            take(&evaluations, &limits, &caller).unwrap();
            evaluations.abandoned(&caller, true, false);
        }
        let started = Instant::now();
        match evaluations.reserve(&limits, &agent("c"), Duration::from_secs(60), None) {
            Err((Error::Unavailable(message), waited)) => {
                assert!(
                    message.contains("still running after their callers' time budgets"),
                    "{message}"
                );
                assert_eq!(waited, Duration::ZERO);
            }
            other => panic!("expected a refusal at once, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(30));

        let evaluations = counter();
        take(&evaluations, &limits, &agent("a")).unwrap();
        evaluations.abandoned(&agent("a"), true, false);
        for who in ["alice", "bob", "carol"] {
            take(&evaluations, &limits, &named(who)).unwrap();
            evaluations.abandoned(&named(who), true, false);
        }
        take(&evaluations, &limits, &agent("b")).unwrap();
    }

    /// Lane membership is the EXACT token: no wildcard, family form or neighbor reaches it,
    /// the reserve outranks it, and attenuating it away makes an ordinary caller.
    #[test]
    fn only_the_exact_token_reaches_the_lane() {
        assert_eq!(
            Caller::of(&Capability::scoped([CAP_LANE_AGENT])),
            Caller::Lane(None)
        );
        let principal = Capability::scoped(["urn:cap:store:read", CAP_LANE_AGENT])
            .with_principal("urn:example:agent:a")
            .unwrap();
        assert_eq!(Caller::of(&principal), agent("a"));
        for near in [
            "urn:cap:*",
            "urn:cap:store:*",
            "urn:cap:store:lane:*",
            "urn:cap:store:lane:name:*",
            "urn:cap:store:lane:name:agents",
            "urn:cap:store:lane:agent",
            "urn:cap:store:lane",
        ] {
            assert_eq!(
                Caller::of(&Capability::scoped(["urn:cap:store:read", near])),
                Caller::Unnamed,
                "{near} must not reach the lane"
            );
        }
        assert_eq!(
            Caller::of(&Capability::scoped([CAP_LANE_AGENT, CAP_RESERVE])),
            Caller::Host
        );
        assert_eq!(Caller::of(&Capability::root()), Caller::Host);
        assert_eq!(
            Caller::of(
                &Capability::scoped(["urn:cap:store:read", CAP_LANE_AGENT])
                    .attenuate(["urn:cap:store:read"])
            ),
            Caller::Unnamed
        );
    }

    /// Lane 0, the default, is 0.7.2's admission: the same limits, and a holder of the token
    /// is admitted and refused exactly as the same caller without it, word for word.
    #[test]
    fn lane_zero_is_the_admission_of_0_7_2() {
        for budget in [
            TimeBudget::default(),
            TimeBudget::default().with_max_overdue(4),
            TimeBudget::default()
                .with_max_overdue(8)
                .with_reserve(2)
                .with_caller_share(3),
        ] {
            let (unset, zero) = (budget.limits(), budget.with_lane(0).unwrap().limits());
            assert_eq!(budget, budget.with_lane(0).unwrap());
            for limits in [unset, zero] {
                assert_eq!(limits.lane, 0);
                assert_eq!(limits.pool(), limits.cap.max - limits.reserve);
            }
        }
        let limits = TimeBudget::default()
            .with_max_overdue(4)
            .with_lane(0)
            .unwrap()
            .limits();
        let refusals = |holder: bool| {
            let evaluations = counter();
            let caller = |c: Caller| match (holder, c) {
                (true, Caller::Unnamed) => Caller::Lane(None),
                (_, c) => c,
            };
            // The pool of 3 (share 1): two principals and the principal-less share fill it.
            take(&evaluations, &limits, &named("alice")).unwrap();
            take(&evaluations, &limits, &named("bob")).unwrap();
            let third = take(&evaluations, &limits, &caller(Caller::Unnamed));
            let fourth = take(&evaluations, &limits, &caller(Caller::Unnamed)).unwrap_err();
            let lane = evaluations.counts().lane;
            (third.is_ok(), fourth.to_string(), lane)
        };
        let (with, without) = (refusals(true), refusals(false));
        assert_eq!(with.0, without.0);
        assert_eq!(with.1, without.1, "the same refusal, word for word");
        assert!(!with.1.contains("lane"), "{}", with.1);
        assert_eq!(
            with.2.running, 1,
            "counted as a lane holder, with no lane to use"
        );
    }

    /// The bound `lane <= cap - reserve - 1` is enforced: a larger lane is refused naming the
    /// setting, against the cap and reserve already set. A later, smaller cap is the next
    /// test's.
    #[test]
    fn a_lane_that_leaves_the_pool_no_slot_is_refused() {
        let budget = TimeBudget::default().with_max_overdue(6).with_reserve(1);
        assert_eq!(budget.with_lane(4).unwrap().limits().pool(), 1);
        match budget.with_lane(5) {
            Err(Error::InvalidArgument { name, detail }) => {
                assert_eq!(name, "lane");
                assert!(detail.contains("6 - 1 - 1 = 4"), "{detail}");
                assert!(detail.contains("TimeBudget::with_lane"), "{detail}");
            }
            other => panic!("expected the lane to be refused, got {other:?}"),
        }
        assert!(budget.with_lane(usize::MAX).is_err());
        let one = TimeBudget::default().with_max_overdue(1);
        assert!(
            one.with_lane(1).is_err(),
            "a cap of 1 has no room for a lane"
        );
        assert_eq!(one.with_lane(0).unwrap().lane(), 0);
        // A cap of 2 with the default reserve of 1 leaves one pool slot, and no lane.
        assert!(TimeBudget::default()
            .with_max_overdue(2)
            .with_lane(1)
            .is_err());
    }

    /// The bound holds whatever order the host sets things in (ledger #5078 rework): a lane
    /// set before a smaller cap or a larger reserve is never shrunk; the final configuration
    /// is refused, naming `lane`, by `validate` and by every admission under it.
    #[test]
    fn a_lane_left_too_big_by_a_later_cap_or_reserve_is_refused_not_shrunk() {
        let lane = TimeBudget::default()
            .with_max_overdue(6)
            .with_reserve(1)
            .with_lane(2)
            .unwrap();
        for (late, arithmetic) in [
            (lane.with_max_overdue(3), "3 - 1 - 1 = 1"),
            (lane.with_reserve(4), "6 - 4 - 1 = 1"),
        ] {
            assert_eq!(late.lane(), 2, "the lane is never shrunk");
            let refusals = [
                late.validate().map(|_| ()),
                late.admission_limits().map(|_| ()),
                EvaluationBudget::new(late).run("ASK {}", &Capability::root(), None, |_| Ok(())),
            ];
            for refusal in refusals {
                match refusal {
                    Err(Error::InvalidArgument { name, detail }) => {
                        assert_eq!(name, "lane");
                        assert!(detail.contains(arithmetic), "{detail}");
                        assert!(detail.contains("TimeBudget::with_lane"), "{detail}");
                    }
                    other => panic!("expected the lane to be refused, got {other:?}"),
                }
            }
        }
        // The same order with room to spare is accepted.
        assert!(lane.with_max_overdue(4).validate().is_ok());
        assert!(TimeBudget::default().with_max_overdue(1).validate().is_ok());
    }
}
