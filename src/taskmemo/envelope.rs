//! TaskMemo schema envelope and export/load format.
//!
//! The envelope is JSON with base64-encoded blobs. The export is a stable
//! snapshot up to a journal sequence; loading is only allowed into an empty
//! task directory.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::taskmemo::detailbook::{DetailBook, DetailError, DetailRef, FsDetailBook};
use crate::taskmemo::taskline::{
    FsTaskLine, Journaled, TaskDirLease, TaskEvent, TaskLine, TaskLineError,
    IMPORT_INCOMPLETE_FILE, TASKDIR_LOCK_FILE,
};
use crate::taskmemo::types::ImageSource;
use crate::taskmemo::usage::{project_usage, UsageProjectionError};

pub const SCHEMA_VERSION: u32 = 6;
pub const SUPPORTED_SCHEMA_VERSIONS: &[u32] = &[1, 2, 3, 4, 5, 6];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub schema_version: u32,
    pub payload: TaskMemoPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskMemoPayload {
    /// The last journal sequence included in this snapshot.
    pub snapshot_upto_seq: u64,
    pub taskline: Vec<Journaled>,
    pub manifest: Vec<DetailRef>,
    pub blobs: Vec<BlobEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobEntry {
    pub key: String,
    pub content_b64: String,
    pub bytes: u64,
}

/// Result of loading a TaskMemo into a fresh task directory.
#[derive(Debug)]
pub struct LoadedTaskMemo {
    pub taskline: FsTaskLine,
    pub detailbook: FsDetailBook,
}

#[derive(Debug, Error)]
pub enum EnvelopeError {
    #[error("unsupported schema version: {0}")]
    UnsupportedSchema(u32),

    #[error("task directory is not empty: {0:?}")]
    TaskDirNotEmpty(PathBuf),

    #[error("snapshot seq {snapshot} does not match last journal seq {last}")]
    SnapshotMismatch { snapshot: u64, last: u64 },

    #[error("journal seq must start at 1 and be contiguous; entry {index} has seq {seq}")]
    InvalidJournalSeq { index: usize, seq: u64 },

    #[error("duplicate manifest key: {0}")]
    DuplicateManifestKey(String),

    #[error("journal references a key missing from the manifest: {0}")]
    MissingManifestKey(String),

    #[error("manifest contains a key not referenced by the journal: {0}")]
    UnexpectedManifestKey(String),

    #[error("duplicate blob key: {0}")]
    DuplicateBlobKey(String),

    #[error("missing blob for key: {0}")]
    MissingBlob(String),

    #[error("blob metadata mismatch for key: {0}")]
    BlobMetadataMismatch(String),

    #[error("blob content does not match its key: {0}")]
    BlobHashMismatch(String),

    #[error("base64 decode error: {0}")]
    Base64(#[from] base64::DecodeError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("taskline error: {0}")]
    TaskLine(#[from] TaskLineError),

    #[error("detailbook error: {0}")]
    Detail(#[from] DetailError),

    #[error("model usage projection error: {0}")]
    Usage(#[from] UsageProjectionError),

    #[error("I/O error at {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Envelope {
    pub fn to_json(&self) -> Result<String, EnvelopeError> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn from_json(raw: &str) -> Result<Self, EnvelopeError> {
        Ok(serde_json::from_str(raw)?)
    }
}

/// Export a TaskMemo snapshot.
///
/// `upto_seq` is inclusive. Passing `None` exports the complete journal. The
/// caller is responsible for choosing a stable sequence (for example, an
/// already-observed `EventEnvelope.seq` or the last journal seq after pause).
pub fn export_taskmemo(
    taskline: &impl TaskLine,
    detailbook: &impl DetailBook,
    upto_seq: Option<u64>,
) -> Result<Envelope, EnvelopeError> {
    let all_entries = taskline.replay()?;
    let entries: Vec<Journaled> = match upto_seq {
        Some(seq) => all_entries
            .into_iter()
            .filter(|entry| entry.seq <= seq)
            .collect(),
        None => all_entries,
    };
    let snapshot_upto_seq = entries.last().map(|entry| entry.seq).unwrap_or(0);
    project_usage(&entries)?;

    let mut manifest = Vec::new();
    let mut seen_keys = HashSet::new();
    for entry in &entries {
        match &entry.event {
            TaskEvent::ToolResulted { detail, .. } => {
                if seen_keys.insert(detail.key.clone()) {
                    manifest.push(detail.clone());
                }
            }
            TaskEvent::RunStarted { images, .. } => {
                for image in images {
                    if let ImageSource::Blob { detail, .. } = image {
                        if seen_keys.insert(detail.key.clone()) {
                            manifest.push(detail.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut blobs = Vec::with_capacity(manifest.len());
    for detail in &manifest {
        let content = detailbook.get(&detail.key)?;
        blobs.push(BlobEntry {
            key: detail.key.clone(),
            content_b64: STANDARD.encode(&content),
            bytes: content.len() as u64,
        });
    }

    Ok(Envelope {
        schema_version: SCHEMA_VERSION,
        payload: TaskMemoPayload {
            snapshot_upto_seq,
            taskline: entries,
            manifest,
            blobs,
        },
    })
}

/// Load a TaskMemo into an empty task directory.
///
/// Blobs are written before the journal so the journal never references a
/// missing detail. On failure the directory may be partially initialized;
/// callers should remove it and retry into a fresh directory.
pub fn load_taskmemo(
    taskdir: impl Into<PathBuf>,
    envelope: &Envelope,
) -> Result<LoadedTaskMemo, EnvelopeError> {
    let contents = validate_envelope(envelope)?;
    let payload = &envelope.payload;
    let manifest = collect_manifest(&payload.manifest)?;
    let taskdir = taskdir.into();
    let lease = TaskDirLease::try_acquire(&taskdir)?;
    ensure_empty_dir(&taskdir)?;
    let import_marker = taskdir.join(IMPORT_INCOMPLETE_FILE);
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&import_marker)
        .map_err(|e| io_error(&import_marker, e))?;
    marker.write_all(b"taskmemo import is not complete\n")
        .map_err(|e| io_error(&import_marker, e))?;
    marker.sync_all().map_err(|e| io_error(&import_marker, e))?;
    drop(marker);
    sync_dir(&taskdir)?;
    let mut detailbook = FsDetailBook::new(&taskdir)?;
    for (key, detail) in &manifest {
        let content = contents.get(key).expect("validated blob");
        let stored = detailbook.put(detail.kind, content)?;
        if stored.key != *key {
            return Err(EnvelopeError::BlobHashMismatch(key.clone()));
        }
    }
    let mut taskline = FsTaskLine::new_with_lease(&taskdir, lease)?;
    for (index, entry) in payload.taskline.iter().enumerate() {
        let seq = taskline.append(entry.event.clone())?;
        if seq != entry.seq {
            return Err(EnvelopeError::InvalidJournalSeq { index, seq });
        }
    }
    fs::remove_file(&import_marker).map_err(|e| io_error(&import_marker, e))?;
    sync_dir(&taskdir)?;
    Ok(LoadedTaskMemo { taskline, detailbook })
}

/// Validate an import completely before publishing it to any backend.
pub(crate) fn validate_envelope(
    envelope: &Envelope,
) -> Result<HashMap<String, Vec<u8>>, EnvelopeError> {
    if !SUPPORTED_SCHEMA_VERSIONS.contains(&envelope.schema_version) {
        return Err(EnvelopeError::UnsupportedSchema(envelope.schema_version));
    }

    let payload = &envelope.payload;
    let last_seq = payload.taskline.last().map(|entry| entry.seq).unwrap_or(0);
    if payload.snapshot_upto_seq != last_seq {
        return Err(EnvelopeError::SnapshotMismatch {
            snapshot: payload.snapshot_upto_seq,
            last: last_seq,
        });
    }

    for (index, entry) in payload.taskline.iter().enumerate() {
        let expected = index as u64 + 1;
        if entry.seq != expected {
            return Err(EnvelopeError::InvalidJournalSeq {
                index,
                seq: entry.seq,
            });
        }
    }
    project_usage(&payload.taskline)?;

    let journal_refs = collect_journal_refs(&payload.taskline);
    let manifest = collect_manifest(&payload.manifest)?;
    validate_manifest(&journal_refs, &manifest)?;

    let blobs = collect_blobs(&payload.blobs)?;
    for key in manifest.keys() {
        if !blobs.contains_key(key) {
            return Err(EnvelopeError::MissingBlob(key.clone()));
        }
    }
    for key in blobs.keys() {
        if !manifest.contains_key(key) {
            return Err(EnvelopeError::UnexpectedManifestKey(key.clone()));
        }
    }

    let mut contents = HashMap::with_capacity(blobs.len());
    for (key, blob) in &blobs {
        let content = STANDARD.decode(&blob.content_b64)?;
        if content.len() as u64 != blob.bytes {
            return Err(EnvelopeError::BlobMetadataMismatch(key.clone()));
        }
        if FsDetailBook::key_for(&content) != *key {
            return Err(EnvelopeError::BlobHashMismatch(key.clone()));
        }
        let manifest_ref = manifest
            .get(key)
            .expect("manifest/blob key sets were validated above");
        if manifest_ref.bytes != blob.bytes {
            return Err(EnvelopeError::BlobMetadataMismatch(key.clone()));
        }
        contents.insert(key.clone(), content);
    }

    Ok(contents)
}

fn collect_journal_refs(entries: &[Journaled]) -> HashMap<String, DetailRef> {
    let mut refs = HashMap::new();
    for entry in entries {
        match &entry.event {
            TaskEvent::ToolResulted { detail, .. } => {
                refs.entry(detail.key.clone())
                    .or_insert_with(|| detail.clone());
            }
            TaskEvent::RunStarted { images, .. } => {
                for image in images {
                    if let ImageSource::Blob { detail, .. } = image {
                        refs.entry(detail.key.clone())
                            .or_insert_with(|| detail.clone());
                    }
                }
            }
            _ => {}
        }
    }
    refs
}

fn collect_manifest(manifest: &[DetailRef]) -> Result<HashMap<String, DetailRef>, EnvelopeError> {
    let mut by_key = HashMap::with_capacity(manifest.len());
    for detail in manifest {
        if by_key.insert(detail.key.clone(), detail.clone()).is_some() {
            return Err(EnvelopeError::DuplicateManifestKey(detail.key.clone()));
        }
    }
    Ok(by_key)
}

fn validate_manifest(
    journal_refs: &HashMap<String, DetailRef>,
    manifest: &HashMap<String, DetailRef>,
) -> Result<(), EnvelopeError> {
    for key in journal_refs.keys() {
        if !manifest.contains_key(key) {
            return Err(EnvelopeError::MissingManifestKey(key.clone()));
        }
    }
    for key in manifest.keys() {
        if !journal_refs.contains_key(key) {
            return Err(EnvelopeError::UnexpectedManifestKey(key.clone()));
        }
    }
    Ok(())
}

fn collect_blobs(blobs: &[BlobEntry]) -> Result<HashMap<String, &BlobEntry>, EnvelopeError> {
    let mut by_key = HashMap::with_capacity(blobs.len());
    for blob in blobs {
        if by_key.insert(blob.key.clone(), blob).is_some() {
            return Err(EnvelopeError::DuplicateBlobKey(blob.key.clone()));
        }
    }
    Ok(by_key)
}

fn ensure_empty_dir(dir: &Path) -> Result<(), EnvelopeError> {
    if dir.exists() {
        for entry in fs::read_dir(dir).map_err(|e| io_error(dir, e))? {
            let entry = entry.map_err(|e| io_error(dir, e))?;
            if entry.file_name() != TASKDIR_LOCK_FILE {
                return Err(EnvelopeError::TaskDirNotEmpty(dir.to_path_buf()));
            }
        }
    } else {
        fs::create_dir_all(dir).map_err(|e| io_error(dir, e))?;
    }
    Ok(())
}

fn io_error(path: &Path, source: std::io::Error) -> EnvelopeError {
    EnvelopeError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), EnvelopeError> {
    let file = fs::File::open(dir).map_err(|e| io_error(dir, e))?;
    file.sync_all().map_err(|e| io_error(dir, e))
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), EnvelopeError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Decision, RunStatus};
    use crate::model::ToolCall;
    use crate::taskmemo::detailbook::DetailKind;
    use crate::taskmemo::taskline::TaskView;
    use crate::taskmemo::types::ImageSource;
    use serde_json::json;
    use tempfile::tempdir;

    fn tool_call(call_id: &str) -> ToolCall {
        ToolCall {
            call_id: call_id.to_owned(),
            name: "read_file".to_owned(),
            args: json!({ "path": "a.txt" }),
        }
    }

    fn source_with_detail() -> (tempfile::TempDir, FsTaskLine, FsDetailBook, DetailRef) {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "read".into(),
            images: Vec::new(),
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![tool_call("c1")],
        })
        .unwrap();
        let detail = book.put(DetailKind::FileRead, b"hello").unwrap();
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "c1".into(),
            detail: detail.clone(),
            is_error: false,
            partial: None,
        })
        .unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "done".into(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Done,
            reason: None,
        })
        .unwrap();
        (dir, line, book, detail)
    }

    #[test]
    fn export_load_roundtrip_preserves_journal_and_details() {
        let (_source_dir, line, book, detail) = source_with_detail();
        let envelope = export_taskmemo(&line, &book, None).unwrap();
        let expected_entries = line.replay().unwrap();

        let target = tempdir().unwrap();
        let loaded = load_taskmemo(target.path().join("loaded"), &envelope).unwrap();

        assert_eq!(loaded.taskline.replay().unwrap(), expected_entries);
        assert_eq!(
            loaded.detailbook.get(&detail.key).unwrap(),
            b"hello".to_vec()
        );
        let view = TaskView::from_journal(&loaded.taskline.replay().unwrap());
        assert_eq!(view.status, RunStatus::Done);
        assert_eq!(view.done.as_deref(), Some("done"));
    }

    #[test]
    fn export_can_stop_at_a_stable_sequence() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let envelope = export_taskmemo(&line, &book, Some(1)).unwrap();

        assert_eq!(envelope.payload.snapshot_upto_seq, 1);
        assert_eq!(envelope.payload.taskline.len(), 1);
        assert!(envelope.payload.manifest.is_empty());
        assert!(envelope.payload.blobs.is_empty());

        let target = tempdir().unwrap();
        let loaded = load_taskmemo(target.path().join("loaded"), &envelope).unwrap();
        assert_eq!(loaded.taskline.replay().unwrap().len(), 1);
    }

    #[test]
    fn empty_memo_roundtrips() {
        let source = tempdir().unwrap();
        let line = FsTaskLine::new(source.path()).unwrap();
        let book = FsDetailBook::new(source.path()).unwrap();
        let envelope = export_taskmemo(&line, &book, None).unwrap();

        assert_eq!(envelope.payload.snapshot_upto_seq, 0);
        assert!(envelope.payload.taskline.is_empty());
        let target = tempdir().unwrap();
        let loaded = load_taskmemo(target.path().join("loaded"), &envelope).unwrap();
        assert!(loaded.taskline.replay().unwrap().is_empty());
    }

    #[test]
    fn unsupported_schema_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        envelope.schema_version = SCHEMA_VERSION + 1;

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::UnsupportedSchema(_))
        ));
    }

    #[test]
    fn older_envelope_schemas_remain_loadable() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let envelope = export_taskmemo(&line, &book, None).unwrap();
        assert_eq!(envelope.schema_version, SCHEMA_VERSION);
        let target = tempdir().unwrap();
        for schema_version in 1..SCHEMA_VERSION {
            let mut legacy = envelope.clone();
            legacy.schema_version = schema_version;
            let loaded = load_taskmemo(
                target.path().join(format!("loaded-v{schema_version}")),
                &legacy,
            )
            .unwrap();
            let view = TaskView::from_journal(&loaded.taskline.replay().unwrap());
            assert_eq!(view.status, RunStatus::Done);
            assert_eq!(view.done.as_deref(), Some("done"));
        }
    }

    #[test]
    fn non_empty_target_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let envelope = export_taskmemo(&line, &book, None).unwrap();
        let target = tempdir().unwrap();
        fs::write(target.path().join("blocker"), b"x").unwrap();

        assert!(matches!(
            load_taskmemo(target.path(), &envelope),
            Err(EnvelopeError::TaskDirNotEmpty(_))
        ));
    }

    #[test]
    fn missing_blob_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        envelope.payload.blobs.clear();

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::MissingBlob(_))
        ));
    }

    #[test]
    fn corrupt_blob_hash_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        let blob = &mut envelope.payload.blobs[0];
        let tampered = b"tampered";
        blob.content_b64 = STANDARD.encode(tampered);
        blob.bytes = tampered.len() as u64;

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::BlobHashMismatch(_))
        ));
    }

    #[test]
    fn manifest_size_mismatch_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        envelope.payload.manifest[0].bytes += 1;

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::BlobMetadataMismatch(_))
        ));
    }

    #[test]
    fn duplicate_blob_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        let duplicate = envelope.payload.blobs[0].clone();
        envelope.payload.blobs.push(duplicate);

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::DuplicateBlobKey(_))
        ));
    }

    #[test]
    fn missing_manifest_entry_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        envelope.payload.manifest.clear();

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::MissingManifestKey(_))
        ));
    }

    #[test]
    fn extra_manifest_entry_is_rejected() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let mut envelope = export_taskmemo(&line, &book, None).unwrap();
        envelope.payload.manifest.push(DetailRef {
            key: FsDetailBook::key_for(b"extra"),
            bytes: 5,
            kind: DetailKind::Generic,
        });

        let target = tempdir().unwrap();
        assert!(matches!(
            load_taskmemo(target.path().join("loaded"), &envelope),
            Err(EnvelopeError::UnexpectedManifestKey(_))
        ));
    }

    #[test]
    fn json_format_is_base64_and_roundtrips() {
        let (_source_dir, line, book, _detail) = source_with_detail();
        let envelope = export_taskmemo(&line, &book, None).unwrap();
        let json = envelope.to_json().unwrap();

        assert!(json.contains("content_b64"));
        assert!(!json.contains("\"hello\""));
        let decoded = Envelope::from_json(&json).unwrap();
        assert_eq!(decoded, envelope);
    }

    #[test]
    fn decision_is_serializable_in_journal() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::ConfirmationDecision {
            turn_id: 1,
            call_id: "c1".into(),
            decision: Decision::Approve,
        })
        .unwrap();
        let entries = line.replay().unwrap();
        assert!(matches!(
            entries[0].event,
            TaskEvent::ConfirmationDecision {
                decision: Decision::Approve,
                ..
            }
        ));
    }

    #[test]
    fn export_load_preserves_run_started_images() {
        let source = tempdir().unwrap();
        let mut line = FsTaskLine::new(source.path()).unwrap();
        let mut book = FsDetailBook::new(source.path()).unwrap();
        let image = book.put(DetailKind::Image, b"png-bytes").unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-image".into(),
            goal: "look".into(),
            images: vec![ImageSource::Blob {
                mime: "image/png".into(),
                detail: image.clone(),
            }],
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "done".into(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Done,
            reason: None,
        })
        .unwrap();

        let envelope = export_taskmemo(&line, &book, None).unwrap();
        assert!(envelope
            .payload
            .manifest
            .iter()
            .any(|entry| entry.key == image.key && entry.kind == DetailKind::Image));
        let expected = line.replay().unwrap();

        let target = tempdir().unwrap();
        let loaded = load_taskmemo(target.path().join("loaded"), &envelope).unwrap();
        assert_eq!(loaded.taskline.replay().unwrap(), expected);
        assert_eq!(
            loaded.detailbook.get(&image.key).unwrap(),
            b"png-bytes".to_vec()
        );
    }
}
