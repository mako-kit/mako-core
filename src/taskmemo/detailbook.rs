//! Content-addressed storage for tool results and other raw details.
//!
//! Blobs are immutable once written. The key is the lowercase hex SHA-256 of
//! the content, so identical content is deduplicated and a key doubles as an
//! integrity check.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// The kind of detail stored in the book.
///
/// `FileWrite` and `Generic` are implementation additions for tool outputs
/// that do not fit the original five kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailKind {
    FileRead,
    FileWrite,
    HttpBody,
    ShellOutput,
    Image,
    Rejected,
    ToolError,
    Generic,
}

/// A reference to a detail. TaskLine stores this, never the raw content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailRef {
    /// Lowercase hex SHA-256 of the content.
    pub key: String,
    /// Raw content length in bytes.
    pub bytes: u64,
    /// Semantic kind of the content.
    pub kind: DetailKind,
}

#[derive(Debug, Error)]
pub enum DetailError {
    #[error("invalid detail key: {0}")]
    InvalidKey(String),

    #[error("detail not found: {0}")]
    NotFound(String),

    #[error("detail content does not match its key: {0}")]
    Corrupt(String),

    #[error("detailbook I/O error at {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Storage contract for the DetailBook.
pub trait DetailBook {
    /// Store `content` and return its content-addressed reference.
    fn put(&mut self, kind: DetailKind, content: &[u8]) -> Result<DetailRef, DetailError>;

    /// Read a blob and verify it against its key before returning it.
    fn get(&self, key: &str) -> Result<Vec<u8>, DetailError>;

    /// Verify that the blob exists and its content still matches `key`.
    fn verify(&self, key: &str) -> Result<(), DetailError>;
}

/// Filesystem-backed DetailBook.
///
/// Layout: `<taskdir>/details/<sha256>`.
#[derive(Debug, Clone)]
pub struct FsDetailBook {
    taskdir: PathBuf,
    details_dir: PathBuf,
}

impl FsDetailBook {
    /// Open (and create if necessary) the DetailBook for a task directory.
    pub fn new(taskdir: impl Into<PathBuf>) -> Result<Self, DetailError> {
        let taskdir = taskdir.into();
        let details_dir = taskdir.join("details");
        fs::create_dir_all(&details_dir).map_err(|e| io_error(&details_dir, e))?;
        Ok(Self {
            taskdir,
            details_dir,
        })
    }

    pub fn taskdir(&self) -> &Path {
        &self.taskdir
    }

    pub fn details_dir(&self) -> &Path {
        &self.details_dir
    }

    pub fn key_for(content: &[u8]) -> String {
        hash_content(content)
    }

    /// Verify a blob by streaming its full hash, then read one bounded slice.
    pub fn get_slice_verified(
        &self,
        key: &str,
        offset: u64,
        limit: usize,
    ) -> Result<(Vec<u8>, u64), DetailError> {
        let path = self.blob_path(key)?;
        let mut file = File::open(&path).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                DetailError::NotFound(key.to_owned())
            } else {
                io_error(&path, err)
            }
        })?;
        let total = file.metadata().map_err(|e| io_error(&path, e))?.len();
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer).map_err(|e| io_error(&path, e))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        if hex::encode(hasher.finalize()) != key {
            return Err(DetailError::Corrupt(key.to_owned()));
        }
        let applied = limit.min(total.saturating_sub(offset) as usize);
        file.seek(SeekFrom::Start(offset.min(total)))
            .map_err(|e| io_error(&path, e))?;
        let mut slice = vec![0; applied];
        file.read_exact(&mut slice)
            .map_err(|e| io_error(&path, e))?;
        Ok((slice, total))
    }

    fn blob_path(&self, key: &str) -> Result<PathBuf, DetailError> {
        validate_key(key)?;
        Ok(self.details_dir.join(key))
    }

    fn read_blob(&self, key: &str, path: &Path) -> Result<Vec<u8>, DetailError> {
        match fs::read(path) {
            Ok(content) => Ok(content),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                Err(DetailError::NotFound(key.to_owned()))
            }
            Err(err) => Err(io_error(path, err)),
        }
    }

    fn write_atomic(&self, path: &Path, content: &[u8]) -> Result<(), DetailError> {
        let temp_path = self.temp_path(path);
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .map_err(|e| io_error(&temp_path, e))?;
            file.write_all(content)
                .map_err(|e| io_error(&temp_path, e))?;
            file.sync_all().map_err(|e| io_error(&temp_path, e))?;
            drop(file);

            fs::rename(&temp_path, path).map_err(|e| io_error(path, e))?;
            sync_dir(&self.details_dir)
        })();

        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }

    fn temp_path(&self, path: &Path) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("blob");
        self.details_dir
            .join(format!(".{stem}.{counter}.{nanos}.tmp"))
    }
}

impl DetailBook for FsDetailBook {
    fn put(&mut self, kind: DetailKind, content: &[u8]) -> Result<DetailRef, DetailError> {
        let key = hash_content(content);
        let path = self.blob_path(&key)?;
        let bytes = content.len() as u64;

        if path.exists() {
            match self.verify(&key) {
                Ok(()) => return Ok(DetailRef { key, bytes, kind }),
                Err(DetailError::Corrupt(_)) => {
                    // A previous crash may have left a partial blob. It is safe
                    // to replace it because the key is fully determined by the
                    // content we are about to write.
                    fs::remove_file(&path).map_err(|e| io_error(&path, e))?;
                }
                Err(err) => return Err(err),
            }
        }

        self.write_atomic(&path, content)?;
        Ok(DetailRef { key, bytes, kind })
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, DetailError> {
        let path = self.blob_path(key)?;
        let content = self.read_blob(key, &path)?;
        verify_bytes(key, &content)?;
        Ok(content)
    }

    fn verify(&self, key: &str) -> Result<(), DetailError> {
        let path = self.blob_path(key)?;
        let content = self.read_blob(key, &path)?;
        verify_bytes(key, &content)
    }
}

fn hash_content(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
}

fn verify_bytes(expected: &str, content: &[u8]) -> Result<(), DetailError> {
    let actual = hash_content(content);
    if actual == expected {
        Ok(())
    } else {
        Err(DetailError::Corrupt(expected.to_owned()))
    }
}

fn validate_key(key: &str) -> Result<(), DetailError> {
    let valid = key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if valid {
        Ok(())
    } else {
        Err(DetailError::InvalidKey(key.to_owned()))
    }
}

fn io_error(path: &Path, source: std::io::Error) -> DetailError {
    DetailError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), DetailError> {
    let file = File::open(dir).map_err(|e| io_error(dir, e))?;
    file.sync_all().map_err(|e| io_error(dir, e))
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), DetailError> {
    // Opening a directory as a file is not portable outside Unix; the file
    // itself was still fsynced before rename.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn new_book() -> (tempfile::TempDir, FsDetailBook) {
        let dir = tempdir().expect("tempdir");
        let book = FsDetailBook::new(dir.path()).expect("detailbook");
        (dir, book)
    }

    fn blob_files(book: &FsDetailBook) -> Vec<PathBuf> {
        fs::read_dir(book.details_dir())
            .expect("read details dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|entry| entry.path())
            .collect()
    }

    #[test]
    fn identical_content_is_deduplicated() {
        let (_dir, mut book) = new_book();
        let first = book.put(DetailKind::FileRead, b"same content").unwrap();
        let second = book.put(DetailKind::ShellOutput, b"same content").unwrap();

        assert_eq!(first.key, second.key);
        assert_eq!(first.bytes, second.bytes);
        assert_eq!(blob_files(&book).len(), 1);
        assert_eq!(book.get(&first.key).unwrap(), b"same content".to_vec());
    }

    #[test]
    fn different_content_has_different_keys() {
        let (_dir, mut book) = new_book();
        let first = book.put(DetailKind::Generic, b"one").unwrap();
        let second = book.put(DetailKind::Generic, b"two").unwrap();

        assert_ne!(first.key, second.key);
        assert_eq!(blob_files(&book).len(), 2);
    }

    #[test]
    fn tampering_is_detected_by_get_and_verify() {
        let (_dir, mut book) = new_book();
        let detail = book.put(DetailKind::FileRead, b"original").unwrap();
        let path = book.details_dir().join(&detail.key);
        fs::write(&path, b"tampered").unwrap();

        assert!(matches!(
            book.verify(&detail.key),
            Err(DetailError::Corrupt(_))
        ));
        assert!(matches!(
            book.get(&detail.key),
            Err(DetailError::Corrupt(_))
        ));
    }

    #[test]
    fn put_repairs_a_corrupt_blob() {
        let (_dir, mut book) = new_book();
        let detail = book.put(DetailKind::FileRead, b"original").unwrap();
        let path = book.details_dir().join(&detail.key);
        fs::write(&path, b"tampered").unwrap();

        let repaired = book.put(DetailKind::FileRead, b"original").unwrap();
        assert_eq!(repaired.key, detail.key);
        assert!(book.verify(&detail.key).is_ok());
        assert_eq!(book.get(&detail.key).unwrap(), b"original".to_vec());
    }

    #[test]
    fn empty_content_is_supported() {
        let (_dir, mut book) = new_book();
        let detail = book.put(DetailKind::Generic, b"").unwrap();

        assert_eq!(detail.bytes, 0);
        assert_eq!(detail.key, FsDetailBook::key_for(b""));
        assert_eq!(book.get(&detail.key).unwrap(), Vec::<u8>::new());
        assert!(book.verify(&detail.key).is_ok());
    }

    #[test]
    fn missing_blob_is_reported() {
        let (_dir, book) = new_book();
        let missing = FsDetailBook::key_for(b"never stored");

        assert!(matches!(book.get(&missing), Err(DetailError::NotFound(_))));
        assert!(matches!(
            book.verify(&missing),
            Err(DetailError::NotFound(_))
        ));
    }

    #[test]
    fn invalid_or_traversing_keys_are_rejected() {
        let (_dir, book) = new_book();
        let keys = [
            String::new(),
            "abc".to_owned(),
            "../etc/passwd".to_owned(),
            "A".repeat(64),
            "g".repeat(64),
        ];
        for key in &keys {
            assert!(matches!(book.get(key), Err(DetailError::InvalidKey(_))));
            assert!(matches!(book.verify(key), Err(DetailError::InvalidKey(_))));
        }
    }

    #[test]
    fn no_temporary_files_are_left_behind() {
        let (_dir, mut book) = new_book();
        book.put(DetailKind::Generic, b"atomic").unwrap();

        let has_temp = fs::read_dir(book.details_dir())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!has_temp);
    }

    #[test]
    fn kind_is_preserved_in_the_reference() {
        let (_dir, mut book) = new_book();
        let detail = book.put(DetailKind::ToolError, b"boom").unwrap();
        assert_eq!(detail.kind, DetailKind::ToolError);
    }
}
