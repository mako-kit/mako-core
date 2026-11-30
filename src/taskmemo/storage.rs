//! Shared TaskMemo working set; filesystem and host-persisted storage use the
//! same journal, detail hashes, envelope validation and engine recovery rules.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::detailbook::{DetailBook, DetailError, DetailKind, DetailRef, FsDetailBook};
use super::envelope::{validate_envelope, Envelope, EnvelopeError};
use super::taskline::{FsTaskLine, Journaled, TaskDirLease, TaskEvent, TaskLine, TaskLineError, TaskLineWarning};

/// Atomic durable snapshot commit. A host must compare `expected_seq` inside
/// the same transaction, acknowledge only after commit, and reject conflicts.
/// Native filesystem storage already commits synchronously and needs no hook.
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait Persistence: crate::platform::ThreadBound {
    async fn commit(&self, envelope: &Envelope, expected_seq: u64) -> Result<(), String>;
}

pub(crate) enum JournalStore {
    File(FsTaskLine),
    Memory { entries: Vec<Journaled>, poisoned: bool },
}

impl JournalStore {
    pub(crate) fn memory(envelope: Option<&Envelope>) -> Result<(Self, DetailStore), EnvelopeError> {
        let blobs = match envelope { Some(value) => validate_envelope(value)?, None => HashMap::new() };
        let entries = envelope.map(|value| value.payload.taskline.clone()).unwrap_or_default();
        Ok((Self::Memory { entries, poisoned: false }, DetailStore::Memory(blobs)))
    }
    pub(crate) fn lease(&self) -> Option<Arc<TaskDirLease>> {
        match self { Self::File(value) => Some(value.lease()), Self::Memory { .. } => None }
    }
    pub(crate) fn ensure_healthy(&self) -> Result<(), TaskLineError> {
        match self {
            Self::File(value) => value.ensure_healthy(),
            Self::Memory { poisoned: true, .. } => Err(TaskLineError::PersistenceUnknown { path: PathBuf::from("host-storage"), detail: "host commit failed; reload the last durable snapshot".into() }),
            _ => Ok(()),
        }
    }
    pub(crate) fn poison(&mut self) {
        if let Self::Memory { poisoned, .. } = self { *poisoned = true; }
    }
    pub(crate) fn warnings(&self) -> &[TaskLineWarning] {
        match self { Self::File(value) => value.warnings(), _ => &[] }
    }
    pub(crate) fn next_seq(&self) -> u64 {
        match self { Self::File(value) => value.next_seq(), Self::Memory { entries, .. } => entries.len() as u64 + 1 }
    }
    #[cfg(test)]
    pub(crate) fn inject_append_fault(&mut self, fault: super::taskline::AppendFault) {
        if let Self::File(value) = self { value.inject_append_fault(fault); }
    }
}

impl TaskLine for JournalStore {
    fn append(&mut self, event: TaskEvent) -> Result<u64, TaskLineError> {
        self.ensure_healthy()?;
        match self {
            Self::File(value) => value.append(event),
            Self::Memory { entries, .. } => {
                let seq = entries.len() as u64 + 1;
                entries.push(Journaled { seq, event });
                Ok(seq)
            }
        }
    }
    fn replay(&self) -> Result<Vec<Journaled>, TaskLineError> {
        self.ensure_healthy()?;
        match self { Self::File(value) => value.replay(), Self::Memory { entries, .. } => Ok(entries.clone()) }
    }
}

pub(crate) enum DetailStore {
    File(FsDetailBook),
    Memory(HashMap<String, Vec<u8>>),
}

impl DetailStore {
    pub(crate) fn get_slice_verified(&self, key: &str, offset: u64, limit: usize) -> Result<(Vec<u8>, u64), DetailError> {
        match self {
            Self::File(value) => value.get_slice_verified(key, offset, limit),
            Self::Memory(_) => {
                let content = self.get(key)?;
                let start = usize::try_from(offset).unwrap_or(usize::MAX).min(content.len());
                let end = start.saturating_add(limit).min(content.len());
                Ok((content[start..end].to_vec(), content.len() as u64))
            }
        }
    }
}

impl DetailBook for DetailStore {
    fn put(&mut self, kind: DetailKind, content: &[u8]) -> Result<DetailRef, DetailError> {
        match self {
            Self::File(value) => value.put(kind, content),
            Self::Memory(blobs) => {
                let key = FsDetailBook::key_for(content);
                blobs.entry(key.clone()).or_insert_with(|| content.to_vec());
                Ok(DetailRef { key, bytes: content.len() as u64, kind })
            }
        }
    }
    fn get(&self, key: &str) -> Result<Vec<u8>, DetailError> {
        match self {
            Self::File(value) => value.get(key),
            Self::Memory(blobs) => {
                let content = blobs.get(key).ok_or_else(|| DetailError::NotFound(key.into()))?;
                if FsDetailBook::key_for(content) != key { return Err(DetailError::Corrupt(key.into())); }
                Ok(content.clone())
            }
        }
    }
    fn verify(&self, key: &str) -> Result<(), DetailError> { self.get(key).map(|_| ()) }
}
