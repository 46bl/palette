//! "Reveal in file manager" via the freedesktop `org.freedesktop.FileManager1`
//! DBus interface (implemented by Dolphin, Nautilus, Thunar, …). Falls back
//! to nothing — the caller decides what to do when no file manager answers.

use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum RevealError {
    #[error("session bus unavailable: {0}")]
    Bus(String),
    #[error("no file manager answered: {0}")]
    NoFileManager(String),
}

/// Percent-encode a filesystem path into a `file://` URI. Unreserved
/// characters and `/` pass through; everything else (spaces, Unicode, the
/// works) is encoded byte-wise.
pub fn path_to_file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(*byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Ask the session file manager to show `path` selected in its parent.
pub async fn reveal(path: &Path) -> Result<(), RevealError> {
    let connection = zbus::Connection::session()
        .await
        .map_err(|e| RevealError::Bus(e.to_string()))?;
    let uri = path_to_file_uri(path);
    connection
        .call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItems",
            &(vec![uri.as_str()], ""),
        )
        .await
        .map_err(|e| RevealError::NoFileManager(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_encoding() {
        assert_eq!(
            path_to_file_uri(Path::new("/home/poi/My Report (final).pdf")),
            "file:///home/poi/My%20Report%20%28final%29.pdf"
        );
        assert_eq!(
            path_to_file_uri(Path::new("/tmp/naïve.txt")),
            "file:///tmp/na%C3%AFve.txt"
        );
    }
}
