//! Decode file-manager copy offers. Plain text, including a typed
//! file URL, must never be interpreted as an attachment.
use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths};
use url::Url;

pub(crate) const GNOME_FILES: &str = "x-special/gnome-copied-files";
pub(crate) const URI_LIST: &str = "text/uri-list";

pub(crate) fn read(mime: &str, bytes: &[u8]) -> Option<ClipboardItem> {
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    let mut lines = std::str::from_utf8(bytes).ok()?.lines();
    match mime {
        GNOME_FILES => match lines.next()? {
            "copy" | "cut" => {}
            _ => return None,
        },
        URI_LIST => {}
        _ => return None,
    }
    let mut paths = ExternalPaths(Default::default());
    for line in lines {
        if line.is_empty() || (mime == URI_LIST && line.starts_with('#')) {
            continue;
        }
        // Refuse the whole offer if any item isn't a local file.
        // The source may also offer a normal link or some text.
        if !line.starts_with("file:/")
            || line.starts_with("file:////")
            || line.chars().any(char::is_control)
        {
            return None;
        }
        let url = Url::parse(line).ok()?;
        if url.host_str().is_some_and(|host| host != "localhost")
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path().starts_with("//")
            || url
                .path()
                .as_bytes()
                .windows(3)
                .any(|s| s.eq_ignore_ascii_case(b"%2f"))
        {
            return None;
        }
        let path = url.to_file_path().ok()?;
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
            return None;
        }
        paths.0.push(path);
    }
    (!paths.0.is_empty()).then(|| ClipboardEntry::ExternalPaths(paths).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn paths(mime: &str, data: &[u8]) -> Vec<PathBuf> {
        let item = read(mime, data).expect("file list");
        let [ClipboardEntry::ExternalPaths(files)] = item.entries() else {
            panic!("expected a single file list");
        };
        files.paths().to_vec()
    }

    #[test]
    fn local_files_keep_order_and_escapes() {
        assert_eq!(
            paths(URI_LIST,b"# clipboard\r\nfile:///tmp/a%20b%23c.txt\r\nfile://localhost/tmp/%C3%BC.png\r\n\0"),
            [PathBuf::from("/tmp/a b#c.txt"),PathBuf::from("/tmp/ü.png")]
        );
        for action in ["cut", "copy"] {
            assert_eq!(
                paths(
                    GNOME_FILES,
                    format!("{action}\nfile:///tmp/a\nfile:///tmp/b").as_bytes()
                ),
                [PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]
            );
        }
    }

    #[test]
    fn ordinary_text_and_non_local_lists_are_not_files() {
        assert!(read("text/plain", b"file:///tmp/test").is_none());
        assert!(read(GNOME_FILES, b"file:///tmp/test").is_none());
        assert!(read(GNOME_FILES, b"paste\nfile:///tmp/test").is_none());
        for offer in [
            "",
            "# nothing\n",
            "/tmp/a",
            "file:relative",
            "https://example.org/",
            "file://server/share/report",
            "file:////server/share",
            "file:///tmp/a?b",
            "file:///tmp/a#b",
            "file:///tmp/a%00b",
            "file:///tmp%2Fhidden",
            "file:///tmp/ok\nhttps://example.org/",
            "file:///tmp/a\0b",
        ] {
            assert!(read(URI_LIST, offer.as_bytes()).is_none(), "{offer:?}");
        }
    }
}
