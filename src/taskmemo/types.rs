//! Low-level data contracts shared by TaskMemo, the engine, and model clients.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::taskmemo::detailbook::{DetailKind, DetailRef};

/// A model-requested tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub args: Value,
}

impl ToolCall {
    pub fn new(call_id: impl Into<String>, name: impl Into<String>, args: Value) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            args,
        }
    }
}

/// One piece of a message's content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ContentBlock {
    Text(String),
    Image(ImageSource),
}

/// The single image representation used at every stage.
///
/// The allowed variants differ by stage: host input allows `Url | Inline`,
/// journal entries allow `Url | Blob`, and the model view allows only `Url`
/// (including data URLs produced by the engine).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ImageSource {
    /// Remote URL. Host input accepts only http(s); the model view may also
    /// contain a data URL after the engine dereferences a `Blob`.
    Url(String),
    /// Bare standard base64, without a `data:` prefix. Host input only.
    Inline { mime: String, base64: String },
    /// DetailBook reference. Journal and runtime views only.
    Blob { mime: String, detail: DetailRef },
}

impl ImageSource {
    /// Validate the host/journal form of an image.
    ///
    /// This intentionally rejects `data:` URLs: only the engine may turn a
    /// `Blob` into a data URL for the model view.
    pub fn validate(&self) -> Result<(), ImageError> {
        match self {
            Self::Url(url) => validate_remote_url(url),
            Self::Inline { mime, base64 } => validate_inline(mime, base64),
            Self::Blob { detail, .. } => {
                if detail.kind == DetailKind::Image {
                    Ok(())
                } else {
                    Err(ImageError::NonImageBlobKind)
                }
            }
        }
    }
}

fn validate_remote_url(url: &str) -> Result<(), ImageError> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty() || !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(ImageError::BadUrl(url.to_owned()));
    }
    Ok(())
}

fn validate_inline(mime: &str, base64: &str) -> Result<(), ImageError> {
    let mime = mime.trim();
    if mime.is_empty() || mime.contains(";base64") || base64.starts_with("data:") {
        return Err(ImageError::BadInlineBase64(
            "inline image must use a bare mime and base64 payload".into(),
        ));
    }
    STANDARD
        .decode(base64)
        .map_err(|err| ImageError::BadInlineBase64(err.to_string()))?;
    Ok(())
}

/// Host input for one run.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskInput {
    pub goal: String,
    pub images: Vec<ImageSource>,
}

impl TaskInput {
    pub fn text(goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImageError {
    #[error("host input must not contain Blob images")]
    BlobNotAcceptedFromHost,

    #[error("goal must not be empty")]
    EmptyGoal,

    #[error("image URL must be http(s): {0}")]
    BadUrl(String),

    #[error("invalid inline image: {0}")]
    BadInlineBase64(String),

    #[error("blob detail kind must be Image")]
    NonImageBlobKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LoadError {
    #[error("RunStarted.images must not contain Inline images")]
    InlineInJournal,

    #[error("RunStarted image blob is missing: {0}")]
    MissingImageBlob(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn image_ref(kind: DetailKind) -> DetailRef {
        DetailRef {
            key: "a".repeat(64),
            bytes: 3,
            kind,
        }
    }

    #[test]
    fn remote_urls_are_http_or_https_only() {
        for url in ["http://example.com/a.png", "https://example.com/a.png"] {
            assert!(ImageSource::Url(url.into()).validate().is_ok());
        }
        for url in ["", "data:image/png;base64,AAAA", "ftp://example.com/a.png"] {
            assert!(matches!(
                ImageSource::Url(url.into()).validate(),
                Err(ImageError::BadUrl(_))
            ));
        }
    }

    #[test]
    fn inline_images_use_bare_standard_base64() {
        assert!(ImageSource::Inline {
            mime: "image/png".into(),
            base64: "AAAA".into(),
        }
        .validate()
        .is_ok());

        for (mime, base64) in [
            ("image/png", "data:image/png;base64,AAAA"),
            ("image/png;base64", "AAAA"),
            ("", "AAAA"),
            ("image/png", "not base64"),
        ] {
            assert!(matches!(
                ImageSource::Inline {
                    mime: mime.into(),
                    base64: base64.into(),
                }
                .validate(),
                Err(ImageError::BadInlineBase64(_))
            ));
        }
    }

    #[test]
    fn blobs_must_be_image_details() {
        assert!(ImageSource::Blob {
            mime: "image/png".into(),
            detail: image_ref(DetailKind::Image),
        }
        .validate()
        .is_ok());
        assert!(matches!(
            ImageSource::Blob {
                mime: "image/png".into(),
                detail: image_ref(DetailKind::FileRead),
            }
            .validate(),
            Err(ImageError::NonImageBlobKind)
        ));
    }

    #[test]
    fn image_source_serde_shape_is_stable() {
        assert_eq!(
            serde_json::to_value(ImageSource::Url("https://example.com/a.png".into())).unwrap(),
            json!({ "Url": "https://example.com/a.png" })
        );
        assert_eq!(
            serde_json::to_value(ImageSource::Inline {
                mime: "image/png".into(),
                base64: "AAAA".into(),
            })
            .unwrap(),
            json!({ "Inline": { "mime": "image/png", "base64": "AAAA" } })
        );
        assert_eq!(
            serde_json::to_value(ImageSource::Blob {
                mime: "image/png".into(),
                detail: image_ref(DetailKind::Image),
            })
            .unwrap(),
            json!({
                "Blob": {
                    "mime": "image/png",
                    "detail": { "key": "a".repeat(64), "bytes": 3, "kind": "image" }
                }
            })
        );
    }
}
