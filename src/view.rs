//! Derived graph views (ledger #5109): a graph narrowed to the predicates a consumer lists,
//! optionally only for the subjects that hold one membership triple, on a golden thread of
//! its own that only writes touching those predicates cut.
//!
//! # Why
//!
//! A read confined to graph `G` depends on `G`'s thread ([`crate::graph_thread`]), and
//! every write to `G` cuts it. A consumer whose answer depends on a few predicates (the
//! ledger's `next`: status, priority, dependencies of OPEN items) recomputes after every
//! comment and body edit, and that recomputation costs seconds on a large queue. Design:
//! ikigai-core `docs/design/thread-coverage.md`, section 6, option B.
//!
//! # What a view is
//!
//! A [`ViewDefinition`]: a graph, a set of predicate IRIs, and an optional membership rule
//! (a predicate and an IRI value). The membership predicate always counts as listed. The view
//! holds exactly the triples of `G` whose predicate is listed and, with a membership rule,
//! whose subject holds `<subject> <member predicate> <member value>` in `G`.
//!
//! ★ **Defined by the request, never by stored state.** Every read of a view carries its
//! definition (`urn:iki:store:view-select`'s `graph`, `predicates` and `member`), and the
//! store learns a definition the first time it is read, in memory. A restart forgets every
//! definition, and every cache with it, so nothing persisted changes.
//!
//! # Its thread
//!
//! [`view_thread`]: `urn:iki:store:view:graph:{graph}:definition:{digest}`, where `{graph}`
//! is the graph percent-encoded as [`crate::graph_thread`] encodes it and `{digest}` is the
//! first 128 bits of the BLAKE3 hash of the definition's canonical form, in lowercase hex.
//! Two definitions that differ in anything get different threads. A view's answer depends
//! on that thread and on [`crate::UPDATE_THREAD`] and [`crate::LOAD_THREAD`], never on the
//! graph's own thread.
//!
//! # What cuts it
//!
//! `urn:iki:store:graph-update` on `G` cuts the thread of every known view of `G` whose
//! listed predicates the write can touch, at the same two points it cuts `G`'s own thread
//! (before evaluation and after the commit). What a write can touch is read off its text
//! (`written_by`): the predicates of its `INSERT DATA` and `DELETE DATA` quads and of its
//! `DELETE`/`INSERT` templates. A template with a variable predicate, `CLEAR`, `DROP`,
//! `COPY`, `MOVE`, `ADD`, or text that does not parse cannot be classified that cheaply, and
//! cuts every view of `G`: stale is worse than slow. `urn:iki:store:update` and
//! `urn:iki:store:load` cut every view through their own threads.
//!
//! ⚠ **Read off the text, not the committed difference**, because the first cut has to come
//! before anything is applied (see `announce_graph_write` in `src/endpoints.rs`). A cut is
//! a generation bump, so a narrower second cut would buy nothing: a view the first cut
//! reached is already recomputing. The consequence: a write naming a listed predicate cuts
//! the view even when it changes nothing (inserting a triple already there), and a write to
//! a listed predicate of a subject outside the membership cuts it too. Both are slow, never
//! stale.
//!
//! # Bounds
//!
//! The definition is request input. [`MAX_VIEW_PREDICATES`] predicates and
//! [`MAX_VIEW_IRI_BYTES`] bytes per IRI, refused with `InvalidArgument` past them. The store
//! remembers at most [`MAX_VIEWS_PER_GRAPH`] definitions per graph and [`MAX_VIEWS`] in
//! all; a read of a definition past those is answered, but never cached, because a write
//! could not find its thread to cut.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ikigai_core::{Error, Result};
use oxigraph::model::{GraphNameRef, NamedNode, NamedOrBlankNodeRef, QuadRef, Term};
use oxigraph::sparql::QueryResults;
use oxigraph::store::Store;
use spargebra::term::NamedNodePattern;
use spargebra::GraphUpdateOperation;

use crate::budget::Deadline;

/// The most predicates a view definition may list, the membership predicate included.
pub const MAX_VIEW_PREDICATES: usize = 64;

/// The most bytes any one IRI of a view definition (a predicate, the membership predicate or
/// its value) may hold.
pub const MAX_VIEW_IRI_BYTES: usize = 1024;

/// The most view definitions this store remembers for one graph. A read of a further one is
/// answered uncached (see the module docs).
pub const MAX_VIEWS_PER_GRAPH: usize = 32;

/// The most view definitions this store remembers in all.
pub const MAX_VIEWS: usize = 1024;

/// The most triples one view may hold. A larger view is refused: it is materialized in
/// memory for each cold read, and a definition that matches this much is not narrowing the
/// graph. Read the graph itself, list fewer predicates, or add a membership rule.
pub const MAX_VIEW_TRIPLES: usize = 2_000_000;

/// The trace note a view read adds when it answers uncached because the store already
/// remembers as many view definitions as it may ([`MAX_VIEWS_PER_GRAPH`], [`MAX_VIEWS`]).
pub const VIEW_UNTRACKED_NOTE: &str = "uncached-view-untracked";

/// Where every view's thread lives.
pub(crate) const VIEW_THREAD_PREFIX: &str = "urn:iki:store:view:graph:";
/// Between the encoded graph and the digest.
pub(crate) const VIEW_THREAD_INFIX: &str = ":definition:";

/// One view of one graph: see the module docs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewDefinition {
    graph: NamedNode,
    /// Sorted, without repeats, the membership predicate included.
    predicates: BTreeSet<NamedNode>,
    /// `(predicate, value)`: a subject is in the view only while it holds this triple.
    member: Option<(NamedNode, NamedNode)>,
}

impl ViewDefinition {
    /// The definition a view read's arguments spell: `predicates` is one or more IRIs
    /// separated by ASCII whitespace, and `member` (optional) is two, the predicate then the
    /// value. Refused with `InvalidArgument` naming the argument past the bounds.
    pub fn parse(graph: NamedNode, predicates: &str, member: Option<&str>) -> Result<Self> {
        let mut listed = BTreeSet::new();
        let tokens: Vec<&str> = predicates.split_ascii_whitespace().collect();
        if tokens.len() > MAX_VIEW_PREDICATES {
            return Err(too_many(tokens.len()));
        }
        for token in tokens {
            listed.insert(iri("predicates", token)?);
        }
        if listed.is_empty() {
            return Err(Error::InvalidArgument {
                name: "predicates".to_string(),
                detail: "list at least one predicate IRI (several are separated by \
                         whitespace). A view of no predicates would answer every query with \
                         nothing, so the read was refused"
                    .to_string(),
            });
        }
        let member = match member {
            None => None,
            Some(raw) => {
                let parts: Vec<&str> = raw.split_ascii_whitespace().collect();
                let [predicate, value] = parts.as_slice() else {
                    return Err(Error::InvalidArgument {
                        name: "member".to_string(),
                        detail: format!(
                            "give exactly two IRIs separated by whitespace: the membership \
                             predicate, then the IRI a subject must hold under it to be in the \
                             view. This has {}, so the read was refused before anything was \
                             evaluated",
                            parts.len()
                        ),
                    });
                };
                Some((iri("member", predicate)?, iri("member", value)?))
            }
        };
        if let Some((predicate, _)) = &member {
            listed.insert(predicate.clone());
        }
        if listed.len() > MAX_VIEW_PREDICATES {
            return Err(too_many(listed.len()));
        }
        Ok(ViewDefinition {
            graph,
            predicates: listed,
            member,
        })
    }

    /// The graph this view is of.
    pub fn graph(&self) -> &NamedNode {
        &self.graph
    }

    /// The listed predicates, sorted, the membership predicate included.
    pub fn predicates(&self) -> impl Iterator<Item = &NamedNode> {
        self.predicates.iter()
    }

    /// The membership rule, if any.
    pub fn member(&self) -> Option<(&NamedNode, &NamedNode)> {
        self.member.as_ref().map(|(p, v)| (p, v))
    }

    /// The definition's digest: the first 128 bits of BLAKE3 over its canonical form, as 32
    /// lowercase hex digits. The canonical form is one line per part, each IRI in angle
    /// brackets (which no IRI may contain): `graph <G>`, then `member <P> <V>` or `member`,
    /// then `predicate <P>` for each listed predicate, sorted.
    pub fn digest(&self) -> String {
        let mut canonical = format!("graph <{}>\n", self.graph.as_str());
        match &self.member {
            Some((p, v)) => {
                canonical.push_str(&format!("member <{}> <{}>\n", p.as_str(), v.as_str()))
            }
            None => canonical.push_str("member\n"),
        }
        for predicate in &self.predicates {
            canonical.push_str(&format!("predicate <{}>\n", predicate.as_str()));
        }
        let hash = blake3::hash(canonical.as_bytes());
        hash.as_bytes()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// This view's golden thread. See [`view_thread`].
    pub fn thread(&self) -> String {
        let encoded = crate::endpoints::graph_thread(self.graph.as_str());
        let encoded = encoded
            .strip_prefix(crate::endpoints::GRAPH_THREAD_PREFIX)
            .unwrap_or_default();
        format!(
            "{VIEW_THREAD_PREFIX}{encoded}{VIEW_THREAD_INFIX}{}",
            self.digest()
        )
    }

    /// Whether a write that can touch `written` may change this view.
    pub(crate) fn touched_by(&self, written: &Written) -> bool {
        match written {
            Written::Anything => true,
            Written::Predicates(predicates) => {
                predicates.iter().any(|p| self.predicates.contains(p))
            }
        }
    }

    /// The SPARQL SELECT that reads this view's triples out of the store, in one snapshot.
    /// Every IRI was checked by `NamedNode::new`, which admits no `>`, so `<…>` quotes it.
    ///
    /// ★ One `UNION` branch per predicate, each with that predicate as a constant, so every
    /// branch is an index lookup by predicate (or, with a membership rule, by subject and
    /// predicate). `VALUES ?p { … }` joined to `?s ?p ?o` made a cold view read 25.7 ms
    /// against 6.5 ms at 500 open and 12,500 closed items, and 349 ms against 195 ms at
    /// 20,000 and 80,000 (`tests/view_measure.rs`, 2026-12-18).
    fn select(&self) -> String {
        let member = match &self.member {
            Some((p, v)) => format!("?s <{}> <{}> . ", p.as_str(), v.as_str()),
            None => String::new(),
        };
        let branches: Vec<String> = self
            .predicates
            .iter()
            .map(|p| {
                let p = p.as_str();
                format!("{{ {member}?s <{p}> ?o BIND (<{p}> AS ?p) }}")
            })
            .collect();
        format!(
            "SELECT ?s ?p ?o WHERE {{ GRAPH <{}> {{ {} }} }}",
            self.graph.as_str(),
            branches.join(" UNION ")
        )
    }
}

/// The golden thread of the view of `graph` that lists `predicates` and, when given, holds
/// only the subjects with the triple `<subject> <member.0> <member.1>`: what a consumer that
/// caches its own answer over a view can name, and what a view read depends on. Refused,
/// like the read, past the bounds.
///
/// ```
/// let thread = ikigai_store::view_thread(
///     "urn:g/a",
///     &["urn:p:status", "urn:p:priority"],
///     Some(("urn:p:status", "urn:v:open")),
/// )
/// .unwrap();
/// assert!(thread.starts_with("urn:iki:store:view:graph:urn%3Ag%2Fa:definition:"));
/// // The order of the list, and listing the membership predicate, change nothing.
/// assert_eq!(
///     thread,
///     ikigai_store::view_thread(
///         "urn:g/a",
///         &["urn:p:priority"],
///         Some(("urn:p:status", "urn:v:open")),
///     )
///     .unwrap()
/// );
/// ```
pub fn view_thread(
    graph: &str,
    predicates: &[&str],
    member: Option<(&str, &str)>,
) -> Result<String> {
    let graph = iri("graph", graph)?;
    let member = member.map(|(p, v)| format!("{p} {v}"));
    Ok(ViewDefinition::parse(graph, &predicates.join(" "), member.as_deref())?.thread())
}

fn iri(arg: &str, token: &str) -> Result<NamedNode> {
    if token.len() > MAX_VIEW_IRI_BYTES {
        return Err(Error::InvalidArgument {
            name: arg.to_string(),
            detail: format!(
                "use IRIs of at most {MAX_VIEW_IRI_BYTES} bytes each in a view definition \
                 (MAX_VIEW_IRI_BYTES). This one is {} bytes, so the read was refused before \
                 anything was evaluated",
                token.len()
            ),
        });
    }
    NamedNode::new(token).map_err(|e| Error::InvalidArgument {
        name: arg.to_string(),
        detail: format!("`{token}` is not an IRI: {e}"),
    })
}

fn too_many(n: usize) -> Error {
    Error::InvalidArgument {
        name: "predicates".to_string(),
        detail: format!(
            "list at most {MAX_VIEW_PREDICATES} predicates (MAX_VIEW_PREDICATES), the \
             membership predicate included, or read the graph itself through \
             `urn:iki:store:graph-select`. This definition lists {n}, so the read was refused \
             before anything was evaluated"
        ),
    }
}

/// What a write confined to one graph can touch, read off its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Written {
    /// Could not be classified cheaply: every view of the graph.
    Anything,
    /// Only triples with these predicates.
    Predicates(BTreeSet<NamedNode>),
}

/// What the SPARQL UPDATE `text` can touch (see the module docs). Never fails: text that is
/// over the bounds or does not parse is [`Written::Anything`], and the write itself refuses it.
pub(crate) fn written_by(text: &str) -> Written {
    if crate::limits::check_sparql(text, "content").is_err() {
        return Written::Anything;
    }
    let owned = text.to_string();
    crate::limits::on_sparql_stack(text, move || {
        let parsed = spargebra::SparqlParser::new()
            .parse_update(&owned)
            .map_err(|e| Error::Endpoint(e.to_string()))?;
        let mut predicates = BTreeSet::new();
        for operation in &parsed.operations {
            match operation {
                GraphUpdateOperation::InsertData { data } => {
                    predicates.extend(data.iter().map(|q| q.predicate.clone()));
                }
                GraphUpdateOperation::DeleteData { data } => {
                    predicates.extend(data.iter().map(|q| q.predicate.clone()));
                }
                GraphUpdateOperation::DeleteInsert { delete, insert, .. } => {
                    let templates = delete
                        .iter()
                        .map(|t| &t.predicate)
                        .chain(insert.iter().map(|t| &t.predicate));
                    for predicate in templates {
                        match predicate {
                            NamedNodePattern::NamedNode(node) => {
                                predicates.insert(node.clone());
                            }
                            NamedNodePattern::Variable(_) => return Ok(Written::Anything),
                        }
                    }
                }
                // Creates an empty graph: no triple.
                GraphUpdateOperation::Create { .. } => {}
                _ => return Ok(Written::Anything),
            }
        }
        Ok(Written::Predicates(predicates))
    })
    .unwrap_or(Written::Anything)
}

/// The view definitions this store has been asked to read, by graph. In memory only.
#[derive(Debug, Default)]
pub(crate) struct Views {
    known: Mutex<Known>,
}

#[derive(Debug, Default)]
struct Known {
    by_graph: BTreeMap<NamedNode, BTreeSet<Arc<ViewDefinition>>>,
    count: usize,
}

impl Views {
    /// Remember `view`, so every later write to its graph is classified against it. `false`
    /// when the store already remembers as many definitions as it may and this is not one of
    /// them: the read must then not be cached.
    ///
    /// ★ Called BEFORE the view is read. A write that commits after this finds the view and
    /// cuts its thread after its commit; one that committed before it is already in the data
    /// the read sees.
    pub(crate) fn remember(&self, view: &ViewDefinition) -> bool {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let known = &mut *known;
        let of_graph = known.by_graph.entry(view.graph.clone()).or_default();
        if of_graph.contains(view) {
            return true;
        }
        if of_graph.len() >= MAX_VIEWS_PER_GRAPH || known.count >= MAX_VIEWS {
            if of_graph.is_empty() {
                known.by_graph.remove(&view.graph);
            }
            return false;
        }
        of_graph.insert(Arc::new(view.clone()));
        known.count += 1;
        true
    }

    /// The threads of every known view of `graph` that a write touching `written` may change.
    /// `written` is computed only when `graph` has a view at all.
    pub(crate) fn to_cut(
        &self,
        graph: &NamedNode,
        written: impl FnOnce() -> Written,
    ) -> Vec<String> {
        let views: Vec<Arc<ViewDefinition>> = {
            let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
            match known.by_graph.get(graph) {
                Some(views) => views.iter().cloned().collect(),
                None => return Vec::new(),
            }
        };
        let written = written();
        let threads: BTreeSet<String> = views
            .iter()
            .filter(|view| view.touched_by(&written))
            .map(|view| view.thread())
            .collect();
        threads.into_iter().collect()
    }
}

/// The view's triples, read from `store` in one snapshot, as the named graph `G` of a new
/// in-memory store: a query confined to `G` there reads exactly the view.
pub(crate) fn materialize(
    store: &Store,
    view: &ViewDefinition,
    deadline: &Deadline,
) -> Result<Store> {
    let storage = |e: oxigraph::store::StorageError| Error::Endpoint(format!("view: {e}"));
    let memory = Store::new().map_err(storage)?;
    let graph = GraphNameRef::NamedNode(view.graph.as_ref());
    let query = spargebra::SparqlParser::new()
        .parse_query(&view.select())
        .map_err(|e| Error::Endpoint(format!("view: {e}")))?;
    let results = crate::service::evaluator()
        .with_cancellation_token(deadline.token())
        .for_query(query)
        .on_store(store)
        .execute()
        .map_err(|e| Error::Endpoint(format!("view: {e}")))?;
    let QueryResults::Solutions(solutions) = results else {
        return Err(Error::Endpoint(
            "view: the view's read is not a SELECT".to_string(),
        ));
    };
    let mut held = 0usize;
    let mut batch = memory.start_transaction().map_err(storage)?;
    for solution in solutions {
        deadline.check()?;
        let solution = solution.map_err(|e| Error::Endpoint(format!("view: {e}")))?;
        // A stored quad's subject is an IRI or a blank node and its predicate an IRI, so
        // nothing is skipped here in practice.
        let (Some(subject), Some(Term::NamedNode(p)), Some(o)) =
            (solution.get("s"), solution.get("p"), solution.get("o"))
        else {
            continue;
        };
        let subject = match subject {
            Term::NamedNode(n) => NamedOrBlankNodeRef::from(n.as_ref()),
            Term::BlankNode(b) => NamedOrBlankNodeRef::from(b.as_ref()),
            _ => continue,
        };
        held += 1;
        if held > MAX_VIEW_TRIPLES {
            return Err(Error::InvalidArgument {
                name: "predicates".to_string(),
                detail: format!(
                    "list fewer predicates, add a membership rule, or read the graph itself \
                     through `urn:iki:store:graph-select`. This view of <{}> holds more than \
                     {MAX_VIEW_TRIPLES} triples (MAX_VIEW_TRIPLES), the most a read holds in \
                     memory to answer from, so the read was refused, not truncated",
                    view.graph.as_str()
                ),
            });
        }
        batch.insert(QuadRef::new(subject, p.as_ref(), o.as_ref(), graph));
    }
    batch.commit().map_err(storage)?;
    Ok(memory)
}
