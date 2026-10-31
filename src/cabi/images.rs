//! Binary image-input framing for the v8 C ABI entry points.
//!
//! The frame is little-endian and length-prefixed so large base64 payloads
//! never pass through config JSON:
//!
//! ```text
//! u32 count
//! repeat count {
//!   u8  kind          // 0 = path, 1 = inline base64
//!   u16 mime_len
//!   u8[mime_len] mime
//!   u32 data_len
//!   u8[data_len] data
//! }
//! ```

use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use crate::taskmemo::ImageSource;

use super::errors::{CabiError, CabiResult};

/// Upper bound for one decoded image.
pub(crate) const MAX_IMAGE_BYTES_SINGLE: usize = 8 * 1024 * 1024;
/// Upper bound for all decoded images in one input.
pub(crate) const MAX_IMAGE_BYTES_TOTAL: usize = 32 * 1024 * 1024;
/// Upper bound for the number of images in one input.
pub(crate) const MAX_IMAGE_COUNT: usize = 16;

const KIND_PATH: u8 = 0;
const KIND_INLINE: u8 = 1;

/// Decode a v8 image frame into host-input image sources.
///
/// Path records are read directly by the C ABI layer. They are host-provided
/// input, so they deliberately bypass the agent's v4 `read_paths` checks.
pub(crate) fn decode_images(bytes: &[u8]) -> CabiResult<Vec<ImageSource>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }

    let mut cursor = Cursor::new(bytes);
    let count = cursor.u32()? as usize;
    if count > MAX_IMAGE_COUNT {
        return Err(CabiError::invalid(format!(
            "too many images: {count} > {MAX_IMAGE_COUNT}"
        )));
    }

    let mut images = Vec::with_capacity(count);
    let mut total = 0usize;
    for _ in 0..count {
        let kind = cursor.u8()?;
        let mime_len = cursor.u16()? as usize;
        let mime = std::str::from_utf8(cursor.take(mime_len)?)
            .map_err(|_| CabiError::invalid("image mime is not valid UTF-8"))?
            .to_owned();
        let data_len = cursor.u32()? as usize;
        let data = cursor.take(data_len)?;

        let (mime, base64, decoded_len) = match kind {
            KIND_INLINE => {
                if mime.trim().is_empty() {
                    return Err(CabiError::invalid("inline image requires a non-empty mime"));
                }
                let base64 = std::str::from_utf8(data)
                    .map_err(|_| CabiError::invalid("inline image is not valid base64 UTF-8"))?;
                let decoded_len = STANDARD
                    .decode(base64)
                    .map_err(|err| CabiError::invalid(format!("invalid inline base64: {err}")))?
                    .len();
                (mime, base64.to_owned(), decoded_len)
            }
            KIND_PATH => {
                let path = std::str::from_utf8(data)
                    .map_err(|_| CabiError::invalid("image path is not valid UTF-8"))?;
                let path = Path::new(path);
                let metadata = std::fs::metadata(path).map_err(|err| {
                    CabiError::invalid(format!("cannot read image path {path:?}: {err}"))
                })?;
                if !metadata.is_file() {
                    return Err(CabiError::invalid(format!(
                        "image path {path:?} is not a file"
                    )));
                }
                let declared_len = usize::try_from(metadata.len())
                    .map_err(|_| CabiError::invalid("image file is too large"))?;
                if declared_len > MAX_IMAGE_BYTES_SINGLE {
                    return Err(oversized(declared_len));
                }
                let content = std::fs::read(path).map_err(|err| {
                    CabiError::invalid(format!("cannot read image path {path:?}: {err}"))
                })?;
                let mime = if mime.trim().is_empty() {
                    infer_mime(path)?
                } else {
                    mime
                };
                let decoded_len = content.len();
                (mime, STANDARD.encode(content), decoded_len)
            }
            other => {
                return Err(CabiError::invalid(format!(
                    "unknown image record kind {other}; expected 0 (path) or 1 (inline)"
                )))
            }
        };

        if decoded_len > MAX_IMAGE_BYTES_SINGLE {
            return Err(oversized(decoded_len));
        }
        total = total
            .checked_add(decoded_len)
            .ok_or_else(|| CabiError::invalid("image payload size overflow"))?;
        if total > MAX_IMAGE_BYTES_TOTAL {
            return Err(CabiError::invalid(format!(
                "images exceed the total limit: {total} > {MAX_IMAGE_BYTES_TOTAL} bytes"
            )));
        }

        images.push(ImageSource::Inline { mime, base64 });
    }

    if !cursor.is_empty() {
        return Err(CabiError::invalid("trailing bytes after image records"));
    }
    Ok(images)
}

fn oversized(len: usize) -> CabiError {
    CabiError::invalid(format!(
        "image is too large: {len} > {MAX_IMAGE_BYTES_SINGLE} bytes"
    ))
}

fn infer_mime(path: &Path) -> CabiResult<String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => {
            return Err(CabiError::invalid(format!(
                "cannot infer image mime for {path:?}; pass an explicit mime"
            )))
        }
    };
    Ok(mime.to_owned())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn is_empty(&self) -> bool {
        self.offset == self.bytes.len()
    }

    fn take(&mut self, len: usize) -> CabiResult<&'a [u8]> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| CabiError::invalid("image frame length overflow"))?;
        if end > self.bytes.len() {
            return Err(CabiError::invalid("truncated image frame"));
        }
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> CabiResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> CabiResult<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> CabiResult<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(records: &[(u8, &str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        for (kind, mime, data) in records {
            out.push(*kind);
            out.extend_from_slice(&(mime.len() as u16).to_le_bytes());
            out.extend_from_slice(mime.as_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn decodes_inline_and_multiple_records() {
        let bytes = frame(&[
            (KIND_INLINE, "image/png", b"aGVsbG8="),
            (KIND_INLINE, "image/jpeg", b"d29ybGQ="),
        ]);
        let images = decode_images(&bytes).unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(
            images[0],
            ImageSource::Inline {
                mime: "image/png".into(),
                base64: "aGVsbG8=".into()
            }
        );
    }

    #[test]
    fn an_empty_frame_is_no_images() {
        assert!(decode_images(&[]).unwrap().is_empty());
        assert!(decode_images(&frame(&[])).unwrap().is_empty());
    }

    #[test]
    fn rejects_truncated_frames() {
        let bytes = frame(&[(KIND_INLINE, "image/png", b"aGVsbG8=")]);
        assert!(decode_images(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn rejects_unknown_kind_and_bad_base64() {
        assert!(decode_images(&frame(&[(9, "image/png", b"x")])).is_err());
        assert!(decode_images(&frame(&[(KIND_INLINE, "image/png", b"!!!")])).is_err());
    }

    #[test]
    fn rejects_too_many_records() {
        let records: Vec<_> = (0..=MAX_IMAGE_COUNT)
            .map(|_| (KIND_INLINE, "image/png", b"aGVsbG8=".as_slice()))
            .collect();
        assert!(decode_images(&frame(&records)).is_err());
    }

    #[test]
    fn rejects_total_bytes_over_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("total.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_IMAGE_BYTES_SINGLE as u64).unwrap();

        let path = path.to_str().unwrap().to_owned();
        let records: Vec<_> = (0..5).map(|_| (KIND_PATH, "", path.as_bytes())).collect();
        let error = decode_images(&frame(&records)).unwrap_err();
        assert_eq!(error.report(), super::super::errors::MAKO_ERR_INVALID_ARG);
        assert!(super::super::errors::last_error()
            .unwrap()
            .contains("total limit"));
    }
}
