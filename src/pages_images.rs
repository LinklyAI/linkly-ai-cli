//! The local images a Markdown or HTML file references, for `linkly pages save
//! --file-path`: which references are images, the path each makes, and which
//! files on this computer can go with the document.
//!
//! The Linkly AI Pages visitor site applies the same rules to what it shows, so
//! an image uploaded at a path is the image the Page asks for there.
//! `tests/fixtures/page-image-paths.contract.json` holds both sides to one
//! result.
//!
//! The rules, in order:
//! - Which references: Markdown images as CommonMark (with GFM tables,
//!   footnotes, strikethrough and task lists) parses them, not those nested in
//!   an image's description; an image inside a footnote definition never goes.
//!   HTML `<img src>`, `<img srcset>` and `<source srcset>` as an HTML5 parser
//!   gives them, never in a template, a comment or a script.
//! - Remote images, `data:` and other schemes are not counted.
//! - A local reference loses its query and fragment and is percent-decoded once
//!   (only `%` and two hex digits; the result must be UTF-8).
//! - Markdown: an absolute reference (`file:`, `/`, `\`, a drive and a slash)
//!   makes `_abs/` and the first 32 hex digits of the SHA-256 of the decoded
//!   reference. HTML takes no absolute reference, and nothing relative under a
//!   `<base>`.
//! - A relative reference: `\` is `/`, empty and `.` parts go, `..` takes one
//!   back but never past the start; the path is at most 512 bytes, without
//!   control characters, and not under `_abs`. An HTML reference must also make
//!   the same path where the browser asks for it.
//! - The file: a regular file under the document's folder (every link
//!   resolved), not a link itself, and a PNG, JPEG, GIF, WebP or SVG image.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use html5ever::tendril::TendrilSink;
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use sha2::{Digest, Sha256};

/// The longest relative path, in UTF-8 bytes.
const PATH_MAX_BYTES: usize = 512;

/// Enough of a file's head to tell its format, as the upload endpoint reads it.
const SNIFF_BYTES: usize = 512;

/// Which parser reads the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocKind {
    Markdown,
    Html,
}

impl DocKind {
    /// By extension: `md`, `markdown`, `html`, `htm`; no other type references images.
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "md" | "markdown" => Some(Self::Markdown),
            "html" | "htm" => Some(Self::Html),
            _ => None,
        }
    }
}

/// What a reference makes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reference {
    /// Not a local image: remote, `data:`, another scheme. Not counted.
    NotCounted,
    /// A relative path under the document's folder.
    Relative(String),
    /// A Markdown absolute reference: its `_abs/…` path, and the decoded
    /// reference the file is looked up by on this computer.
    Absolute { path: String, decoded: String },
    /// It leaves the document's folder.
    Outside,
    /// A way of writing it no path comes from.
    Unsupported,
}

// ── The rules ────────────────────────────────────────────────────────────

/// The part before the first `?` or `#`.
fn before_query(reference: &str) -> &str {
    reference
        .find(['?', '#'])
        .map_or(reference, |at| &reference[..at])
}

/// Percent-decode once: only `%` and two hex digits are decoded, any other `%`
/// stays. `None` when the bytes are not UTF-8.
fn decode_once(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(byte) = (bytes[i] == b'%').then(|| hex_pair(bytes, i + 1)).flatten() {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The byte two hex digits at `at` stand for.
fn hex_pair(bytes: &[u8], at: usize) -> Option<u8> {
    let hi = (*bytes.get(at)? as char).to_digit(16)?;
    let lo = (*bytes.get(at + 1)? as char).to_digit(16)?;
    Some((hi * 16 + lo) as u8)
}

/// Whether a reference, before decoding, can be a local image.
fn is_local(reference: &str) -> bool {
    let lower = reference.to_ascii_lowercase();
    if lower.starts_with("http:") || lower.starts_with("https:") || reference.starts_with("//") {
        return false;
    }
    if lower.starts_with("data:") {
        return false;
    }
    match scheme(reference) {
        Some(name) => name.eq_ignore_ascii_case("file"),
        None => true,
    }
}

/// A scheme of two characters or more: a drive letter is not one.
fn scheme(reference: &str) -> Option<&str> {
    let name = &reference[..reference.find(':')?];
    let mut chars = name.chars();
    let first = chars.next()?;
    let valid = first.is_ascii_alphabetic()
        && name.len() >= 2
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    valid.then_some(name)
}

/// A drive letter and a colon at the start.
fn has_drive(decoded: &str) -> bool {
    let bytes = decoded.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// `file:`, `/`, `\`, or a drive letter and a slash.
fn is_absolute(decoded: &str) -> bool {
    decoded
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
        || decoded.starts_with('/')
        || decoded.starts_with('\\')
        || (has_drive(decoded) && matches!(decoded.as_bytes().get(2), Some(b'/' | b'\\')))
}

/// `\` is `/`, empty and `.` parts go, `..` takes one back, never past the start.
fn normalize(decoded: &str) -> Reference {
    let replaced = decoded.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Reference::Outside;
                }
            }
            _ => parts.push(part),
        }
    }
    let path = parts.join("/");
    let control = path.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}');
    if path.is_empty() || parts[0] == "_abs" || control || path.len() > PATH_MAX_BYTES {
        return Reference::Unsupported;
    }
    Reference::Relative(path)
}

/// `_abs/` and the first 32 hex digits of the SHA-256 of the decoded reference.
fn absolute_path(decoded: &str) -> String {
    let digest = Sha256::digest(decoded.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("_abs/{hex}")
}

/// A Markdown image reference, as pulldown-cmark gives it.
fn markdown_reference(dest: &str) -> Reference {
    if !is_local(dest) {
        return Reference::NotCounted;
    }
    let Some(decoded) = decode_once(before_query(dest)) else {
        return Reference::Unsupported;
    };
    if is_absolute(&decoded) {
        return Reference::Absolute {
            path: absolute_path(&decoded),
            decoded,
        };
    }
    // A drive letter not followed by a slash (`C:a.png`) is relative to a drive's own folder.
    if has_drive(&decoded) {
        return Reference::Unsupported;
    }
    normalize(&decoded)
}

/// Where the browser check resolves HTML references from.
const CHECK_DOCUMENT: &str = "https://h/_v/x/d.html";
const CHECK_PREFIX: &str = "/_v/x/";

/// An HTML reference, from the attribute value as the HTML parser gives it:
/// trimmed as browsers trim a URL, then the rules, then the browser check — the
/// address the browser asks for, taken back after the prefix as the visitor
/// site does, must make the same path.
fn html_reference(value: &str, has_base: bool) -> Reference {
    let trimmed: String = value
        .trim_matches(|c: char| c <= '\u{20}')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    if !is_local(&trimmed) {
        return Reference::NotCounted;
    }
    let Some(decoded) = decode_once(before_query(&trimmed)) else {
        return Reference::Unsupported;
    };
    if is_absolute(&decoded) || has_drive(&decoded) || has_base {
        return Reference::Unsupported;
    }
    let made = normalize(&decoded);
    let Reference::Relative(path) = &made else {
        return made;
    };
    let Ok(asked) = reqwest::Url::parse(CHECK_DOCUMENT).and_then(|base| base.join(&trimmed)) else {
        return Reference::Unsupported;
    };
    let Some(rest) = asked.path().strip_prefix(CHECK_PREFIX) else {
        return Reference::Outside;
    };
    // A malformed or non-UTF-8 escape never reaches the visitor site's handler.
    if malformed_escape(rest) {
        return Reference::Unsupported;
    }
    match decode_once(rest).map(|back| normalize(&back)) {
        Some(Reference::Relative(back)) if &back == path => made,
        _ => Reference::Unsupported,
    }
}

/// A `%` not followed by two hex digits.
fn malformed_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(i, b)| *b == b'%' && hex_pair(bytes, i + 1).is_none())
}

// ── References in a document ─────────────────────────────────────────────

/// Each image of a Markdown document, in document order: its destination and
/// what it makes. An image inside a footnote definition never goes: the visitor
/// site shows a footnote only when the body leads to it, which this parser
/// cannot judge the same way.
fn markdown_references(text: &str) -> Vec<(String, Reference)> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS;
    let mut depth = 0usize;
    let mut in_footnote = false;
    let mut found = Vec::new();
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                // An image in an image's description is only text on the Page.
                if depth == 0 {
                    let dest = dest_url.to_string();
                    let made = if in_footnote {
                        Reference::Unsupported
                    } else {
                        markdown_reference(&dest)
                    };
                    found.push((dest, made));
                }
                depth += 1;
            }
            Event::End(TagEnd::Image) => depth = depth.saturating_sub(1),
            Event::Start(Tag::FootnoteDefinition(_)) => in_footnote = true,
            Event::End(TagEnd::FootnoteDefinition) => in_footnote = false,
            _ => {}
        }
    }
    found
}

/// The image addresses of an HTML document as an HTML5 parser gives them, in
/// document order, and whether it has a `<base>`.
fn html_values(text: &str) -> (Vec<String>, bool) {
    let dom = html5ever::parse_document(RcDom::default(), Default::default()).one(text);
    let mut values = Vec::new();
    let mut has_base = false;
    // A template's content is kept apart from its children, so this walk never enters it. `dom` keeps
    // the root: a node dropped while walked would empty the child lists under it.
    let mut stack: Vec<Handle> = vec![dom.document.clone()];
    while let Some(node) = stack.pop() {
        if let NodeData::Element { name, attrs, .. } = &node.data {
            let attrs = attrs.borrow();
            let attr = |key: &str| {
                attrs
                    .iter()
                    .find(|a| &*a.name.local == key)
                    .map(|a| a.value.to_string())
            };
            match &*name.local {
                "img" => {
                    values.extend(attr("src"));
                    values.extend(attr("srcset").map(|s| srcset_urls(&s)).unwrap_or_default());
                }
                "source" => {
                    values.extend(attr("srcset").map(|s| srcset_urls(&s)).unwrap_or_default())
                }
                // Only a base with href moves the addresses: `<base target>` alone leaves them.
                "base" if attr("href").is_some() => has_base = true,
                _ => {}
            }
        }
        stack.extend(node.children.borrow().iter().rev().cloned());
    }
    (values, has_base)
}

/// The addresses of a `srcset`, split as the HTML standard does: whitespace
/// and commas between candidates, the address up to whitespace (trailing commas
/// dropped), then descriptors up to a comma outside parentheses.
fn srcset_urls(value: &str) -> Vec<String> {
    let chars: Vec<char> = value.chars().collect();
    let mut urls = Vec::new();
    let mut i = 0;
    loop {
        while i < chars.len() && (chars[i].is_ascii_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            return urls;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_ascii_whitespace() {
            i += 1;
        }
        let url: String = chars[start..i].iter().collect();
        let url = if url.ends_with(',') {
            url.trim_end_matches(',').to_string()
        } else {
            let mut parens = 0usize;
            while i < chars.len() && !(chars[i] == ',' && parens == 0) {
                match chars[i] {
                    '(' => parens += 1,
                    ')' => parens = parens.saturating_sub(1),
                    _ => {}
                }
                i += 1;
            }
            url
        };
        if !url.is_empty() {
            urls.push(url);
        }
    }
}

/// Each image address of an HTML document and what it makes.
fn html_references(text: &str) -> Vec<(String, Reference)> {
    let (values, has_base) = html_values(text);
    values
        .into_iter()
        .map(|value| {
            let made = html_reference(&value, has_base);
            (value, made)
        })
        .collect()
}

// ── Files on this computer ───────────────────────────────────────────────

/// Why a reference does not go with the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    /// It leaves the document's folder, or its file is a link or lies outside it.
    OutsideFolder,
    NotFound,
    /// Not a PNG, JPEG, GIF, WebP or SVG image.
    UnsupportedFormat,
    /// A way of writing it no path comes from.
    UnsupportedReference,
}

impl Reason {
    /// As `--json` names it.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Reason::OutsideFolder => "outside_folder",
            Reason::NotFound => "not_found",
            Reason::UnsupportedFormat => "unsupported_format",
            Reason::UnsupportedReference => "unsupported_reference",
        }
    }

    /// As the text output says it.
    pub(crate) fn text(self) -> &'static str {
        match self {
            Reason::OutsideFolder => "outside the file's folder",
            Reason::NotFound => "not found",
            Reason::UnsupportedFormat => "not a PNG, JPEG, GIF, WebP or SVG image",
            Reason::UnsupportedReference => "written in a way Linkly AI Pages cannot use",
        }
    }
}

/// An image that can go with the document.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FoundImage {
    /// Where it is uploaded and asked for.
    pub path: String,
    /// The file, every link resolved.
    pub file: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mime: &'static str,
}

/// A reference that cannot go, as the document writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Skipped {
    pub reference: String,
    pub reason: Reason,
}

/// A document's images: those that can go, and those that cannot.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Scan {
    /// One per path, in document order.
    pub images: Vec<FoundImage>,
    /// One per reference text, in document order.
    pub skipped: Vec<Skipped>,
}

impl Scan {
    /// The files among the images: what the limits count (one file referenced
    /// in several ways is one image).
    pub(crate) fn distinct_files(&self) -> usize {
        self.images
            .iter()
            .map(|i| &i.file)
            .collect::<HashSet<_>>()
            .len()
    }

    /// Their bytes, each file once.
    pub(crate) fn distinct_bytes(&self) -> u64 {
        let mut seen = HashSet::new();
        self.images
            .iter()
            .filter(|i| seen.insert(&i.file))
            .map(|i| i.size)
            .sum()
    }
}

/// A file found for a reference.
struct Located {
    file: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    mime: &'static str,
}

/// Whether `file`, its `.` and `..` parts taken as written, is under `root`
/// as the document names it or under `real_root` (its links resolved). An
/// absolute reference is checked this way before the disk is read for it, so
/// one outside the folder (on another drive or a network share among them) is
/// not looked up at all.
fn written_under(file: &Path, root: &Path, real_root: Option<&Path>) -> bool {
    let file = lexical(file);
    file.starts_with(lexical(root)) || real_root.is_some_and(|real| file.starts_with(real))
}

/// `path` with its `.` and `..` parts resolved as written, without reading the disk.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `file` when it is a regular file under `root` (every link resolved), not a
/// link itself, and a PNG, JPEG, GIF, WebP or SVG image.
fn locate(root: &Path, file: &Path) -> Result<Located, Reason> {
    let meta = std::fs::symlink_metadata(file).map_err(|_| Reason::NotFound)?;
    if meta.file_type().is_symlink() {
        return Err(Reason::OutsideFolder);
    }
    if !meta.is_file() {
        return Err(Reason::NotFound);
    }
    let real_root = std::fs::canonicalize(root).map_err(|_| Reason::NotFound)?;
    let real = std::fs::canonicalize(file).map_err(|_| Reason::NotFound)?;
    if !real.starts_with(&real_root) {
        return Err(Reason::OutsideFolder);
    }
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    std::fs::File::open(&real)
        .and_then(|f| f.take(SNIFF_BYTES as u64).read_to_end(&mut head))
        .map_err(|_| Reason::NotFound)?;
    let mime = image_type(&head).ok_or(Reason::UnsupportedFormat)?;
    let meta = std::fs::metadata(&real).map_err(|_| Reason::NotFound)?;
    Ok(Located {
        file: real,
        size: meta.len(),
        modified: meta.modified().ok(),
        mime,
    })
}

/// The image type of a file's head, as the upload endpoint judges it.
fn image_type(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    String::from_utf8_lossy(head)
        .to_lowercase()
        .contains("<svg")
        .then_some("image/svg+xml")
}

/// The file an absolute reference names on this computer, or `None` for a way
/// of writing it this system does not read.
fn local_file(decoded: &str) -> Option<PathBuf> {
    let after_scheme = if decoded
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        // `file:///path` or `file:/path`; a host (`file://server/…`) is not this computer.
        let rest = &decoded[5..];
        match rest.strip_prefix("//") {
            Some(path) if path.starts_with('/') => path,
            Some(_) => return None,
            None if rest.starts_with('/') => rest,
            None => return None,
        }
        .to_string()
    } else {
        decoded.to_string()
    };
    local_path(&after_scheme)
}

#[cfg(windows)]
fn local_path(path: &str) -> Option<PathBuf> {
    // `/C:/…` from a file: URL is the drive path `C:/…`.
    let path = match path.strip_prefix('/') {
        Some(rest) if has_drive(rest) => rest,
        _ => path,
    };
    let drive = has_drive(path) && matches!(path.as_bytes().get(2), Some(b'/' | b'\\'));
    (drive || path.starts_with("\\\\")).then(|| PathBuf::from(path))
}

#[cfg(not(windows))]
fn local_path(path: &str) -> Option<PathBuf> {
    path.starts_with('/').then(|| PathBuf::from(path))
}

/// The images of `text` (a `kind` document) that are files under `root`, the
/// document's folder.
pub(crate) fn scan(text: &str, kind: DocKind, root: &Path) -> Scan {
    // An absolute reference is checked against these before the disk is read for it.
    let real_root = std::fs::canonicalize(root).ok();
    let references = match kind {
        DocKind::Markdown => markdown_references(text),
        DocKind::Html => html_references(text),
    };
    let mut out = Scan::default();
    let mut seen_paths = HashSet::new();
    let mut seen_skipped = HashSet::new();
    for (written, reference) in references {
        let (path, located) = match reference {
            Reference::NotCounted => continue,
            Reference::Relative(path) => {
                let located = locate(root, &root.join(&path));
                (Some(path), located)
            }
            Reference::Absolute { path, decoded } => {
                let located = match local_file(&decoded) {
                    None => Err(Reason::UnsupportedReference),
                    Some(file) if !written_under(&file, root, real_root.as_deref()) => {
                        Err(Reason::OutsideFolder)
                    }
                    Some(file) => locate(root, &file),
                };
                (Some(path), located)
            }
            Reference::Outside => (None, Err(Reason::OutsideFolder)),
            Reference::Unsupported => (None, Err(Reason::UnsupportedReference)),
        };
        // One path is one image, however often it is referenced.
        if let Some(path) = &path {
            if !seen_paths.insert(path.clone()) {
                continue;
            }
        }
        match located {
            Ok(found) => out.images.push(FoundImage {
                path: path.unwrap_or_default(),
                file: found.file,
                size: found.size,
                modified: found.modified,
                mime: found.mime,
            }),
            Err(reason) => {
                if seen_skipped.insert(written.clone()) {
                    out.skipped.push(Skipped {
                        reference: written,
                        reason,
                    });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const CONTRACT: &str = include_str!("../tests/fixtures/page-image-paths.contract.json");

    /// A reference as the contract writes its result.
    fn as_result(reference: &Reference) -> Value {
        match reference {
            Reference::Relative(path) | Reference::Absolute { path, .. } => {
                serde_json::json!({ "path": path })
            }
            Reference::NotCounted => Value::from("not_counted"),
            Reference::Outside => Value::from("outside"),
            Reference::Unsupported => Value::from("unsupported"),
        }
    }

    #[test]
    fn every_case_of_the_shared_contract_makes_the_same_paths() {
        let contract: Value = serde_json::from_str(CONTRACT).unwrap();
        let cases = contract["cases"].as_array().unwrap();
        assert!(cases.len() > 30);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let doc = case["doc"].as_str().unwrap();
            let results: Vec<Value> = if case["type"] == "markdown" {
                markdown_references(doc)
                    .iter()
                    .map(|(_, made)| as_result(made))
                    .collect()
            } else {
                let (values, _) = html_values(doc);
                let refs: Vec<String> = serde_json::from_value(case["refs"].clone()).unwrap();
                assert_eq!(values, refs, "the HTML parser's values: {name}");
                html_references(doc)
                    .iter()
                    .map(|(_, made)| as_result(made))
                    .collect()
            };
            // Where this parser sees a document differently from the visitor site, the contract says so.
            let expected = case.get("client").unwrap_or(&case["expect"]);
            assert_eq!(&Value::from(results), expected, "{name}");
        }
    }

    fn png(dir: &Path, rel: &str, extra: &[u8]) -> PathBuf {
        let file = dir.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(extra);
        std::fs::write(&file, bytes).unwrap();
        file
    }

    #[test]
    fn scan_finds_files_under_the_folder_and_lists_the_rest_with_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("doc");
        png(&root, "img/a.png", b"a");
        png(&root, "截图 (1).png", b"b");
        std::fs::write(root.join("notes.txt"), "not an image").unwrap();
        png(dir.path(), "outside.png", b"c");
        let doc = "![](img/a.png) ![](./img/a.png) ![](%E6%88%AA%E5%9B%BE%20(1).png) ![](missing.png) ![](notes.txt) \
                   ![](../outside.png) ![](C:a.png) ![](https://example.com/r.png) ![](missing.png)";

        let found = scan(doc, DocKind::Markdown, &root);

        let paths: Vec<&str> = found.images.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, ["img/a.png", "截图 (1).png"]);
        assert_eq!(
            (found.images[0].mime, found.images[0].size),
            ("image/png", 9)
        );
        let skipped: Vec<(&str, &str)> = found
            .skipped
            .iter()
            .map(|s| (s.reference.as_str(), s.reason.code()))
            .collect();
        assert_eq!(
            skipped,
            [
                ("missing.png", "not_found"),
                ("notes.txt", "unsupported_format"),
                ("../outside.png", "outside_folder"),
                ("C:a.png", "unsupported_reference"),
            ]
        );
    }

    #[test]
    fn one_file_under_two_paths_is_one_image_for_the_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        png(&root, "a.png", b"0123456789");
        let absolute = root.join("a.png").to_string_lossy().replace('\\', "/");
        let doc = format!("![](a.png) ![](<{absolute}>)");

        let found = scan(&doc, DocKind::Markdown, &root);

        assert_eq!(found.images.len(), 2, "{found:?}");
        assert!(found.images[1].path.starts_with("_abs/"));
        assert_eq!((found.distinct_files(), found.distinct_bytes()), (1, 18));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_outside_the_folder_even_to_a_file_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let real = png(root, "real.png", b"");
        std::os::unix::fs::symlink(&real, root.join("link.png")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        png(outside.path(), "x.png", b"");
        std::os::unix::fs::symlink(outside.path(), root.join("away")).unwrap();

        let found = scan(
            "![](link.png) ![](away/x.png) ![](real.png)",
            DocKind::Markdown,
            root,
        );

        assert_eq!(
            found
                .images
                .iter()
                .map(|i| i.path.as_str())
                .collect::<Vec<_>>(),
            ["real.png"]
        );
        assert!(found
            .skipped
            .iter()
            .all(|s| s.reason == Reason::OutsideFolder));
        assert_eq!(found.skipped.len(), 2);
    }

    #[test]
    fn an_absolute_reference_is_checked_against_the_folder_as_written_first() {
        let root = Path::new("/Users/me/docs");
        assert!(written_under(
            Path::new("/Users/me/docs/img/a.png"),
            root,
            None
        ));
        assert!(written_under(
            Path::new("/Users/me/docs/./img/../a.png"),
            root,
            None
        ));
        assert!(!written_under(
            Path::new("/Users/me/docs/../secret/a.png"),
            root,
            None
        ));
        assert!(!written_under(
            Path::new("/Users/me/docs-old/a.png"),
            root,
            None
        ));
        assert!(!written_under(Path::new("/../Users/me/x.png"), root, None));
        // The folder as its links resolve, as a reference may spell it.
        let real = Path::new("/private/var/docs");
        assert!(written_under(
            Path::new("/private/var/docs/a.png"),
            Path::new("/var/docs"),
            Some(real)
        ));
        #[cfg(windows)]
        assert!(!written_under(
            Path::new(r"\\host\share\docs\a.png"),
            Path::new(r"C:\Users\me\docs"),
            None
        ));
    }

    #[test]
    fn srcset_is_split_into_its_addresses() {
        assert_eq!(srcset_urls("a.png 1x, b.png 2x"), ["a.png", "b.png"]);
        assert_eq!(
            srcset_urls(" , a,b.png 100w,c.png 200w ,"),
            ["a,b.png", "c.png"]
        );
        assert_eq!(srcset_urls("a.png (x, y) 1x, b.png"), ["a.png", "b.png"]);
    }
}
