//! Exercise Tantivy's drop behavior with a merge stopped inside its output write.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use tantivy::collector::Count;
use tantivy::directory::error::{DeleteError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, FileHandle, RamDirectory, WatchCallback, WatchHandle, WritePtr,
};
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, Schema, TEXT};
use tantivy::{doc, Index, Term};

#[derive(Debug, Default)]
struct Gate {
    armed: bool,
    path: Option<PathBuf>,
    release: bool,
}

#[derive(Clone, Debug, Default)]
struct GatedDirectory {
    inner: RamDirectory,
    gate: Arc<(Mutex<Gate>, Condvar)>,
}

impl Directory for GatedDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        let writer = self.inner.open_write(path)?;
        let (lock, changed) = &*self.gate;
        let mut gate = lock.lock().unwrap();
        if gate.armed {
            gate.armed = false;
            gate.path = Some(path.to_owned());
            changed.notify_all();
            while !gate.release {
                gate = changed.wait(gate).unwrap();
            }
        }
        Ok(writer)
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

#[test]
fn dropping_writer_during_merge_keeps_documents_and_collects_output() {
    let dir = GatedDirectory::default();
    let mut builder = Schema::builder();
    let field = builder.add_text_field("text", TEXT);
    let index = Index::create(dir.clone(), builder.build(), Default::default()).unwrap();
    let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, super::WRITER_BYTES)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for text in ["first", "second"] {
        writer.add_document(doc!(field => text)).unwrap();
        writer.commit().unwrap();
    }
    let ids = index.searchable_segment_ids().unwrap();
    assert_eq!(ids.len(), 2);
    let (lock, changed) = &*dir.gate;
    lock.lock().unwrap().armed = true;
    let merge = writer.merge(&ids);
    let mut gate = lock.lock().unwrap();
    while gate.path.is_none() {
        gate = changed.wait(gate).unwrap();
    }
    let output = gate.path.clone().unwrap();
    drop(gate);
    drop(writer);
    // A new writer can make a commit while the old merge is still stopped.
    let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, super::WRITER_BYTES)
        .unwrap();
    writer.add_document(doc!(field => "third")).unwrap();
    writer.commit().unwrap();
    let mut gate = lock.lock().unwrap();
    gate.release = true;
    changed.notify_all();
    drop(gate);
    assert!(merge.wait().is_err());
    // A later commit performs Tantivy's normal garbage collection.
    writer.commit().unwrap();
    assert!(
        !dir.exists(&output).unwrap(),
        "unfinished merge output remains"
    );
    drop(writer);
    let assert_documents = |index: &Index| {
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), 3);
        for word in ["first", "second", "third"] {
            let term = Term::from_field_text(field, word);
            let query = TermQuery::new(term, IndexRecordOption::Basic);
            assert_eq!(searcher.search(&query, &Count).unwrap(), 1);
        }
    };
    assert_documents(&index);
    drop(index);
    let reopened = Index::open(dir).unwrap();
    assert_documents(&reopened);
}
