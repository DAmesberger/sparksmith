//! Files a run holds (`docs/design/decision-engine.md`): a `files` input
//! that is not a document (an SVG, a PNG) is read once into the run's
//! blobs, and the plugin gets its handle, never its path. The image view
//! shows a held picture by that handle; a call's parameters name a held
//! file's content by `{"$ref": handle, "at": "/text"}`. PDFs stay
//! documents. The type is read off the content, not the name, and each
//! type has one size bound, here.
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;

pub const PDF: &str = "application/pdf";
pub const PNG: &str = "image/png";
pub const SVG: &str = "image/svg+xml";

/// The largest picture a run holds.
pub const MAX_PICTURE_BYTES: usize = 16 * 1024 * 1024;

/// The types a run holds, each with its largest file in bytes: SVG as a
/// marking takes artwork, PNG as the image view shows a picture.
pub const LIMITS: [(&str, usize); 2] = [
    (SVG, sparksmith_core::library::marking::MAX_ARTWORK_BYTES),
    (PNG, MAX_PICTURE_BYTES),
];

/// The largest file of `media_type` a run holds; None for a type it does
/// not hold.
pub fn max_bytes(media_type: &str) -> Option<usize> {
    LIMITS
        .iter()
        .find(|(media, _)| *media == media_type)
        .map(|(_, max)| *max)
}

/// The type `bytes` are, from their content: a PDF or a PNG by its
/// signature, SVG as text whose root element is `svg`.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"%PDF-") {
        return Some(PDF);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(PNG);
    }
    let text = std::str::from_utf8(bytes).ok()?;
    svg_root(text).then_some(SVG)
}

/// Whether the first element of `text`, after a byte-order mark, the XML
/// declaration, comments and a doctype, is `svg`.
fn svg_root(text: &str) -> bool {
    let mut rest = text.trim_start_matches('\u{feff}');
    loop {
        rest = rest.trim_start();
        let after = if let Some(r) = rest.strip_prefix("<?") {
            r.split_once("?>").map(|(_, r)| r)
        } else if let Some(r) = rest.strip_prefix("<!--") {
            r.split_once("-->").map(|(_, r)| r)
        } else if let Some(r) = rest.strip_prefix("<!") {
            r.split_once('>').map(|(_, r)| r)
        } else {
            break;
        };
        match after {
            Some(r) => rest = r,
            None => return false,
        }
    }
    rest.strip_prefix("<svg")
        .is_some_and(|r| r.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/'))
}

/// Whether the file at `path` is a PDF: a document, not a held file. A
/// file that cannot be read is left to the documents, which say why.
pub fn is_document(path: &Path) -> bool {
    let mut head = [0u8; 5];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) => sniff(&head) == Some(PDF),
        Err(_) => true,
    }
}

/// A file read for the run to hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub title: String,
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
}

impl Held {
    /// What the run keeps under the handle: the type, the title, the size,
    /// the content as base64 and, for a text type, as text.
    pub fn value(&self) -> Value {
        use base64::Engine as _;
        let mut value = json!({
            "media_type": self.media_type,
            "title": self.title,
            "bytes": self.bytes.len(),
            "data": base64::engine::general_purpose::STANDARD.encode(&self.bytes),
        });
        if self.media_type == SVG
            && let Ok(text) = std::str::from_utf8(&self.bytes)
        {
            value["text"] = json!(text);
        }
        value
    }
}

/// Read the file at `path` for an input that takes `accept`: its type off
/// its content, one of `accept` and one a run holds, within that type's
/// bound. Each refusal names the file.
pub fn read(path: &Path, accept: &[String]) -> Result<Held, String> {
    let title = crate::documents::file_title(path);
    let largest = LIMITS.iter().map(|(_, max)| *max).max().unwrap_or(0);
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| {
            f.take(u64::try_from(largest).unwrap_or(u64::MAX).saturating_add(1))
                .read_to_end(&mut bytes)
        })
        .map_err(|e| format!("{title}: {e}"))?;
    let Some(media_type) = sniff(&bytes) else {
        return Err(format!(
            "{title} is none of the types this input takes ({})",
            accept.join(", ")
        ));
    };
    if !accept.iter().any(|a| a == media_type) {
        return Err(format!(
            "{title} is {media_type}; this input takes {}",
            accept.join(", ")
        ));
    }
    let Some(max) = max_bytes(media_type) else {
        return Err(format!("{title}: a run does not hold {media_type} files"));
    };
    if bytes.len() > max {
        return Err(format!(
            "{title} is larger than the {} KiB a {media_type} file may be",
            max >> 10
        ));
    }
    Ok(Held {
        title,
        media_type,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRAWN: &str = r#"<?xml version="1.0"?>
<!-- the person's own mark -->
<!DOCTYPE svg>
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#;

    fn accept(types: &[&str]) -> Vec<String> {
        types.iter().map(|t| (*t).to_owned()).collect()
    }

    #[test]
    fn the_type_is_read_off_the_content() {
        assert_eq!(sniff(b"%PDF-1.7\n"), Some(PDF));
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n\0\0"), Some(PNG));
        assert_eq!(sniff(DRAWN.as_bytes()), Some(SVG));
        assert_eq!(sniff(b"<svg>"), Some(SVG));
        assert_eq!(sniff(b"<svgx/>"), None);
        assert_eq!(sniff(b"<html><svg/></html>"), None);
        assert_eq!(sniff(b"<!-- open"), None);
        assert_eq!(sniff(b"plain text"), None);
    }

    #[test]
    fn a_held_file_is_its_type_one_the_input_takes_within_its_bound()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        // An SVG under a name that says otherwise is still an SVG.
        let svg = dir.path().join("mark.png");
        std::fs::write(&svg, DRAWN)?;
        let held = read(&svg, &accept(&[SVG]))?;
        assert_eq!(held.media_type, SVG);
        assert_eq!(held.title, "mark.png");
        let value = held.value();
        assert_eq!(value["text"], DRAWN);
        assert_eq!(value["bytes"], DRAWN.len());
        assert_eq!(value["media_type"], SVG);
        // A PNG where the input takes SVG only.
        let png = dir.path().join("mark.svg");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")?;
        let refused = read(&png, &accept(&[SVG])).err().unwrap_or_default();
        assert!(refused.contains("mark.svg is image/png"), "{refused}");
        let png_held = read(&png, &accept(&[SVG, PNG]))?;
        assert!(png_held.value().get("text").is_none());
        // Text that is no SVG.
        let text = dir.path().join("notes.svg");
        std::fs::write(&text, "notes")?;
        assert!(read(&text, &accept(&[SVG])).is_err());
        // An SVG over its bound.
        let max = max_bytes(SVG).unwrap_or(0);
        let large = dir.path().join("large.svg");
        std::fs::write(&large, format!("<svg>{}</svg>", " ".repeat(max)))?;
        let refused = read(&large, &accept(&[SVG])).err().unwrap_or_default();
        assert!(refused.contains("larger than the 1024 KiB"), "{refused}");
        Ok(())
    }

    #[test]
    fn a_pdf_is_a_document() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("sheet.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n")?;
        assert!(is_document(&pdf));
        let svg = dir.path().join("mark.svg");
        std::fs::write(&svg, DRAWN)?;
        assert!(!is_document(&svg));
        // Missing: the documents say why.
        assert!(is_document(&dir.path().join("gone.pdf")));
        Ok(())
    }
}
