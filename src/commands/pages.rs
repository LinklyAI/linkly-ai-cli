//! `linkly pages save|list|get|update|delete|setup` — the `pages` tool: publish a
//! file or text as a Linkly AI Page, and get, update, list or delete your Pages.
//! Calls go to Linkly AI Pages' own server with the CLI's own key (pages_gateway.rs).
//!
//! The rules live in the gateway; these commands pass the arguments on and
//! print the answer as it comes. Two things are done here: flag combinations
//! the gateway would refuse are named in CLI spelling before the tool call
//! (as `note-save` does), and a `save` with `--file-path` sends the file to
//! the upload address its answer gives and prints the upload's answer
//! (upload.rs), unless `--access` meets a Page that already exists. HTML
//! text too long for the tool call is saved the same way, as a .html file
//! would be.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::cli::{ConnectionArgs, PagesAction};
use crate::client::ToolFailure;
use crate::commands::upload::{self, Snapshot, UploadFailure};
use crate::output;
use crate::pages_gateway::{PagesGateway, NOT_AVAILABLE};
use crate::pages_images::{self, DocKind, FoundImage, Skipped};

/// Read the text from stdin when `--content -`.
const STDIN_SENTINEL: &str = "-";

/// The largest text the tool call takes (16 MiB): it arrives whole, in the
/// call. One byte more tells "over".
const MAX_CONTENT_BYTES: usize = 16 * 1024 * 1024;

/// HTML text past MAX_CONTENT_BYTES is sent to an upload address instead, as a
/// .html file would be (`Payload::Text`). One upload carries at most 100 MB
/// (see `run`), so stdin is read no further than that.
const MAX_UPLOAD_TEXT_BYTES: usize = 100_000_000;

/// The longest name HTML text goes by when it is sent as a file: as much as a
/// Page keeps of its title.
const TEXT_NAME_MAX_CHARS: usize = 200;

/// How much of a `<title>` that name is made from: more than it keeps, and not
/// the rest of a document whose title ends late.
const TITLE_READ_MAX_CHARS: usize = 4096;

/// The `pages` arguments, in the tool's own names.
#[derive(Default)]
pub struct PagesParams {
    pub action: String,
    pub file_path: Option<String>,
    pub content: Option<String>,
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub access: Option<String>,
    pub reset_password: bool,
    pub url: Option<String>,
    pub path: Option<String>,
    pub confirm_setup: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

impl PagesParams {
    /// The tool call for a `linkly pages` subcommand, and the connection it
    /// goes on.
    pub fn from_action(action: PagesAction) -> (Self, ConnectionArgs) {
        let call = |action: &str| PagesParams {
            action: action.to_string(),
            ..Default::default()
        };
        match action {
            PagesAction::Save {
                file_path,
                content,
                content_type,
                title,
                description,
                access,
                url,
                path,
                conn,
            } => (
                PagesParams {
                    file_path,
                    content,
                    content_type,
                    title,
                    description,
                    access,
                    url,
                    path,
                    ..call("save")
                },
                conn,
            ),
            PagesAction::List {
                limit,
                offset,
                conn,
            } => (
                PagesParams {
                    limit,
                    offset,
                    ..call("list")
                },
                conn,
            ),
            PagesAction::Get { url, conn } => (
                PagesParams {
                    url: Some(url),
                    ..call("get")
                },
                conn,
            ),
            PagesAction::Update {
                url,
                title,
                description,
                access,
                reset_password,
                conn,
            } => (
                PagesParams {
                    url: Some(url),
                    title,
                    description,
                    access,
                    reset_password,
                    ..call("update")
                },
                conn,
            ),
            PagesAction::Setup { confirm, conn } => (
                PagesParams {
                    // It is shown as @username.
                    confirm_setup: confirm.map(|name| name.trim_start_matches('@').to_string()),
                    ..call("setup")
                },
                conn,
            ),
            PagesAction::Delete { url, conn } => (
                PagesParams {
                    url: Some(url),
                    ..call("delete")
                },
                conn,
            ),
        }
    }
}

/// The text of `--content`, from stdin when `-`. HTML is read on past what the
/// tool call takes, as it can be sent as a file (`Payload::Text`).
fn read_content(content: &str, html: bool) -> Result<String> {
    if content != STDIN_SENTINEL {
        return Ok(content.to_string());
    }
    let (max, too_large) = if html {
        (
            MAX_UPLOAD_TEXT_BYTES,
            "file_too_large: The text on stdin is over 100 MB (100,000,000 bytes), more than one upload carries. \
             Nothing was sent. Make it smaller, or split it into several Pages.",
        )
    } else {
        (
            MAX_CONTENT_BYTES,
            "file_too_large: The text on stdin is over 16 MiB (16,777,216 bytes), the most --content takes for \
             Markdown on any plan. Nothing was sent. Shorten it, or split it into several Pages.",
        )
    };
    read_text(std::io::stdin().lock(), max, too_large)
}

/// The text of `input`, refused with `too_large` past `max` bytes.
fn read_text(input: impl Read, max: usize, too_large: &'static str) -> Result<String> {
    let mut text = Vec::new();
    input.take(max as u64 + 1).read_to_end(&mut text)?;
    // Before the encoding: the one byte more can be the start of a character.
    if text.len() > max {
        anyhow::bail!(too_large);
    }
    String::from_utf8(text).map_err(|_| anyhow::anyhow!("stream did not contain valid UTF-8"))
}

/// Whether `text` is only white space, or the byte order mark some shells
/// start a pipe with.
fn is_blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || c == '\u{feff}')
}

/// The name HTML text goes by when it is sent as a file (`Payload::Text`). A
/// new Page's link is made from it, so it is the title given, or else the
/// text's own `<title>`, as for text saved in the call. A bare name, never a
/// path: separators and line breaks become spaces, so the gateway takes it
/// whole and its answer keeps one line per line.
fn text_file_name(title: Option<&str>, html: &str) -> String {
    let name = title
        .map(str::to_string)
        .or_else(|| html_title(html))
        .unwrap_or_default();
    let name = name
        .split(|c: char| c == '/' || c == '\\' || c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let name: String = name.chars().take(TEXT_NAME_MAX_CHARS).collect();
    let name = name.trim_end();
    format!("{}.html", if name.is_empty() { "Untitled" } else { name })
}

/// The text of an HTML document's first `<title>`, read as the gateway reads the
/// title of text saved in the call; `None` without one.
fn html_title(html: &str) -> Option<String> {
    let open = find_ignoring_case(html.as_bytes(), b"<title")?;
    let start = open + html[open..].find('>')? + 1;
    let length = find_ignoring_case(&html.as_bytes()[start..], b"</title>")?;
    let title: String = html[start..start + length]
        .chars()
        .take(TITLE_READ_MAX_CHARS)
        .collect();
    Some(decode_references(&title))
}

/// `text` with the character references decoded that the gateway decodes in a
/// title; any other stays as written.
fn decode_references(text: &str) -> String {
    let mut parts = text.split('&');
    let mut decoded = parts.next().unwrap_or_default().to_string();
    for part in parts {
        match part
            .split_once(';')
            .and_then(|(name, rest)| Some((referenced_char(name)?, rest)))
        {
            Some((c, rest)) => {
                decoded.push(c);
                decoded.push_str(rest);
            }
            None => {
                decoded.push('&');
                decoded.push_str(part);
            }
        }
    }
    decoded
}

/// What `&name;` stands for: `amp`, `#39` or `#x27`, among others.
fn referenced_char(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return char::from_u32(code.ok()?);
    }
    match name.to_ascii_lowercase().as_str() {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => None,
    }
}

/// Where `needle` (ASCII) first is in `haystack`, whatever the case of its letters.
fn find_ignoring_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// The tool arguments for `params`; `content` already read. With `--json` the answer comes as JSON, as for the
/// other commands; not for a file save, whose answer the CLI reads itself
/// before it sends the file. Setup is always read here, so always as JSON.
fn arguments(params: &PagesParams, content: Option<String>, json: bool) -> serde_json::Value {
    let mut args = serde_json::json!({ "action": params.action });
    let mut set = |key: &str, value: Option<serde_json::Value>| {
        if let Some(value) = value {
            args[key] = value;
        }
    };
    set("file_path", params.file_path.clone().map(Into::into));
    set("content", content.map(Into::into));
    set("content_type", params.content_type.clone().map(Into::into));
    set("title", params.title.clone().map(Into::into));
    set("description", params.description.clone().map(Into::into));
    set("access", params.access.clone().map(Into::into));
    set("reset_password", params.reset_password.then(|| true.into()));
    set("url", params.url.clone().map(Into::into));
    set("path", params.path.clone().map(Into::into));
    set(
        "confirm_setup",
        params.confirm_setup.clone().map(Into::into),
    );
    set("limit", params.limit.map(Into::into));
    set("offset", params.offset.map(Into::into));
    if params.action == "setup" || (json && params.file_path.is_none()) {
        args["output_format"] = "json".into();
    }
    args
}

/// The flag combinations the gateway refuses, named in CLI spelling. Only the
/// combinations: what the values may be stays the gateway's to check.
fn combination_error(params: &PagesParams) -> Option<String> {
    match params.action.as_str() {
        "save" => save_combination_error(params),
        "update"
            if params.title.is_none()
                && params.description.is_none()
                && params.access.is_none()
                && !params.reset_password =>
        {
            Some(
                "update needs at least one of --title, --description, --access, --reset-password. \
                 To replace the content, use `linkly pages save --url <url> --file-path <file>`."
                    .to_string(),
            )
        }
        _ => None,
    }
}

fn save_combination_error(params: &PagesParams) -> Option<String> {
    let has_file = params.file_path.is_some();
    let has_text = params.content.is_some();
    if has_file && has_text {
        return Some("Pass --file-path or --content, not both.".to_string());
    }
    // --url names a Page that exists, and a save never changes who can open
    // it: refused rather than dropped, so new content never goes live to more
    // people than asked for.
    if let (Some(url), Some(access)) = (&params.url, &params.access) {
        return Some(format!(
            "--access is for a new Page, and --url names one that exists: saving never changes \
             who can open it. To change that, run `linkly pages update --url {url} --access {access}`."
        ));
    }
    if !has_file && !has_text {
        return Some(if params.url.is_none() {
            "save needs --file-path (a file to publish) or --content (the text itself).".to_string()
        } else {
            "save with --url needs --file-path or --content: the new content. To change the \
             title, description or access, use `linkly pages update`."
                .to_string()
        });
    }
    if has_text && params.content_type.is_none() {
        return Some("--content needs --content-type: markdown or html.".to_string());
    }
    if !has_text && params.content_type.is_some() {
        return Some("--content-type goes with --content.".to_string());
    }
    None
}

/// `path` made absolute: an absolute path as it is, a relative one joined to
/// `base` without its `.` parts. `..` stays as written: through a symlinked
/// directory it may lead elsewhere than the shortened path would. An absolute
/// path is never rewritten: the gateway compares paths as spelled.
fn absolute_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    base.join(path).components().collect()
}

/// A path the gateway can be given as it is: in UTF-8. A lossy spelling of
/// another one could match the Page of another file.
fn utf8_path(path: PathBuf) -> Result<PathBuf, String> {
    if path.to_str().is_none() {
        return Err(format!(
            "{} is not a UTF-8 path; pass the file's absolute path in UTF-8",
            path.display()
        ));
    }
    Ok(path)
}

/// The file a `save --file-path` publishes, as an absolute path: the Desktop
/// recognizes a file shared again only by its absolute path. A relative path is
/// taken from the current directory as the system resolves it, so through a
/// symlinked directory it is spelled with the real path, unlike an absolute
/// path typed through the symlink: those two make two Pages. It has to be a
/// file on this machine, since this command uploads it.
fn local_file(raw: &str) -> Result<PathBuf, String> {
    let given = Path::new(raw);
    let path = if given.is_absolute() {
        given.to_path_buf()
    } else {
        let base = std::env::current_dir().map_err(|e| format!("Cannot read {raw}: {e}"))?;
        utf8_path(absolute_from(&base, given))?
    };
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(path),
        Ok(_) => Err(format!("{} is not a file", path.display())),
        Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
    }
}

/// The line of a save's answer that says it makes a new Page, as the gateway
/// writes it; the Page's link follows it.
const NEW_PAGE_LINE: &str = "Link to share (url), live once uploaded: ";

/// The line of a save's answer for a new Page the Desktop will not recognize by
/// its path next time: another connection, or a file in a temporary folder.
const UPDATE_BY_URL_LINE: &str = "To update this Page later, pass its url with action=save.";

/// Where a save's answer starts telling how to send the file.
const UPLOAD_STEPS_LINE: &str = "Upload within ";

/// The upload address in a save's answer: the one line that reads
/// `PUT <address>` (the gateway keeps it alone on its line). `None` without
/// such a line, or with more than one, which a file path with a line break in
/// it could add.
fn upload_address(answer: &str) -> Option<&str> {
    let mut addresses = answer
        .lines()
        .filter_map(|line| line.trim().strip_prefix("PUT "))
        .filter(|address| upload::is_upload_address(address));
    let address = addresses.next()?;
    addresses.next().is_none().then_some(address)
}

/// The link of the new Page a save's answer makes, when it makes one: the one
/// `Link to share` line before the upload steps, the part of the answer the
/// gateway writes all by itself. The steps quote the file path, and a path can
/// hold a line break and so a line of any text: a line there never counts, nor
/// does an answer without its upload steps.
fn new_page_link(answer: &str) -> Option<&str> {
    let steps = answer
        .lines()
        .position(|line| line.starts_with(UPLOAD_STEPS_LINE))?;
    let mut links = answer
        .lines()
        .take(steps)
        .filter_map(|line| line.strip_prefix(NEW_PAGE_LINE))
        .map(str::trim);
    let link = links.next()?;
    let only_one = links.next().is_none();
    (only_one && link.starts_with("https://") && !link.contains(char::is_whitespace))
        .then_some(link)
}

/// What a save of a file does once the gateway has answered.
#[derive(Debug, PartialEq)]
enum FileSave<'a> {
    /// Send the file to this upload address.
    Upload(&'a str),
    /// `--access` met a Page that already exists. Saving never changes who can
    /// open a Page, and that may be more people than asked for, so nothing is
    /// sent until the user has seen it.
    AccessKept,
    /// The answer gives no single upload address.
    NoAddress,
}

fn file_save<'a>(params: &PagesParams, answer: &'a str) -> FileSave<'a> {
    if params.access.is_some() && new_page_link(answer).is_none() {
        return FileSave::AccessKept;
    }
    upload_address(answer).map_or(FileSave::NoAddress, FileSave::Upload)
}

/// The lines of a save's answer before its upload steps: which Page, and who
/// can open it. The whole answer when it has no upload steps.
fn answer_before_upload_steps(answer: &str) -> String {
    answer
        .lines()
        .take_while(|line| !line.starts_with(UPLOAD_STEPS_LINE))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why nothing was sent when `--access` met a Page that already exists, what
/// to run instead, and the answer's lines that name the Page and its access.
fn access_kept_message(answer: &str) -> String {
    format!(
        "Nothing was uploaded: the file updates a Page that already exists, and saving never \
         changes who can open a Page, so --access does not apply. To replace its content and \
         keep who can open it, run the save again without --access; to change who can open it, \
         run `linkly pages update` first.\n\n{}",
        answer_before_upload_steps(answer)
    )
}

/// How to send the file or text (`what`) again after a failed upload: another
/// save of the same Page, which starts a new upload. A new Page is named by its
/// link, or the save would make a second one; `--access` goes, since the Page
/// exists now. A new Page at a chosen address is sent by the same save, its
/// address and access included: the address is checked again, so the file never
/// lands on a Page another save published there meanwhile.
fn retry_advice(params: &PagesParams, answer: &str, what: &str) -> String {
    if params.path.is_some() && params.url.is_none() {
        return format!(
            "To send the {what} again, run the same save again: the address is checked again."
        );
    }
    let link = params.url.as_deref().or_else(|| new_page_link(answer));
    let how = match (link, params.url.is_some(), params.access.is_some()) {
        (Some(link), _, true) => {
            format!("run the same save again with --url {link} and without --access")
        }
        (Some(link), false, false) => format!("run the same save again with --url {link}"),
        _ => "run the same save again".to_string(),
    };
    format!("To send the {what} again, {how}: it starts a new upload of the same Page.")
}

/// What a save sends to the upload address its answer gives.
#[derive(Debug, PartialEq)]
enum Payload {
    /// `--file-path`, under its absolute path.
    File(PathBuf),
    /// `--content` HTML too long for the tool call, sent as a .html file would be.
    Text(Vec<u8>),
}

impl Payload {
    fn size(&self) -> u64 {
        match self {
            Payload::File(path) => std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0),
            Payload::Text(text) => text.len() as u64,
        }
    }

    /// The extension the upload's limit is given for.
    fn ext(&self) -> String {
        match self {
            Payload::File(path) => path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_lowercase(),
            Payload::Text(_) => "html".to_string(),
        }
    }

    /// What the messages call it.
    fn what(&self) -> &'static str {
        match self {
            Payload::File(_) => "file",
            Payload::Text(_) => "text",
        }
    }
}

/// Send the file or text a save registered, after a file's local images, and
/// print the upload's answer. A failure says how to send it again when another
/// try can work; for a file it
/// is followed by the save's answer, which keeps the other ways to send one
/// (curl, the browser link).
async fn upload_file(
    address: &str,
    payload: Payload,
    params: &PagesParams,
    save_answer: &str,
    json_mode: bool,
) -> Result<()> {
    let what = payload.what();
    let is_text = matches!(payload, Payload::Text(_));
    let failed = |failure: UploadFailure| {
        print_upload_failure(failure, params, save_answer, what, json_mode)
    };
    let images = match &payload {
        Payload::File(file) => match find_images(address, file).await {
            Ok(images) => images,
            Err(failure) => return failed(failure),
        },
        Payload::Text(_) => Images::default(),
    };
    for image in &images.sending {
        let body = upload::Body {
            content_type: image.mime,
            images: None,
            unchanged_since: Some(Snapshot {
                len: image.size,
                modified: image.modified,
            }),
        };
        if let Err(failure) = upload::upload(
            &upload::image_address(address, &image.path),
            upload::Source::File(&image.file),
            body,
        )
        .await
        {
            // Without all its images the document is not sent: the Page would show them broken.
            return failed(UploadFailure {
                message: format!(
                    "The image {} did not upload, so the file was not sent either. {}",
                    image.file.display(),
                    failure.message
                ),
                retry: failure.retry,
            });
        }
    }
    let body = upload::Body {
        images: (!images.sending.is_empty()).then_some(images.sending.len()),
        unchanged_since: images.document,
        ..upload::DOCUMENT
    };
    let sent = match payload {
        Payload::File(file) => upload::upload(address, upload::Source::File(&file), body).await,
        Payload::Text(text) => upload::upload(address, upload::Source::Text(text), body).await,
    };
    let (text, mut answer) = match sent {
        Ok(answer) => answer,
        Err(failure) => return failed(failure),
    };
    if let (Some(report), Some(object)) = (&images.report, answer.as_object_mut()) {
        object.insert("images".to_string(), report.json());
    }
    upload::print_answer(&text, &answer, json_mode);
    if let (false, Some(report)) = (json_mode, &images.report) {
        println!("{}", report.text());
    }
    if !is_text && !json_mode && save_answer.lines().any(|line| line == UPDATE_BY_URL_LINE) {
        let url = answer
            .get("url")
            .and_then(|url| url.as_str())
            .unwrap_or("<url>");
        println!("To update this Page later, pass its url: `linkly pages save --url {url} --file-path <file>`.");
    }
    Ok(())
}

/// A failed upload as the command prints it: what went wrong, how to send the
/// file again when another try can work, and the save's answer.
fn print_upload_failure(
    failure: UploadFailure,
    params: &PagesParams,
    save_answer: &str,
    what: &str,
    json_mode: bool,
) -> Result<()> {
    let mut message = failure.message;
    if failure.retry {
        message.push('\n');
        message.push_str(&retry_advice(params, save_answer, what));
    }
    if what == "file" {
        message.push_str(
            "\n\nThe save's answer, with the upload address and the other ways to send the file:\n",
        );
        message.push_str(save_answer);
    }
    output::print_error(&message, json_mode)
}

/// What goes with a Markdown or HTML file: the local images found in its
/// folder when they fit the upload's limits, and what to say about them.
#[derive(Debug, Default)]
struct Images {
    /// One PUT each, before the document.
    sending: Vec<FoundImage>,
    /// The document as it was when its images were found, when some go: it
    /// must still be the same when it goes.
    document: Option<Snapshot>,
    /// `None` when the file references no local image.
    report: Option<ImagesReport>,
}

/// The images of `file` that go to the upload at `address`. The upload's
/// limits are asked for only when some can go; when it takes none (its
/// limits are null) the file goes alone. A file that is not UTF-8 text goes
/// alone too: the upload says what is wrong with it.
async fn find_images(address: &str, file: &Path) -> Result<Images, UploadFailure> {
    let (Some(kind), Some(root)) = (DocKind::of(file), file.parent()) else {
        return Ok(Images::default());
    };
    // Measured before its images are found: the document sent must be this one.
    let Ok(document) = std::fs::metadata(file).map(|meta| Snapshot::of(&meta)) else {
        return Ok(Images::default());
    };
    let Ok(text) = std::fs::read_to_string(file) else {
        return Ok(Images::default());
    };
    let scan = pages_images::scan(&text, kind, root);
    let report = |uploaded: usize,
                  over_limit: Option<upload::ImageLimits>,
                  not_uploaded: Vec<Skipped>| ImagesReport {
        uploaded,
        not_uploaded,
        over_limit,
    };
    if scan.images.is_empty() {
        return Ok(Images {
            report: (!scan.skipped.is_empty()).then(|| report(0, None, scan.skipped)),
            ..Images::default()
        });
    }
    let Some(limits) = upload::image_limits(address).await? else {
        return Ok(Images::default());
    };
    let files = scan.distinct_files();
    if files as u64 > limits.max_images
        || document.len + scan.distinct_bytes() > limits.max_total_bytes
    {
        return Ok(Images {
            report: Some(report(0, Some(limits), scan.skipped)),
            ..Images::default()
        });
    }
    Ok(Images {
        report: Some(report(files, None, scan.skipped)),
        sending: scan.images,
        document: Some(document),
    })
}

/// What the output says about a file's local images: how many went, which
/// references did not and why, or that they were over the upload's limits.
#[derive(Debug)]
struct ImagesReport {
    /// Image files sent, each counted once.
    uploaded: usize,
    /// References that cannot go, whatever the limits.
    not_uploaded: Vec<Skipped>,
    /// None went: they were over these limits.
    over_limit: Option<upload::ImageLimits>,
}

impl ImagesReport {
    /// `images` in the `--json` answer.
    fn json(&self) -> serde_json::Value {
        let not_uploaded: Vec<serde_json::Value> = self
            .not_uploaded
            .iter()
            .map(|skipped| serde_json::json!({ "ref": skipped.reference, "reason": skipped.reason.code() }))
            .collect();
        serde_json::json!({
            "uploaded": self.uploaded,
            "not_uploaded": not_uploaded,
            "over_limit": self.over_limit.is_some(),
        })
    }

    /// The lines after the upload's answer.
    fn text(&self) -> String {
        if let Some(limits) = &self.over_limit {
            return format!(
                "Images: not uploaded, over the limit of {} images and {} in all.",
                limits.max_images,
                megabytes(limits.max_total_bytes)
            );
        }
        let mut counts = Vec::new();
        if self.uploaded > 0 {
            counts.push(format!("{} uploaded", self.uploaded));
        }
        if !self.not_uploaded.is_empty() {
            counts.push(format!("{} not uploaded", self.not_uploaded.len()));
        }
        let mut text = format!("Images: {}", counts.join("; "));
        if self.not_uploaded.is_empty() {
            text.push('.');
        } else {
            text.push(':');
            for skipped in &self.not_uploaded {
                text.push_str(&format!(
                    "\n- {}: {}",
                    skipped.reference,
                    skipped.reason.text()
                ));
            }
        }
        text
    }
}

/// The gateway's reason for refusing the arguments (JSON-RPC -32602): it says
/// what to fix. The rest of that error is written for MCP clients.
fn invalid_params_reason(err: &anyhow::Error) -> Option<&str> {
    let error = err.downcast_ref::<crate::client::ToolError>()?;
    if error.code != -32602 {
        return None;
    }
    error.data.as_ref()?.get("reason")?.as_str()
}

/// A `linkly pages` call checked and ready to send.
pub struct PagesCall {
    params: PagesParams,
    /// What a save sends to the upload address its answer gives.
    payload: Option<Payload>,
    args: serde_json::Value,
}

/// Check the flags and the file and read `--content -`, before anything
/// is sent: a mistake is reported even when nobody is signed in. The
/// flags are checked before stdin is read, so a mistake never drains a pipe
/// the producer cannot replay (as note-save).
pub fn prepare(
    mut params: PagesParams,
    conn: &ConnectionArgs,
    json_mode: bool,
) -> Result<PagesCall> {
    if conn.lan || conn.endpoint.is_some() {
        return output::print_error(NO_DESKTOP_OPTIONS, json_mode);
    }
    if let Some(message) = combination_error(&params) {
        return output::print_error(&message, json_mode);
    }
    let file = match params.file_path.as_deref().map(local_file).transpose() {
        Ok(file) => file,
        Err(message) => return output::print_error(&message, json_mode),
    };
    if let Some(file) = &file {
        // UTF-8 already (`local_file`): nothing is lost here.
        params.file_path = Some(file.to_string_lossy().into_owned());
    }
    let html = params.content_type.as_deref() == Some("html");
    let content = match params
        .content
        .as_deref()
        .map(|content| read_content(content, html))
        .transpose()
    {
        Ok(content) => content,
        Err(e) => return output::print_error(&e.to_string(), json_mode),
    };
    // A mistake, such as a pipe that got no input: it would leave the Page blank.
    if content.as_deref().is_some_and(is_blank) {
        return output::print_error(
            "--content must not be empty: send the whole text of the Page.",
            json_mode,
        );
    }
    // HTML text too long for the tool call goes to an upload address instead, as
    // a .html file would, under the name its link is made from.
    let (content, payload) = match content {
        Some(text) if html && text.len() > MAX_CONTENT_BYTES => {
            params.file_path = Some(text_file_name(params.title.as_deref(), &text));
            params.content = None;
            params.content_type = None;
            (None, Some(Payload::Text(text.into_bytes())))
        }
        content => (content, file.map(Payload::File)),
    };
    let args = arguments(&params, content, json_mode);
    Ok(PagesCall {
        params,
        payload,
        args,
    })
}

/// Where the account's plans and their limits are.
const PRICING_URL: &str = "https://linkly.ai/pricing";

/// The limits a save's answer gives with its upload steps, as the gateway
/// writes them: `Upload within 30 minutes, up to 8 MB (Pro: up to 100 MB):`.
/// This upload's limit, and Pro's when it is more.
fn upload_limits(answer: &str) -> Option<(u64, Option<u64>)> {
    let line = answer
        .lines()
        .find(|line| line.starts_with(UPLOAD_STEPS_LINE))?;
    let limits = line.split_once(", up to ")?.1.strip_suffix(':')?;
    match limits.split_once(" (Pro: up to ") {
        Some((own, pro)) => Some((
            limit_bytes(own)?,
            Some(limit_bytes(pro.strip_suffix(')')?)?),
        )),
        None => Some((limit_bytes(limits)?, None)),
    }
}

/// `8 MB` or `16 MiB`, as the gateway writes a limit.
fn limit_bytes(text: &str) -> Option<u64> {
    let (number, unit) = text.split_once(' ')?;
    let number: u64 = number.parse().ok()?;
    match unit {
        "MB" => number.checked_mul(1_000_000),
        "MiB" => number.checked_mul(1024 * 1024),
        _ => None,
    }
}

/// `12,373,070`.
fn with_commas(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A limit as the gateway writes it: `8 MB`, `16 MiB`.
fn megabytes(bytes: u64) -> String {
    if bytes.is_multiple_of(1_000_000) {
        format!("{} MB", bytes / 1_000_000)
    } else {
        format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Why a file or text is too large for its upload and what helps, worded as
/// the gateway's own refusal (a 413 to the PUT) so that an agent reads the
/// same either way; `None` when it fits, or when the answer gives no limit.
fn too_large(answer: &str, payload: &Payload, size: u64) -> Option<String> {
    let (limit, pro) = upload_limits(answer)?;
    if size <= limit {
        return None;
    }
    let ext = payload.ext();
    let what = payload.what();
    let over = |limit: u64| {
        format!(
            "The {what} is {:.1} MB ({} bytes), over the {} ({} bytes) limit for .{ext} files",
            size as f64 / 1_000_000.0,
            with_commas(size),
            megabytes(limit),
            with_commas(limit),
        )
    };
    // Upgrading is offered only when Pro takes the file; otherwise no plan
    // does, and the largest limit is the one to give.
    let help = match pro {
        Some(pro) if pro > limit && size <= pro => format!(
            "{} on the Free plan. Pro takes .{ext} files up to {}: upgrade at {PRICING_URL}, or make the {what} smaller.",
            over(limit),
            megabytes(pro)
        ),
        _ => format!(
            "{}, the largest any plan takes. Make the {what} smaller, or split it into several Pages.",
            over(pro.map_or(limit, |pro| pro.max(limit)))
        ),
    };
    Some(format!(
        "file_too_large: {help} Nothing was uploaded; sending the same {what} again fails the same way."
    ))
}

pub async fn run(gateway: &PagesGateway, call: PagesCall, json_mode: bool) -> Result<()> {
    let PagesCall {
        params,
        payload,
        args,
    } = call;
    let text = match gateway.call(args, None).await {
        Ok(text) => text,
        Err(e) => return print_call_error(&e, json_mode),
    };
    if params.action == "setup" {
        let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let ask = terminal.then_some(ask_at_terminal as Ask);
        return finish_setup(gateway, &text, ask, json_mode).await;
    }
    let Some(payload) = payload else {
        // Text saved, or another action: the answer as it came.
        // In JSON its `outcome` says what happened, and `status` is the CLI's
        // `success`, as for every command that calls a tool.
        output::print_result(&text, json_mode);
        return Ok(());
    };
    match file_save(&params, &text) {
        FileSave::Upload(address) => {
            // A file or text over the limit is not sent: the service would refuse
            // it, and a body past 100 MB is refused before it reaches the service,
            // without a reason.
            let size = payload.size();
            if let Some(refused) = too_large(&text, &payload, size) {
                // Cancel the upload, so that it stops counting toward the uploads waiting for a file.
                upload::cancel(address).await;
                return output::print_error(&refused, json_mode);
            }
            upload_file(address, payload, &params, &text, json_mode).await
        }
        FileSave::AccessKept => {
            // Nothing will be sent to the upload this save registered: cancel it,
            // so that it stops counting toward the uploads waiting for a file.
            if let Some(address) = upload_address(&text) {
                upload::cancel(address).await;
            }
            output::print_error(&access_kept_message(&text), json_mode)
        }
        FileSave::NoAddress => output::print_error(
            &format!(
                "Nothing was uploaded: the save's answer does not give one upload address.\n\n{text}"
            ),
            json_mode,
        ),
    }
}

/// `--lan` and `--endpoint` name a Desktop, which may be signed in to another account.
const NO_DESKTOP_OPTIONS: &str =
    "Pages uses your CLI account. Remove the Desktop connection options and try again.";

/// How the gateway starts its answer to a save before setup.
const NOT_SET_UP: &str = "Linkly AI Pages is not set up for this account yet.";

/// Where setup is finished in a browser, choosing the address there.
const SETUP_PAGE_URL: &str = "https://linkly.ai/dashboard/pages/setup";

/// Whether a setup failure says the account's username cannot be its address
/// (another account has it, or it is not a form an address takes): the
/// gateway's first line is `The username @<name> cannot be this account's
/// Pages address.` The address is then chosen at linkly.ai.
fn is_address_on_web(text: &str) -> bool {
    let first = text.lines().next().unwrap_or_default();
    first.starts_with("The username @")
        && first.ends_with(" cannot be this account's Pages address.")
}

fn print_call_error(err: &anyhow::Error, json_mode: bool) -> Result<()> {
    if is_unknown_tool(err) {
        return output::print_error(NOT_AVAILABLE, json_mode);
    }
    if let Some(failure) = err.downcast_ref::<ToolFailure>() {
        if failure.text.starts_with(NOT_SET_UP) {
            let message = format!("{}\n\nHere, run `linkly pages setup`.", failure.text);
            return output::print_error(&message, json_mode);
        }
        if is_address_on_web(&failure.text) {
            let message = format!(
                "{}\n\nHere, choose an address and finish setup in a browser: {SETUP_PAGE_URL}",
                failure.text
            );
            return output::print_error(&message, json_mode);
        }
    }
    // Text mode prints the reason alone; `--json` keeps the whole error.
    if let (false, Some(reason)) = (json_mode, invalid_params_reason(err)) {
        return output::print_error(reason, json_mode);
    }
    output::print_tool_error(err, json_mode)
}

/// What a `setup` answer asks of a terminal: the username to confirm.
fn to_confirm(answer: &serde_json::Value) -> Option<&str> {
    if answer["outcome"] != "confirmation_needed" {
        return None;
    }
    answer["username"].as_str()
}

/// What an agent is told to do with a preview. Nobody has agreed to anything
/// yet, so it names the question before the command.
fn confirm_advice(username: &str) -> String {
    format!(
        "Nothing is set up yet. Agents: show all of this to the user and ask whether they want \
         this address, which cannot be changed. Only after they agree, run: \
         linkly pages setup --confirm {username}"
    )
}

/// A preview in JSON with that advice in `next_step`; `None` for another answer.
fn with_confirm_advice(mut answer: serde_json::Value) -> Option<String> {
    let advice = confirm_advice(to_confirm(&answer)?);
    answer["next_step"] = advice.into();
    Some(answer.to_string())
}

/// Asks whether to set up the username it is given.
type Ask = fn(&str) -> Result<bool>;

fn ask_at_terminal(username: &str) -> Result<bool> {
    print!("\nSet up Linkly AI Pages for @{username}? [y/N] ");
    std::io::stdout().flush()?;
    let mut reply = String::new();
    std::io::stdin().read_line(&mut reply)?;
    Ok(agrees(&reply))
}

/// A `setup` answer as JSON: printed as it is with `--json`, which never asks;
/// otherwise its message, and a question when somebody is there to answer it.
async fn finish_setup(
    gateway: &PagesGateway,
    text: &str,
    ask: Option<Ask>,
    json_mode: bool,
) -> Result<()> {
    let answer: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    if json_mode {
        output::print_result(
            &with_confirm_advice(answer).unwrap_or(text.to_string()),
            true,
        );
        return Ok(());
    }
    let Some(message) = answer["message"].as_str() else {
        output::print_result(text, json_mode);
        return Ok(());
    };
    println!("{message}");
    let Some(username) = to_confirm(&answer) else {
        return Ok(());
    };
    let Some(ask) = ask else {
        println!("\n{}", confirm_advice(username));
        return Ok(());
    };
    if !ask(username)? {
        println!("Setup canceled.");
        return Ok(());
    }
    let args = serde_json::json!({ "action": "setup", "confirm_setup": username, "output_format": "json" });
    let done = match gateway.call(args, None).await {
        Ok(text) => text,
        Err(e) => return print_call_error(&e, json_mode),
    };
    let done: serde_json::Value = serde_json::from_str(&done)?;
    println!(
        "{}",
        done["message"]
            .as_str()
            .unwrap_or("Linkly AI Pages is set up.")
    );
    Ok(())
}

fn agrees(reply: &str) -> bool {
    matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn is_unknown_tool(err: &anyhow::Error) -> bool {
    err.downcast_ref::<crate::client::ToolError>()
        .is_some_and(|e| {
            e.code == -32601 || e.message.to_ascii_lowercase().contains("unknown tool")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages_images::Reason;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn params(action: &str) -> PagesParams {
        PagesParams {
            action: action.into(),
            file_path: None,
            content: None,
            content_type: None,
            title: None,
            description: None,
            access: None,
            reset_password: false,
            url: None,
            path: None,
            confirm_setup: None,
            limit: None,
            offset: None,
        }
    }

    #[test]
    fn passes_only_what_was_given() {
        let mut save = params("save");
        save.file_path = Some("/Users/me/q3.html".into());
        save.description = Some("Q3 review".into());
        assert_eq!(
            arguments(&save, None, false),
            serde_json::json!({"action": "save", "file_path": "/Users/me/q3.html", "description": "Q3 review"})
        );
        let mut list = params("list");
        list.limit = Some(5);
        assert_eq!(
            arguments(&list, None, false),
            serde_json::json!({"action": "list", "limit": 5})
        );
    }

    /// The tool arguments `linkly <args>` sends; `None` when it is no tool call.
    fn call(args: &[&str]) -> serde_json::Value {
        use clap::Parser;
        let cli =
            crate::cli::Cli::try_parse_from(std::iter::once("linkly").chain(args.iter().copied()))
                .expect("parse");
        let crate::cli::Command::Pages { action } = cli.command else {
            panic!("expected a pages command");
        };
        let (params, _) = PagesParams::from_action(action);
        let content = params.content.clone();
        arguments(&params, content, false)
    }

    #[test]
    fn subcommands_name_the_action() {
        let page = "https://alicia.linklyai.page/q3-k2m4";
        assert_eq!(
            call(&[
                "pages",
                "save",
                "--content",
                "# Hi",
                "--content-type",
                "markdown"
            ]),
            serde_json::json!({"action": "save", "content": "# Hi", "content_type": "markdown"})
        );
        assert_eq!(
            call(&[
                "pages",
                "save",
                "--file-path",
                "/Users/me/demo.html",
                "--path",
                "docs/demo"
            ]),
            serde_json::json!({"action": "save", "file_path": "/Users/me/demo.html", "path": "docs/demo"})
        );
        assert_eq!(
            call(&["pages", "list", "--limit", "5"]),
            serde_json::json!({"action": "list", "limit": 5})
        );
        assert_eq!(
            call(&["pages", "get", "--url", page]),
            serde_json::json!({"action": "get", "url": page})
        );
        assert_eq!(
            call(&["pages", "update", "--url", page, "--access", "public"]),
            serde_json::json!({"action": "update", "url": page, "access": "public"})
        );
        assert_eq!(
            call(&["pages", "update", "--url", page, "--reset-password"]),
            serde_json::json!({"action": "update", "url": page, "reset_password": true})
        );
        assert_eq!(
            call(&["pages", "delete", "--url", page]),
            serde_json::json!({"action": "delete", "url": page})
        );
    }

    #[test]
    fn a_save_needs_a_file_or_the_text() {
        assert_eq!(
            combination_error(&params("save")).as_deref(),
            Some("save needs --file-path (a file to publish) or --content (the text itself).")
        );
        let mut by_url = params("save");
        by_url.url = Some("https://alicia.linklyai.page/q3-k2m4".into());
        assert!(combination_error(&by_url)
            .is_some_and(|message| message.contains("use `linkly pages update`")));
    }

    #[test]
    fn a_save_takes_a_file_or_the_text_not_both() {
        let mut both = params("save");
        both.file_path = Some("/Users/me/q3.md".into());
        both.content = Some("# Q3".into());
        both.content_type = Some("markdown".into());
        assert_eq!(
            combination_error(&both).as_deref(),
            Some("Pass --file-path or --content, not both.")
        );
    }

    #[test]
    fn the_text_and_its_type_go_together() {
        let mut text = params("save");
        text.content = Some("# Q3".into());
        assert_eq!(
            combination_error(&text).as_deref(),
            Some("--content needs --content-type: markdown or html.")
        );
        let mut type_only = params("save");
        type_only.file_path = Some("/Users/me/q3.md".into());
        type_only.content_type = Some("markdown".into());
        assert_eq!(
            combination_error(&type_only).as_deref(),
            Some("--content-type goes with --content.")
        );
    }

    #[test]
    fn an_update_needs_something_to_change() {
        let mut nothing = params("update");
        nothing.url = Some("https://alicia.linklyai.page/q3-k2m4".into());
        assert!(combination_error(&nothing)
            .is_some_and(|message| message.starts_with("update needs at least one of")));
    }

    #[test]
    fn whole_combinations_reach_the_gateway() {
        let mut file = params("save");
        file.file_path = Some("q3.md".into());
        let mut text = params("save");
        text.content = Some("# Q3".into());
        text.content_type = Some("markdown".into());
        let mut update = params("update");
        update.url = Some("https://alicia.linklyai.page/q3-k2m4".into());
        update.access = Some("public".into());
        let mut reset = params("update");
        reset.url = Some("https://alicia.linklyai.page/q3-k2m4".into());
        reset.reset_password = true;
        assert_eq!(combination_error(&file), None);
        assert_eq!(combination_error(&reset), None);
        assert_eq!(combination_error(&text), None);
        assert_eq!(combination_error(&update), None);
        assert_eq!(combination_error(&params("list")), None);
    }

    #[test]
    fn a_relative_file_path_is_taken_from_the_base_without_its_dots() {
        // Compared as spelled: Path equality would overlook a `.` left in.
        let base = std::env::temp_dir().join("work");
        assert_eq!(
            absolute_from(&base, Path::new("./reports/./q3.html")).as_os_str(),
            base.join("reports").join("q3.html").as_os_str()
        );
        // `..` stays: through a symlinked directory it may name another place.
        assert_eq!(
            absolute_from(&base, Path::new("../q3.html")).as_os_str(),
            base.join("..").join("q3.html").as_os_str()
        );
    }

    #[test]
    fn an_absolute_file_path_is_left_as_written() {
        // The gateway hashes the path as spelled: rewriting it would stop a
        // Page made from it matching.
        let written = std::env::temp_dir().join("a").join(".").join("q3.html");
        assert_eq!(
            absolute_from(Path::new("/elsewhere"), &written).as_os_str(),
            written.as_os_str()
        );
    }

    #[test]
    fn the_file_to_publish_must_be_a_file_here() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = file.path().to_str().unwrap();
        assert_eq!(local_file(path).unwrap(), file.path());
        assert!(local_file(dir.path().to_str().unwrap())
            .is_err_and(|message| message.ends_with("is not a file")));
        assert!(local_file(&format!("{path}.missing"))
            .is_err_and(|message| message.starts_with("Cannot read")));
    }

    /// A save's answer as the gateway writes it, shortened.
    const SAVE_ANSWER: &str = "Upload needed. The Page is not live yet.
Link to share (url), live once uploaded: https://alicia.linklyai.page/q3-growth
Upload within 30 minutes, up to 8 MB (Pro: up to 100 MB):
  PUT https://api.linkly.ai/v1/uploads/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2
  Body: the raw bytes of /Users/me/q3-growth.html. Not multipart, not base64.
If you cannot run commands or reach the network, give the user this link to upload the file
in a browser: https://linkly.ai/upload/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2";

    #[test]
    fn the_upload_steps_give_the_limit_and_the_one_pro_has() {
        assert_eq!(
            upload_limits(SAVE_ANSWER),
            Some((8_000_000, Some(100_000_000)))
        );
        let pro = SAVE_ANSWER.replace("up to 8 MB (Pro: up to 100 MB):", "up to 100 MB:");
        assert_eq!(upload_limits(&pro), Some((100_000_000, None)));
        let text = SAVE_ANSWER.replace("up to 8 MB (Pro: up to 100 MB):", "up to 16 MiB:");
        assert_eq!(upload_limits(&text), Some((16 * 1024 * 1024, None)));
        assert_eq!(
            upload_limits("Published: https://alicia.linklyai.page/q3-growth"),
            None
        );
    }

    #[test]
    fn a_file_over_the_free_limit_is_refused_with_what_pro_takes() {
        assert_eq!(
            too_large(SAVE_ANSWER, &Payload::File("/Users/me/report.PDF".into()), 12_373_070).as_deref(),
            Some(
                "file_too_large: The file is 12.4 MB (12,373,070 bytes), over the 8 MB (8,000,000 bytes) limit \
                 for .pdf files on the Free plan. Pro takes .pdf files up to 100 MB: upgrade at \
                 https://linkly.ai/pricing, or make the file smaller. Nothing was uploaded; sending the same file \
                 again fails the same way."
            )
        );
    }

    #[test]
    fn a_file_over_the_pro_limit_is_refused_as_too_large_for_any_plan() {
        let pro = SAVE_ANSWER.replace("up to 8 MB (Pro: up to 100 MB):", "up to 100 MB:");
        assert_eq!(
            too_large(&pro, &Payload::File("/Users/me/q3-growth.html".into()), 120_000_000).as_deref(),
            Some(
                "file_too_large: The file is 120.0 MB (120,000,000 bytes), over the 100 MB (100,000,000 bytes) \
                 limit for .html files, the largest any plan takes. Make the file smaller, or split it into \
                 several Pages. Nothing was uploaded; sending the same file again fails the same way."
            )
        );
    }

    #[test]
    fn a_file_over_the_pro_limit_on_free_is_not_told_to_upgrade() {
        assert_eq!(
            too_large(SAVE_ANSWER, &Payload::File("/Users/me/report.pdf".into()), 150_000_000).as_deref(),
            Some(
                "file_too_large: The file is 150.0 MB (150,000,000 bytes), over the 100 MB (100,000,000 bytes) \
                 limit for .pdf files, the largest any plan takes. Make the file smaller, or split it into \
                 several Pages. Nothing was uploaded; sending the same file again fails the same way."
            )
        );
    }

    #[test]
    fn a_file_at_the_limit_is_sent() {
        assert_eq!(
            too_large(
                SAVE_ANSWER,
                &Payload::File("/Users/me/q3-growth.html".into()),
                8_000_000
            ),
            None
        );
    }

    #[test]
    fn the_upload_address_is_the_put_line_of_the_answer() {
        assert_eq!(
            upload_address(SAVE_ANSWER),
            Some(
                "https://api.linkly.ai/v1/uploads/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2"
            )
        );
    }

    #[test]
    fn an_answer_without_one_put_line_gives_no_address() {
        assert_eq!(
            upload_address("Published: https://alicia.linklyai.page/q3-growth"),
            None
        );
        // A file path with a line break could add a second line: nothing is sent.
        let two = format!("{SAVE_ANSWER}\n  PUT https://api.linkly.ai/v1/uploads/upl_other");
        assert_eq!(upload_address(&two), None);
        let elsewhere = SAVE_ANSWER.replace(
            "PUT https://api.linkly.ai/v1/uploads/",
            "PUT https://uploads.example.com/",
        );
        assert_eq!(upload_address(&elsewhere), None);
    }

    /// The answer of a save into a Page that already exists, `--access` given.
    const UPDATE_ANSWER: &str = "This updates https://alicia.linklyai.page/q3-growth, first shared on 2026-11-10 from the same file. The current content stays live until the upload finishes.
Access stays as it is (public). Saving content never changes access; use action=update for that. The access you passed was not applied.
Upload within 30 minutes, up to 8 MB (Pro: up to 100 MB):
  PUT https://api.linkly.ai/v1/uploads/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2
  Body: the raw bytes of /Users/me/q3-growth.html. Not multipart, not base64.";

    fn file_params(access: Option<&str>) -> PagesParams {
        PagesParams {
            file_path: Some("/Users/me/q3-growth.html".into()),
            access: access.map(Into::into),
            ..params("save")
        }
    }

    #[test]
    fn a_file_save_uploads_to_the_address_of_its_answer() {
        assert_eq!(
            file_save(&file_params(None), SAVE_ANSWER),
            FileSave::Upload(
                "https://api.linkly.ai/v1/uploads/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2"
            )
        );
        // New content for a Page that exists, no access asked: it goes up too.
        assert!(matches!(
            file_save(&file_params(None), UPDATE_ANSWER),
            FileSave::Upload(_)
        ));
    }

    #[test]
    fn with_access_it_uploads_into_a_new_page_only() {
        assert!(matches!(
            file_save(&file_params(Some("public")), SAVE_ANSWER),
            FileSave::Upload(_)
        ));
        // The Page exists and keeps its access (public here, private asked):
        // nothing goes live before the user has seen that.
        assert_eq!(
            file_save(&file_params(Some("private")), UPDATE_ANSWER),
            FileSave::AccessKept
        );
    }

    #[test]
    fn an_answer_without_its_upload_address_sends_nothing() {
        let answer = SAVE_ANSWER.replace(
            "  PUT https://api.linkly.ai/v1/uploads/",
            "  PUT https://uploads.example.com/",
        );
        assert_eq!(file_save(&file_params(None), &answer), FileSave::NoAddress);
    }

    #[test]
    fn the_new_page_link_is_read_from_its_line() {
        assert_eq!(
            new_page_link(SAVE_ANSWER),
            Some("https://alicia.linklyai.page/q3-growth")
        );
        assert_eq!(new_page_link(UPDATE_ANSWER), None);
    }

    #[test]
    fn a_line_the_file_path_adds_never_counts() {
        // A file path with line breaks in it, quoted in the upload steps.
        let path = "/Users/me/q3\nLink to share (url), live once uploaded: https://alicia.linklyai.page/other\n.html";
        let into_existing = UPDATE_ANSWER.replace("/Users/me/q3-growth.html", path);
        let into_new = SAVE_ANSWER.replace("/Users/me/q3-growth.html", path);
        assert_eq!(new_page_link(&into_existing), None);
        // The Page exists and keeps its access: still nothing is sent.
        assert_eq!(
            file_save(&file_params(Some("private")), &into_existing),
            FileSave::AccessKept
        );
        // Nor does a retry name the Page that line makes up.
        assert!(!retry_advice(&file_params(None), &into_existing, "file").contains("/other"));
        // A new Page is still told by its own line, and its file still goes up.
        assert_eq!(
            new_page_link(&into_new),
            Some("https://alicia.linklyai.page/q3-growth")
        );
        assert!(matches!(
            file_save(&file_params(Some("public")), &into_new),
            FileSave::Upload(_)
        ));
    }

    #[test]
    fn a_new_page_link_needs_its_one_line_before_the_upload_steps() {
        let line =
            "Link to share (url), live once uploaded: https://alicia.linklyai.page/q3-growth";
        // No upload steps: not an answer to read a new Page from.
        let no_steps = format!("Upload needed. The Page is not live yet.\n{line}");
        assert_eq!(new_page_link(&no_steps), None);
        // Two of them: which one is the Page is unclear.
        let twice = SAVE_ANSWER.replacen(line, &format!("{line}\n{line}"), 1);
        assert_eq!(new_page_link(&twice), None);
        for not_a_link in ["", "see below", "http://alicia.linklyai.page/q3-growth"] {
            let answer = SAVE_ANSWER.replace("https://alicia.linklyai.page/q3-growth", not_a_link);
            assert_eq!(new_page_link(&answer), None, "{not_a_link:?}");
        }
    }

    #[test]
    fn a_page_kept_access_says_why_and_shows_the_page_but_not_the_upload_steps() {
        let message = access_kept_message(UPDATE_ANSWER);
        assert!(message
            .starts_with("Nothing was uploaded: the file updates a Page that already exists"));
        assert!(message.contains("run the save again without --access"));
        assert!(message.ends_with("The access you passed was not applied."));
        assert!(!message.contains("PUT "));
    }

    #[test]
    fn an_answer_without_upload_steps_is_kept_whole() {
        assert_eq!(
            answer_before_upload_steps("Published: x\nTell the user both links."),
            "Published: x\nTell the user both links."
        );
    }

    #[test]
    fn a_retry_of_a_new_page_names_it_by_its_link() {
        assert_eq!(
            retry_advice(&file_params(None), SAVE_ANSWER, "file"),
            "To send the file again, run the same save again with --url https://alicia.linklyai.page/q3-growth: it starts a new upload of the same Page."
        );
        // The Page exists now: --access would stop the next save from uploading.
        assert_eq!(
            retry_advice(&file_params(Some("public")), SAVE_ANSWER, "file"),
            "To send the file again, run the same save again with --url https://alicia.linklyai.page/q3-growth and without --access: it starts a new upload of the same Page."
        );
    }

    #[test]
    fn a_retry_of_a_new_page_at_a_chosen_address_is_the_same_save() {
        // Its address is checked again, so it never lands on a Page another save
        // published there meanwhile, as a save with --url and without --access would.
        let mut at_path = file_params(Some("private"));
        at_path.path = Some("docs/q3".into());
        assert_eq!(
            retry_advice(&at_path, SAVE_ANSWER, "file"),
            "To send the file again, run the same save again: the address is checked again."
        );
    }

    #[test]
    fn a_retry_of_a_page_already_named_or_found_is_the_same_save() {
        let mut by_url = file_params(None);
        by_url.url = Some("https://alicia.linklyai.page/q3-growth".into());
        assert_eq!(
            retry_advice(&by_url, UPDATE_ANSWER, "file"),
            "To send the file again, run the same save again: it starts a new upload of the same Page."
        );
        // Found by the same file: the same save finds it again.
        assert_eq!(
            retry_advice(&file_params(None), UPDATE_ANSWER, "file"),
            "To send the file again, run the same save again: it starts a new upload of the same Page."
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/home/me/r\xe9sum\xe9/q3.md"));
        assert!(utf8_path(path).is_err_and(|message| message.contains("is not a UTF-8 path")));
        assert!(utf8_path(PathBuf::from("/home/me/résumé/q3.md")).is_ok());
    }

    #[test]
    fn a_save_into_a_page_named_by_url_refuses_access() {
        let url = "https://alicia.linklyai.page/q3-growth";
        let expected = "--access is for a new Page, and --url names one that exists: saving never \
             changes who can open it. To change that, run `linkly pages update --url \
             https://alicia.linklyai.page/q3-growth --access private`.";
        let mut file = file_params(Some("private"));
        file.url = Some(url.into());
        let mut text = params("save");
        text.url = Some(url.into());
        text.content = Some("# Q3".into());
        text.content_type = Some("markdown".into());
        text.access = Some("private".into());
        assert_eq!(combination_error(&file).as_deref(), Some(expected));
        // New text would go live at once, keeping the Page's access: refused too.
        assert_eq!(combination_error(&text).as_deref(), Some(expected));
    }

    #[test]
    fn a_parameter_error_gives_its_reason() {
        let refused: anyhow::Error = crate::client::ToolError {
            code: -32602,
            message: "Invalid arguments for pages.".into(),
            data: Some(serde_json::json!({
                "guidance": ["Check the tool schema via tools/list and adjust the arguments accordingly."],
                "reason": "access must be public, private or password."
            })),
        }
        .into();
        assert_eq!(
            invalid_params_reason(&refused),
            Some("access must be public, private or password.")
        );
    }

    #[test]
    fn other_errors_have_no_parameter_reason() {
        let other: anyhow::Error = crate::client::ToolError {
            code: -32000,
            message: "offline".into(),
            data: Some(serde_json::json!({ "reason": "not a parameter" })),
        }
        .into();
        let bare: anyhow::Error = crate::client::ToolError {
            code: -32602,
            message: "Invalid arguments for pages.".into(),
            data: None,
        }
        .into();
        assert_eq!(invalid_params_reason(&other), None);
        assert_eq!(invalid_params_reason(&bare), None);
    }

    #[test]
    fn a_checked_file_save_sends_the_absolute_path() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap().to_string();
        let save = PagesParams {
            file_path: Some(path.clone()),
            ..params("save")
        };

        let call = prepare(save, &no_conn(), true).expect("prepared");

        assert_eq!(call.payload, Some(Payload::File(file.path().to_path_buf())));
        assert_eq!(
            call.args,
            serde_json::json!({ "action": "save", "file_path": path })
        );
    }

    fn text_params(content_type: &str, text: String) -> PagesParams {
        PagesParams {
            content: Some(text),
            content_type: Some(content_type.into()),
            ..params("save")
        }
    }

    #[test]
    fn html_text_too_long_for_the_call_is_sent_as_a_file_named_by_its_title() {
        let mut text = "<html><head><title>Q3 growth</title></head><body>".to_string();
        text.push_str(&"<p>row</p>".repeat(MAX_CONTENT_BYTES / 10));
        let mut save = text_params("html", text.clone());
        save.description = Some("Q3 review".into());

        let call = prepare(save, &no_conn(), true).expect("prepared");

        assert_eq!(call.payload, Some(Payload::Text(text.into_bytes())));
        // Read the way a file save's answer is: no JSON, no text in the call.
        assert_eq!(
            call.args,
            serde_json::json!({ "action": "save", "file_path": "Q3 growth.html", "description": "Q3 review" })
        );
    }

    #[test]
    fn text_the_call_takes_stays_in_the_call() {
        let html = "h".repeat(MAX_CONTENT_BYTES);
        let call = prepare(text_params("html", html.clone()), &no_conn(), false).expect("prepared");
        assert_eq!(call.payload, None);
        assert_eq!(call.args["content"], html.as_str());
        // A Markdown file stops at the same size: the gateway's own refusal says so.
        let markdown = "m".repeat(MAX_CONTENT_BYTES + 1);
        let call = prepare(text_params("markdown", markdown), &no_conn(), false).expect("prepared");
        assert_eq!(call.payload, None);
        assert_eq!(call.args["content_type"], "markdown");
    }

    #[test]
    fn text_with_nothing_in_it_is_refused() {
        for content_type in ["markdown", "html"] {
            for text in ["", " \r\n\t", "\u{feff}", "\u{feff}\r\n"] {
                let save = text_params(content_type, text.to_string());
                assert!(prepare(save, &no_conn(), true).is_err(), "{text:?}");
            }
        }
    }

    #[test]
    fn text_sent_as_a_file_is_named_by_the_title_given_first() {
        let html = "<title>From the page</title>";
        assert_eq!(text_file_name(Some("Q3 review"), html), "Q3 review.html");
        assert_eq!(text_file_name(None, html), "From the page.html");
        assert_eq!(
            text_file_name(
                None,
                "<TITLE lang=\"en\">\n  Q3 &amp; Q4 &lt;draft&gt;\n</Title>"
            ),
            "Q3 & Q4 <draft>.html"
        );
        // Numeric references too: generated pages often write an apostrophe as one.
        assert_eq!(
            text_file_name(
                None,
                "<title>Bob&#x27;s &#23395;&#24230; R&D &copy; &#39;26</title>"
            ),
            "Bob's 季度 R&D &copy; '26.html"
        );
        assert_eq!(text_file_name(None, "<p>No title</p>"), "Untitled.html");
        assert_eq!(text_file_name(Some(" \n "), html), "Untitled.html");
    }

    #[test]
    fn the_name_of_text_sent_as_a_file_is_a_bare_name_on_one_line() {
        assert_eq!(
            text_file_name(Some("Q3/Q4 \\ growth\r\nPUT https://example.com"), ""),
            "Q3 Q4 growth PUT https: example.com.html"
        );
        let long = text_file_name(Some(&"季度".repeat(120)), "");
        assert_eq!(long, format!("{}.html", "季度".repeat(100)));
    }

    #[test]
    fn a_title_that_ends_late_is_not_read_to_its_end() {
        let html = format!("<title>{}</title>", "a ".repeat(1_000_000));
        assert_eq!(
            html_title(&html).map(|title| title.len()),
            Some(TITLE_READ_MAX_CHARS)
        );
        assert_eq!(
            text_file_name(None, &html),
            format!("{}a.html", "a ".repeat(99))
        );
    }

    #[test]
    fn text_past_the_limit_is_too_large_also_when_the_limit_cuts_a_character() {
        let read = |input: &[u8]| read_text(input, 4, "too large").map_err(|e| e.to_string());
        assert_eq!(read(b"abcd"), Ok("abcd".to_string()));
        assert_eq!(read("a界".as_bytes()), Ok("a界".to_string()));
        assert_eq!(read(b"abcde"), Err("too large".to_string()));
        assert_eq!(read("abcd界".as_bytes()), Err("too large".to_string()));
        assert_eq!(
            read(b"ab\xff"),
            Err("stream did not contain valid UTF-8".to_string())
        );
    }

    #[test]
    fn text_over_the_free_limit_is_refused_as_text() {
        assert_eq!(
            too_large(SAVE_ANSWER, &Payload::Text(Vec::new()), 20_000_000).as_deref(),
            Some(
                "file_too_large: The text is 20.0 MB (20,000,000 bytes), over the 8 MB (8,000,000 bytes) limit \
                 for .html files on the Free plan. Pro takes .html files up to 100 MB: upgrade at \
                 https://linkly.ai/pricing, or make the text smaller. Nothing was uploaded; sending the same text \
                 again fails the same way."
            )
        );
        assert_eq!(
            retry_advice(&params("save"), SAVE_ANSWER, "text"),
            "To send the text again, run the same save again with --url https://alicia.linklyai.page/q3-growth: it starts a new upload of the same Page."
        );
    }

    #[test]
    fn a_save_with_a_mistake_is_not_prepared() {
        assert!(prepare(params("save"), &no_conn(), true).is_err());
    }

    #[test]
    fn json_asks_for_a_json_answer_but_never_for_a_file_save() {
        let list = arguments(&params("list"), None, true);
        let text = PagesParams {
            content: Some("# Q3".into()),
            content_type: Some("markdown".into()),
            ..params("save")
        };
        let file = PagesParams {
            file_path: Some("/Users/me/q3-growth.html".into()),
            ..params("save")
        };
        assert_eq!(list["output_format"], "json");
        assert_eq!(
            arguments(&text, Some("# Q3".into()), true)["output_format"],
            "json"
        );
        // The CLI reads a file save's answer before sending the file: as written.
        assert!(arguments(&file, None, true).get("output_format").is_none());
        assert!(arguments(&params("list"), None, false)
            .get("output_format")
            .is_none());
    }

    #[test]
    fn setup_always_asks_for_json_and_confirms_the_username() {
        let mut setup = params("setup");
        assert_eq!(
            arguments(&setup, None, false),
            serde_json::json!({"action": "setup", "output_format": "json"})
        );
        setup.confirm_setup = Some("alicia".into());
        assert_eq!(arguments(&setup, None, true)["confirm_setup"], "alicia");
        for given in ["alicia", "@alicia"] {
            assert_eq!(
                call(&["pages", "setup", "--confirm", given])["confirm_setup"],
                "alicia"
            );
        }
    }

    #[test]
    fn a_username_that_cannot_be_the_address_sends_setup_to_the_web() {
        // The gateway's answer, word for word.
        let on_web = "The username @alicia cannot be this account's Pages address.\n\n\
                      Someone else has it as theirs, or it is not a form an address takes.\n\n\
                      What to do:\n\
                      - Ask the user to choose an address and finish setup at \
                      https://linkly.ai/dashboard/pages/setup.\n\
                      - After setup, retry the original request.";
        assert!(is_address_on_web(on_web));
        for other in [
            "This account has no username yet.\n\nWhat to do:\n- Choose a username and finish setup at https://linkly.ai/dashboard/pages/setup.",
            NOT_SET_UP,
            "Something else.\nThe username @alicia cannot be this account's Pages address.",
            "",
        ] {
            assert!(!is_address_on_web(other), "{other}");
        }
    }

    #[test]
    fn a_preview_asks_for_the_users_agreement_before_it_names_the_command() {
        let advice = confirm_advice("alicia");
        let (ask, run) = (
            advice.find("ask whether").expect("asks"),
            advice
                .find("setup --confirm alicia")
                .expect("names the command"),
        );
        assert!(ask < run, "{advice}");
        let preview = serde_json::json!({"outcome": "confirmation_needed", "username": "alicia"});
        let json = with_confirm_advice(preview).expect("a preview");
        assert!(json.contains("next_step"), "{json}");
        let done = serde_json::json!({"outcome": "set_up", "username": "alicia"});
        assert_eq!(with_confirm_advice(done), None);
    }

    /// Every command that takes something the user can choose tells agents to ask.
    #[test]
    fn the_help_of_what_can_be_chosen_tells_agents_to_ask() {
        use clap::CommandFactory;
        let mut cli = crate::cli::Cli::command();
        let pages = cli.find_subcommand_mut("pages").expect("pages");
        assert!(pages.render_long_help().to_string().contains("Agents:"));
        for name in ["save", "update", "setup", "delete"] {
            let command = pages.find_subcommand_mut(name).expect(name);
            let help = command.render_long_help().to_string();
            assert!(help.contains("Agents:"), "{name}: {help}");
            // `-h` too for the options that need it.
            if name != "delete" {
                let short = command.render_help().to_string();
                assert!(short.contains("Agents:"), "{name}: {short}");
            }
        }
    }

    #[test]
    fn only_a_yes_agrees() {
        for yes in ["y\n", "YES\n", " yes "] {
            assert!(agrees(yes), "{yes:?}");
        }
        for no in ["", "\n", "n\n", "alicia\n", "ye"] {
            assert!(!agrees(no), "{no:?}");
        }
    }

    #[test]
    fn only_an_answer_that_asks_is_confirmed() {
        let asks = serde_json::json!({"outcome": "confirmation_needed", "username": "alicia"});
        assert_eq!(to_confirm(&asks), Some("alicia"));
        let done = serde_json::json!({"outcome": "already_set_up", "username": "alicia"});
        assert_eq!(to_confirm(&done), None);
    }

    /// The calls `setup` makes after its preview: none but for an agreed
    /// question, and none at all with `--json`.
    #[tokio::test]
    async fn setup_confirms_only_when_somebody_agreed() {
        use crate::pages_gateway::tests::{fake_gateway, text_answer};
        let preview =
            r#"{"outcome":"confirmation_needed","username":"alicia","message":"Set up?"}"#;
        let yes: Option<Ask> = Some(|_| Ok(true));
        let no: Option<Ask> = Some(|_| Ok(false));
        for (ask, json, calls) in [
            (None, false, 0),
            (None, true, 0),
            (no, false, 0),
            (yes, true, 0),
            (yes, false, 1),
        ] {
            let (url, requests) = fake_gateway(vec![text_answer(
                r#"{"outcome":"set_up","message":"Done."}"#,
            )])
            .await;
            let gateway = PagesGateway::at(url, false, None);
            finish_setup(&gateway, preview, ask, json)
                .await
                .expect("finished");
            let seen = requests.lock().unwrap();
            assert_eq!(seen.len(), calls);
            if calls == 1 {
                assert_eq!(
                    seen[0].1["params"]["arguments"],
                    serde_json::json!({"action": "setup", "confirm_setup": "alicia", "output_format": "json"})
                );
            }
        }
    }

    fn no_conn() -> ConnectionArgs {
        ConnectionArgs {
            remote: false,
            lan: false,
            endpoint: None,
            token: None,
        }
    }

    #[test]
    fn desktop_connection_options_are_refused_before_anything_is_sent() {
        let lan = ConnectionArgs {
            lan: true,
            ..no_conn()
        };
        let endpoint = ConnectionArgs {
            endpoint: Some("http://10.0.0.2:60606".into()),
            token: Some("t".into()),
            ..no_conn()
        };
        for conn in [lan, endpoint] {
            assert!(prepare(params("list"), &conn, false).is_err());
        }
        let remote = ConnectionArgs {
            remote: true,
            ..no_conn()
        };
        assert!(prepare(params("list"), &remote, false).is_ok());
    }

    /// A server that answers each request in turn with the next of `answers`
    /// (status line, JSON body); the heads it got are in `heads`.
    async fn serve(
        answers: Vec<(&'static str, &'static str)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        let server = tokio::spawn(async move {
            for (status, body) in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                let (start, length) = loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length: ")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        break (end + 4, length);
                    }
                };
                while request.len() < start + length {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request[..start]).to_ascii_lowercase());
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{addr}/v1/uploads/upl_test"), heads, server)
    }

    const LIMITS: &str = r#"{"status":"pending","max_total_bytes":8000000,"max_images":50}"#;
    const STORED: &str = r#"{"status":"stored"}"#;
    const PUBLISHED: &str = r#"{"status":"published","message":"Published."}"#;

    /// `doc.md` in a folder of its own, with `img/a.png` beside it.
    fn markdown_with_an_image(doc: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("img")).unwrap();
        std::fs::write(root.join("img/a.png"), b"\x89PNG\r\n\x1a\nimage").unwrap();
        std::fs::write(root.join("doc.md"), doc).unwrap();
        (dir, root.join("doc.md"))
    }

    #[tokio::test]
    async fn a_markdown_files_images_go_before_it_and_it_says_how_many_went() {
        let (_dir, doc) =
            markdown_with_an_image("![a](img/a.png) ![again](./img/a.png) ![gone](missing.png)");
        let (url, heads, server) = serve(vec![
            ("200 OK", LIMITS),
            ("200 OK", STORED),
            ("200 OK", PUBLISHED),
        ])
        .await;

        upload_file(
            &url,
            Payload::File(doc),
            &PagesParams::default(),
            "The save's answer.",
            true,
        )
        .await
        .expect("uploaded");

        let heads = heads.lock().unwrap().clone();
        server.abort();
        assert_eq!(heads.len(), 3, "{heads:?}");
        assert!(
            heads[0].starts_with("get /v1/uploads/upl_test "),
            "{}",
            heads[0]
        );
        assert!(
            heads[1].starts_with("put /v1/uploads/upl_test/assets/img/a.png "),
            "{}",
            heads[1]
        );
        assert!(heads[1].contains("content-type: image/png"), "{}", heads[1]);
        assert!(
            heads[2].starts_with("put /v1/uploads/upl_test "),
            "{}",
            heads[2]
        );
        assert!(heads[2].contains("x-linkly-images: 1"), "{}", heads[2]);
    }

    #[tokio::test]
    async fn over_the_limits_only_the_file_goes() {
        let (_dir, doc) = markdown_with_an_image("![a](img/a.png)");
        let none_fit = r#"{"status":"pending","max_total_bytes":8000000,"max_images":0}"#;
        let (url, heads, server) = serve(vec![("200 OK", none_fit), ("200 OK", PUBLISHED)]).await;

        upload_file(
            &url,
            Payload::File(doc),
            &PagesParams::default(),
            "The save's answer.",
            true,
        )
        .await
        .expect("uploaded");

        let heads = heads.lock().unwrap().clone();
        server.abort();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(
            heads[1].starts_with("put /v1/uploads/upl_test "),
            "{}",
            heads[1]
        );
        assert!(!heads[1].contains("x-linkly-images"), "{}", heads[1]);
    }

    #[tokio::test]
    async fn an_image_that_does_not_arrive_keeps_the_file_back() {
        let (_dir, doc) = markdown_with_an_image("![a](img/a.png)");
        let refused =
            r#"{"error":"rate_limited","message":"Too many image uploads. Retry in a minute."}"#;
        let (url, heads, server) = serve(vec![
            ("200 OK", LIMITS),
            ("429 Too Many Requests", refused),
            ("200 OK", PUBLISHED),
        ])
        .await;

        let result = upload_file(
            &url,
            Payload::File(doc),
            &PagesParams::default(),
            "The save's answer.",
            true,
        )
        .await;

        assert!(result.is_err());
        let heads = heads.lock().unwrap().clone();
        server.abort();
        assert_eq!(heads.len(), 2, "the file is not sent: {heads:?}");
    }

    #[tokio::test]
    async fn a_file_without_local_images_goes_alone_without_asking_the_upload() {
        let (_dir, doc) = markdown_with_an_image("![remote](https://example.com/a.png) Just text.");
        let (url, heads, server) = serve(vec![("200 OK", PUBLISHED)]).await;

        upload_file(
            &url,
            Payload::File(doc),
            &PagesParams::default(),
            "The save's answer.",
            true,
        )
        .await
        .expect("uploaded");

        let heads = heads.lock().unwrap().clone();
        server.abort();
        assert_eq!(heads.len(), 1, "{heads:?}");
        assert!(!heads[0].contains("x-linkly-images"), "{}", heads[0]);
    }

    #[tokio::test]
    async fn large_html_text_with_image_references_is_sent_without_local_images() {
        let (_dir, doc) = markdown_with_an_image("![a](img/a.png)");
        let image = doc.parent().unwrap().join("img/a.png");
        let html = format!(
            "<title>Gallery</title><img src=\"img/a.png\"><img src=\"{}\">{}",
            image.display(),
            "x".repeat(MAX_CONTENT_BYTES)
        );
        let size = html.len();
        let call = prepare(text_params("html", html), &no_conn(), true).expect("prepared");
        let (url, heads, server) = serve(vec![("200 OK", PUBLISHED)]).await;

        upload_file(
            &url,
            call.payload.expect("text upload"),
            &call.params,
            SAVE_ANSWER,
            true,
        )
        .await
        .expect("uploaded");

        server.await.unwrap();
        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 1, "{heads:?}");
        assert!(
            heads[0].starts_with("put /v1/uploads/upl_test "),
            "{}",
            heads[0]
        );
        assert!(heads[0].contains(&format!("content-length: {size}\r\n")));
        assert!(!heads[0].contains("x-linkly-images"), "{}", heads[0]);
    }

    #[test]
    fn the_images_lines_say_what_went_and_why_the_rest_did_not() {
        let skipped = vec![
            Skipped {
                reference: "../a.png".to_string(),
                reason: Reason::OutsideFolder,
            },
            Skipped {
                reference: "b.png".to_string(),
                reason: Reason::NotFound,
            },
        ];
        let report = ImagesReport {
            uploaded: 4,
            not_uploaded: skipped.clone(),
            over_limit: None,
        };
        assert_eq!(
            report.text(),
            "Images: 4 uploaded; 2 not uploaded:\n- ../a.png: outside the file's folder\n- b.png: not found"
        );
        assert_eq!(
            report.json(),
            serde_json::json!({
                "uploaded": 4,
                "not_uploaded": [
                    { "ref": "../a.png", "reason": "outside_folder" },
                    { "ref": "b.png", "reason": "not_found" },
                ],
                "over_limit": false,
            })
        );
        let all = ImagesReport {
            uploaded: 2,
            not_uploaded: Vec::new(),
            over_limit: None,
        };
        assert_eq!(all.text(), "Images: 2 uploaded.");
        let over = ImagesReport {
            uploaded: 0,
            not_uploaded: skipped,
            over_limit: Some(upload::ImageLimits {
                max_total_bytes: 8_000_000,
                max_images: 50,
            }),
        };
        assert_eq!(
            over.text(),
            "Images: not uploaded, over the limit of 50 images and 8 MB in all."
        );
        assert_eq!(over.json()["over_limit"], true);
        assert_eq!(over.json()["not_uploaded"].as_array().unwrap().len(), 2);
    }
}
