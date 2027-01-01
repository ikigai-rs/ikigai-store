//! One slot per open writer, including writers being opened, used or closed.
//! The pool lock protects checkout only. Indexing, committing and joining
//! Tantivy's threads all run outside it.

use super::{ix, GraphIndex, TextIndexes, MERGE_SEGMENT_THRESHOLD, WRITER_BYTES};
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use tantivy::IndexWriter;

#[derive(Default)]
pub(super) struct Writers {
    pool: Mutex<Pool>,
    available: Condvar,
    maintenance: Arc<(Mutex<bool>, Condvar)>,
}

#[derive(Default)]
struct Pool {
    idle: Vec<Idle>,
    busy: HashSet<String>,
    background: usize,
    waiting_writes: usize,
    #[cfg(test)]
    waiting_backgrounds: usize,
    #[cfg(test)]
    peak: usize,
}

struct Idle {
    graph: Arc<GraphIndex>,
    writer: IndexWriter,
    last_write: Instant,
}

/// Dropping a lease returns the writer or releases its reservation on
/// open failure or close. A second user of the same graph waits either way.
pub(super) struct Lease<'a> {
    owner: &'a TextIndexes,
    graph: Arc<GraphIndex>,
    writer: Option<IndexWriter>,
    // Only a flush preserves the timestamp. A write becomes idle on return.
    preserve_idle_since: Option<Instant>,
    background: bool,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let writers = &self.owner.writers;
        let mut pool = writers.pool.lock().expect("text writers");
        pool.busy.remove(&self.graph.graph);
        if self.background {
            pool.background -= 1;
        }
        if let Some(writer) = self.writer.take() {
            pool.idle.push(Idle {
                graph: self.graph.clone(),
                writer,
                last_write: self.preserve_idle_since.unwrap_or_else(Instant::now),
            });
        }
        writers.available.notify_all();
        if pool.busy.len() + pool.idle.len() >= self.owner.enrollment.writer_limit {
            let (flag, changed) = &*writers.maintenance;
            *flag.lock().expect("text maintenance") = true;
            changed.notify_one();
        }
    }
}

impl Lease<'_> {
    pub(super) fn writer(&mut self) -> &mut IndexWriter {
        self.writer.as_mut().expect("open text writer")
    }

    #[cfg(test)]
    pub(super) fn wait_for_merges(mut self) {
        self.writer.take().unwrap().wait_merging_threads().unwrap();
    }

    pub(super) fn close(mut self) {
        let mut writer = self.writer.take().expect("open text writer");
        // The RDF transaction is already durable. On an I/O failure, never
        // serve the old reader as current or leave a slot pinned forever.
        let committed = self.graph.commit(&mut writer);
        // Dropping the writer cancels unfinished merges without joining them.
        drop(writer);
        if committed.is_err() {
            self.owner.mark_stale(&self.graph);
        } else if self
            .graph
            .index
            .searchable_segment_ids()
            .is_ok_and(|ids| ids.len() > MERGE_SEGMENT_THRESHOLD)
        {
            self.owner.queue_compaction(Arc::clone(&self.graph));
        }
    }
}

impl TextIndexes {
    pub(super) fn writer(&self, graph: &Arc<GraphIndex>) -> Result<Lease<'_>, String> {
        Ok(self
            .checkout_kind(graph, true, false)?
            .expect("requested a writer"))
    }

    pub(super) fn background_writer(&self, graph: &Arc<GraphIndex>) -> Result<Lease<'_>, String> {
        Ok(self
            .checkout_kind(graph, true, true)?
            .expect("requested a writer"))
    }

    /// A search can flush a writer, but never creates one or renews its idle time.
    pub(super) fn checkout(
        &self,
        graph: &Arc<GraphIndex>,
        create: bool,
    ) -> Result<Option<Lease<'_>>, String> {
        self.checkout_kind(graph, create, false)
    }

    fn checkout_kind(
        &self,
        graph: &Arc<GraphIndex>,
        create: bool,
        background: bool,
    ) -> Result<Option<Lease<'_>>, String> {
        let mut pool = self.writers.pool.lock().expect("text writers");
        if create && !background {
            pool.waiting_writes += 1;
        }
        if background {
            #[cfg(test)]
            {
                pool.waiting_backgrounds += 1;
            }
            while pool.background >= self.enrollment.writer_limit - 1 || pool.waiting_writes > 0 {
                pool = self.writers.available.wait(pool).expect("text writers");
            }
            #[cfg(test)]
            {
                pool.waiting_backgrounds -= 1;
            }
            // Reserve before evicting: closing an idle writer also occupies a place.
            pool.background += 1;
        }
        loop {
            if background && pool.waiting_writes > 0 {
                pool = self.writers.available.wait(pool).expect("text writers");
                continue;
            }
            if !pool.busy.contains(&graph.graph) {
                if let Some(i) = pool.idle.iter().position(|w| Arc::ptr_eq(&w.graph, graph)) {
                    let mut lease = self.take_idle(&mut pool, i);
                    if background {
                        lease.background = true;
                    }
                    if create && !background {
                        pool.waiting_writes -= 1;
                    }
                    if create {
                        lease.preserve_idle_since = None;
                    }
                    return Ok(Some(lease));
                }
                if !create {
                    // Check while still holding the pool lock. Otherwise a new
                    // write after successful eviction could look like a failure.
                    if graph.pending.load(std::sync::atomic::Ordering::SeqCst) != 0 {
                        return Err(ix(format!(
                            "the index of graph <{}> could not be committed. Retry the search after the index rebuilds",
                            graph.graph
                        )));
                    }
                    return Ok(None);
                }
                if pool.busy.len() + pool.idle.len() < self.enrollment.writer_limit {
                    pool.busy.insert(graph.graph.clone());
                    if create && !background {
                        pool.waiting_writes -= 1;
                    }
                    #[cfg(test)]
                    {
                        pool.peak = pool.peak.max(pool.busy.len() + pool.idle.len());
                    }
                    drop(pool);
                    let mut lease = Lease {
                        owner: self,
                        graph: graph.clone(),
                        writer: None,
                        preserve_idle_since: None,
                        background,
                    };
                    lease.writer = Some(
                        graph
                            .index
                            .writer_with_num_threads(1, WRITER_BYTES)
                            .map_err(ix)?,
                    );
                    return Ok(Some(lease));
                }
                if let Some((i, _)) = pool
                    .idle
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, w)| w.last_write)
                {
                    let victim = self.take_idle(&mut pool, i);
                    drop(pool);
                    victim.close();
                    pool = self.writers.pool.lock().expect("text writers");
                    continue;
                }
            }
            pool = self.writers.available.wait(pool).expect("text writers");
        }
    }

    fn take_idle(&self, pool: &mut Pool, i: usize) -> Lease<'_> {
        let idle = pool.idle.swap_remove(i);
        pool.busy.insert(idle.graph.graph.clone());
        Lease {
            owner: self,
            graph: idle.graph,
            writer: Some(idle.writer),
            preserve_idle_since: Some(idle.last_write),
            background: false,
        }
    }

    pub(super) fn maintenance_signal(&self) -> Arc<(Mutex<bool>, Condvar)> {
        Arc::clone(&self.writers.maintenance)
    }

    pub(super) fn maintain_writers(&self) {
        let mut pool = self.writers.pool.lock().expect("text writers");
        while let Some(i) = if pool.busy.len() + pool.idle.len() >= self.enrollment.writer_limit {
            pool.idle
                .iter()
                .enumerate()
                .min_by_key(|(_, w)| w.last_write)
                .map(|(i, _)| i)
        } else {
            pool.idle
                .iter()
                .position(|w| w.last_write.elapsed() >= self.enrollment.writer_idle)
        } {
            let expired = self.take_idle(&mut pool, i);
            drop(pool);
            expired.close();
            pool = self.writers.pool.lock().expect("text writers");
        }
        let graphs: Vec<_> = pool.idle.iter().map(|w| w.graph.clone()).collect();
        drop(pool);
        for graph in graphs {
            let _ = self.commit(&graph);
        }
    }
}

#[cfg(test)]
impl Writers {
    pub(super) fn wait_for_free_place(&self, limit: usize) {
        let mut pool = self.pool.lock().unwrap();
        while pool.busy.len() + pool.idle.len() >= limit {
            pool = self.available.wait(pool).unwrap();
        }
    }

    pub(super) fn waiting(&self) -> (usize, usize) {
        let pool = self.pool.lock().unwrap();
        (pool.waiting_writes, pool.waiting_backgrounds)
    }

    pub(super) fn peak(&self) -> usize {
        self.pool.lock().unwrap().peak
    }

    pub(super) fn count(&self) -> usize {
        let pool = self.pool.lock().unwrap();
        pool.idle.len() + pool.busy.len()
    }
}
