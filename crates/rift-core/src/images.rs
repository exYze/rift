//! Image attachments for vision models: media type by extension and base64
//! data-URL encoding. One implementation shared by the TUI (@-mentioned
//! paths, pasted paths, clipboard screenshots) and the agent (`read` opening
//! an image file).
//!
//! The neutral wire form is always a `data:<mime>;base64,<data>` URL — each
//! provider translates it to its own shape (see `rift_provider::parse_data_url`).

use std::path::Path;

/// Cap on a single attachment. Beyond this a stray screenshot dump would ride
/// in every request and every session save; 10 MB covers full-screen PNGs.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Image media type by file extension; None = not an image we attach.
pub fn media_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// Reject network and device prefixes before any filesystem operation.
pub fn is_network_path(path: &Path) -> bool {
    let text = path.as_os_str().as_encoded_bytes();
    matches!(text, [b'/' | b'\\', b'/' | b'\\', ..])
}

/// Read an image file into a data URL, capped at [`MAX_BYTES`].
/// Returns (data URL, size in KB).
pub fn data_url(path: &Path) -> anyhow::Result<(String, u64)> {
    use base64::Engine;
    let mime = media_type(path)
        .ok_or_else(|| anyhow::anyhow!("{} is not an image file", path.display()))?;
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_BYTES {
        anyhow::bail!(
            "image is {} MB (max {} MB)",
            meta.len() / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        );
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        anyhow::bail!("image exceeds attachment limit");
    }
    let kb = (bytes.len() as u64) / 1024;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok((format!("data:{mime};base64,{encoded}"), kb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_types_come_from_the_extension_case_insensitively() {
        assert_eq!(media_type(Path::new("a.png")), Some("image/png"));
        assert_eq!(media_type(Path::new("a.JPEG")), Some("image/jpeg"));
        assert_eq!(media_type(Path::new("a.webp")), Some("image/webp"));
        assert_eq!(media_type(Path::new("a.rs")), None);
        assert_eq!(media_type(Path::new("noext")), None);
    }

    #[test]
    fn data_url_round_trips_through_the_provider_parser() {
        let dir = std::env::temp_dir().join(format!("rift-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, [0x89, b'P', b'N', b'G', 1, 2, 3]).unwrap();
        let (url, _kb) = data_url(&path).unwrap();
        let (mime, data) = rift_provider::parse_data_url(&url).unwrap();
        assert_eq!(mime, "image/png");
        assert!(!data.is_empty());
        // Non-images refuse rather than mislabel.
        assert!(data_url(&dir.join("x.rs")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_images_are_refused() {
        // Sparse file: the cap check must use the metadata size, not read it.
        let dir = std::env::temp_dir().join(format!("rift-images-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.png");
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_BYTES + 1).unwrap();
        drop(f);
        let err = data_url(&path).unwrap_err().to_string();
        assert!(err.contains("max 10 MB"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
