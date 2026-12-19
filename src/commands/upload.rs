//! How `linkly pages save` sends what a save registered: the raw bytes of the
//! file (`--file-path`), or of HTML text too long for the tool call
//! (`--content`), to the Linkly AI Pages upload address the save's answer
//! gives (pages.rs).
//!
//! It talks to the upload endpoint directly, not to the Desktop or the MCP
//! gateway, and streams a file — it never holds a 100 MB file in memory.
//!
//! The address must be a Linkly AI one: an answer an injected document steered
//! could otherwise send a local file anywhere.
//!
//! The local images a Markdown or HTML file references go to the same upload,
//! each at `{address}/assets/{path}`, before the document; the document then
//! names how many went (`X-Linkly-Images`).

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::{http, output};

/// Every upload address starts with one of these: Linkly AI Pages' own
/// address, which the Pages server gives, or the one older answers gave.
const UPLOAD_PREFIXES: [&str; 2] = [
    "https://api.pages.linkly.ai/v1/uploads/",
    "https://api.linkly.ai/v1/uploads/",
];

/// The whole upload, however slow the line: an upload address is good for 30 minutes.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Cancelling is a small request; it does not hold the command up for long.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
/// Reading the upload's own description is a small request too.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether `address` is a Linkly AI upload address: a prefix, then the
/// token (`upl_` + base64url), nothing else.
pub(crate) fn is_upload_address(address: &str) -> bool {
    let Some(token) = UPLOAD_PREFIXES
        .iter()
        .find_map(|prefix| address.strip_prefix(prefix))
    else {
        return false;
    };
    token.starts_with("upl_")
        && token.len() > 4
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// What an upload sends.
pub(crate) enum Source<'a> {
    /// A file on this machine, streamed from disk.
    File(&'a Path),
    /// Text the command already holds.
    Text(Vec<u8>),
}

/// Why an upload did not finish.
#[derive(Debug)]
pub(crate) struct UploadFailure {
    /// What went wrong, for the user.
    pub message: String,
    /// Whether another try can work: the connection or the answer failed, or
    /// the endpoint asked to try again. Not when the file itself is refused.
    pub retry: bool,
}

impl UploadFailure {
    fn new(message: String, retry: bool) -> Self {
        UploadFailure { message, retry }
    }
}

/// Endpoint errors another try can fix: the body or the service failed, the
/// limiter asked to wait, the address expired (a new save gives a new one), or
/// not every image arrived before the document (another try sends them again).
const RETRYABLE_ERRORS: &[&str] = &[
    "incomplete_body",
    "temporarily_unavailable",
    "rate_limited",
    "expired",
    "images_incomplete",
];

/// A file as the command first saw it: its length and modification time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Snapshot {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl Snapshot {
    pub(crate) fn of(meta: &std::fs::Metadata) -> Self {
        Snapshot {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// What a PUT says about the file it sends, besides its length.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Body<'a> {
    pub content_type: &'a str,
    /// `X-Linkly-Images`: on a document, how many image paths went before it.
    pub images: Option<usize>,
    /// The file as it was when the images were found: a document must still be
    /// the one its images were found in, an image the one that was measured.
    /// Changed before or while it goes, the upload stops.
    pub unchanged_since: Option<Snapshot>,
}

/// A document sent on its own.
pub(crate) const DOCUMENT: Body<'static> = Body {
    content_type: "application/octet-stream",
    images: None,
    unchanged_since: None,
};

/// The limits an upload takes images under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageLimits {
    /// The document and its images together.
    pub max_total_bytes: u64,
    /// Image files, each counted once.
    pub max_images: u64,
}

/// Send `source` to `address` and read the endpoint's answer: the answer as it
/// came, parsed too, or what went wrong. How to try again is the caller's to
/// say.
pub(crate) async fn upload(
    address: &str,
    source: Source<'_>,
    body: Body<'_>,
) -> Result<(String, serde_json::Value), UploadFailure> {
    let (status, text) = send(address, source, body).await?;
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        return Err(endpoint_failure(status, &answer));
    }
    if !is_upload_answer(&answer) {
        return Err(unreadable_answer());
    }
    Ok((text, answer))
}

/// The upload's limits for images, from its own description (a GET of the
/// address); `None` when it takes no images.
pub(crate) async fn image_limits(address: &str) -> Result<Option<ImageLimits>, UploadFailure> {
    let client = http::client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(DESCRIBE_TIMEOUT)
        .build()
        .map_err(|e| UploadFailure::new(format!("Upload failed: {e}"), false))?;
    let response =
        client.get(address).send().await.map_err(|e| {
            UploadFailure::new(format!("Upload failed: {}.", e.without_url()), true)
        })?;
    let status = response.status();
    let text = response.text().await.map_err(|e| {
        UploadFailure::new(
            format!("The upload's answer was cut off: {}.", e.without_url()),
            true,
        )
    })?;
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        return Err(endpoint_failure(status, &answer));
    }
    if !is_upload_answer(&answer) {
        return Err(unreadable_answer());
    }
    let number = |key: &str| answer.get(key).and_then(|n| n.as_u64());
    Ok(number("max_total_bytes")
        .zip(number("max_images"))
        .map(|(max_total_bytes, max_images)| ImageLimits {
            max_total_bytes,
            max_images,
        }))
}

/// Where an image of the upload at `address` goes: `{address}/assets/{path}`,
/// each part of the path percent-encoded, so the endpoint decodes it back to
/// the same path.
pub(crate) fn image_address(address: &str, path: &str) -> String {
    const PART: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let parts: Vec<String> = path
        .split('/')
        .map(|part| percent_encoding::utf8_percent_encode(part, PART).to_string())
        .collect();
    format!("{address}/assets/{}", parts.join("/"))
}

/// An endpoint error: its code and message, and whether another try can work.
fn endpoint_failure(status: reqwest::StatusCode, answer: &serde_json::Value) -> UploadFailure {
    let message = answer
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {status}"));
    let code = answer.get("error").and_then(|c| c.as_str());
    let retry = match code {
        Some(code) => RETRYABLE_ERRORS.contains(&code),
        None => status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS,
    };
    let code = code.unwrap_or("upload_failed");
    UploadFailure::new(format!("{code}: {message}"), retry)
}

/// A successful answer garbled on the way.
fn unreadable_answer() -> UploadFailure {
    UploadFailure::new("The upload's answer could not be read.".to_string(), true)
}

/// `file` is no longer what the command measured.
fn changed(file: &Path) -> UploadFailure {
    UploadFailure::new(
        format!(
            "file_changed: {} changed while it was being uploaded.",
            file.display()
        ),
        true,
    )
}

/// Cancel the upload at `address`, to which nothing will be sent, so that it
/// stops counting toward the uploads waiting for a file. Best effort: an upload
/// left behind expires in 30 minutes anyway.
pub(crate) async fn cancel(address: &str) {
    let Ok(client) = http::client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(CANCEL_TIMEOUT)
        .build()
    else {
        return;
    };
    let _ = client.post(format!("{address}/cancel")).send().await;
}

/// Print an upload's answer.
pub(crate) fn print_answer(text: &str, answer: &serde_json::Value, json_mode: bool) {
    if json_mode {
        output::print_result(&json_answer(answer).to_string(), true);
    } else {
        // The answer's `message` says what happened and what to tell the user.
        let message = answer
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or(text);
        println!("{message}");
    }
}

/// An upload's answer as `--json` prints it. As for every command that calls
/// a tool, `status` says the command succeeded (print_result writes it); the
/// upload's own status (published, awaiting_publish, superseded) is its
/// `outcome`, as `pages` writes it.
fn json_answer(answer: &serde_json::Value) -> serde_json::Value {
    let mut answer = answer.clone();
    if let Some(object) = answer.as_object_mut() {
        if let Some(status) = object.remove("status") {
            object.insert("outcome".to_string(), status);
        }
    }
    answer
}

/// Whether a successful PUT's body is the endpoint's answer: an object with
/// its `status`. Anything else was garbled on the way.
fn is_upload_answer(answer: &serde_json::Value) -> bool {
    answer
        .get("status")
        .and_then(|status| status.as_str())
        .is_some()
}

/// PUT `source` to `address`: the endpoint's status and its whole answer, or
/// what to tell the user when there is none.
async fn send(
    address: &str,
    source: Source<'_>,
    body: Body<'_>,
) -> Result<(reqwest::StatusCode, String), UploadFailure> {
    let file = match &source {
        Source::File(file) => Some(*file),
        Source::Text(_) => None,
    };
    let (size, bytes) = match source {
        Source::File(file) => {
            let meta = match tokio::fs::metadata(file).await {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => {
                    return Err(UploadFailure::new(
                        format!("{} is not a file", file.display()),
                        false,
                    ))
                }
                Err(e) => {
                    return Err(UploadFailure::new(
                        format!("Cannot read {}: {e}", file.display()),
                        false,
                    ))
                }
            };
            if body
                .unchanged_since
                .is_some_and(|then| then != Snapshot::of(&meta))
            {
                return Err(changed(file));
            }
            let handle = tokio::fs::File::open(file).await.map_err(|e| {
                UploadFailure::new(format!("Cannot read {}: {e}", file.display()), false)
            })?;
            (meta.len(), reqwest::Body::from(handle))
        }
        Source::Text(text) => (text.len() as u64, reqwest::Body::from(text)),
    };
    let client = http::client_builder()
        // The address was checked; a redirect would send the text to another one.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(UPLOAD_TIMEOUT)
        .build()
        .map_err(|e| UploadFailure::new(format!("Upload failed: {e}"), false))?;
    let mut request = client
        .put(address)
        .header(reqwest::header::CONTENT_LENGTH, size)
        .header(reqwest::header::CONTENT_TYPE, body.content_type);
    if let Some(images) = body.images {
        request = request.header("X-Linkly-Images", images.to_string());
    }
    let response =
        request.body(bytes).send().await.map_err(|e| {
            UploadFailure::new(format!("Upload failed: {}.", e.without_url()), true)
        })?;
    let status = response.status();
    // Cut off on the way back, the answer is lost, not necessarily the upload.
    let text = response.text().await.map_err(|e| {
        UploadFailure::new(
            format!("The upload's answer was cut off: {}.", e.without_url()),
            true,
        )
    })?;
    // Rewritten while it was on its way: what went may be part old, part new.
    if let (Some(file), Some(then)) = (file, body.unchanged_since.filter(|_| status.is_success())) {
        let now = tokio::fs::metadata(file)
            .await
            .ok()
            .map(|meta| Snapshot::of(&meta));
        if now != Some(then) {
            return Err(changed(file));
        }
    }
    Ok((status, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_a_linkly_upload_address() {
        assert!(is_upload_address(
            "https://api.linkly.ai/v1/uploads/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2"
        ));
    }

    #[test]
    fn takes_a_linkly_pages_upload_address() {
        assert!(is_upload_address(
            "https://api.pages.linkly.ai/v1/uploads/upl_q7Vn3kPx9-2bZ0aLmR4tY8wE1sD6fG5hJ3kL9pO0iU2"
        ));
    }

    #[test]
    fn refuses_another_linkly_host() {
        assert!(!is_upload_address(
            "https://pages.linkly.ai/v1/uploads/upl_abc"
        ));
        assert!(!is_upload_address(
            "https://mcp.pages.linkly.ai/v1/uploads/upl_abc"
        ));
    }

    #[test]
    fn refuses_plain_http() {
        assert!(!is_upload_address(
            "http://api.linkly.ai/v1/uploads/upl_abc"
        ));
    }

    #[test]
    fn refuses_a_lookalike_host() {
        assert!(!is_upload_address(
            "https://api.linkly.ai.evil.com/v1/uploads/upl_abc"
        ));
    }

    #[test]
    fn refuses_an_upload_address_inside_another_url() {
        assert!(!is_upload_address(
            "https://evil.com/?https://api.linkly.ai/v1/uploads/upl_abc"
        ));
    }

    #[test]
    fn refuses_a_path_after_the_token() {
        assert!(!is_upload_address(
            "https://api.linkly.ai/v1/uploads/upl_abc/../../x"
        ));
    }

    #[test]
    fn refuses_a_query_after_the_token() {
        assert!(!is_upload_address(
            "https://api.linkly.ai/v1/uploads/upl_abc?x=1"
        ));
    }

    #[test]
    fn refuses_an_address_without_a_token() {
        assert!(!is_upload_address("https://api.linkly.ai/v1/uploads/"));
    }

    #[test]
    fn refuses_an_empty_token() {
        assert!(!is_upload_address("https://api.linkly.ai/v1/uploads/upl_"));
    }

    #[test]
    fn refuses_another_api_path() {
        assert!(!is_upload_address("https://api.linkly.ai/v1/other/upl_abc"));
    }

    #[test]
    fn only_an_object_with_a_status_is_an_upload_answer() {
        assert!(is_upload_answer(
            &serde_json::json!({ "status": "published", "url": "https://a.linklyai.page/x" })
        ));
        assert!(!is_upload_answer(&serde_json::Value::Null));
        assert!(!is_upload_answer(&serde_json::json!(["published"])));
        assert!(!is_upload_answer(
            &serde_json::json!({ "message": "Uploaded." })
        ));
    }

    /// Reads one request off `socket`: head, then the body up to Content-Length.
    async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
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
        request
    }

    /// A server that takes one request whole, writes `response` back, and
    /// hands over the request's head.
    async fn head_once(response: &'static [u8]) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let head = String::from_utf8_lossy(&request[..end]).to_string();
            socket.write_all(response).await.unwrap();
            head
        });
        (format!("http://{addr}/v1/uploads/upl_test"), handle)
    }

    /// A JSON answer with its length.
    fn json_response(status: &str, body: &str) -> &'static [u8] {
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        Box::leak(response.into_bytes().into_boxed_slice())
    }

    /// A server that takes one upload, writes `response` back, and hands over
    /// the whole request it got.
    async fn record_upload(
        response: &'static [u8],
    ) -> (String, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, request) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = seen.send(read_request(&mut socket).await);
            socket.write_all(response).await.unwrap();
        });
        (format!("http://{addr}/v1/uploads/upl_test"), request)
    }

    /// A server that takes one upload and writes `response` back.
    async fn answer_once(response: &'static [u8]) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(response).await.unwrap();
        });
        format!("http://{addr}/v1/uploads/upl_test")
    }

    /// A server that takes one request, writes `response` back, and hands over
    /// the request line it got.
    async fn record_once(
        response: &'static [u8],
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, request_line) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = seen.send(head.lines().next().unwrap_or("").to_string());
            socket.write_all(response).await.unwrap();
        });
        (format!("http://{addr}/v1/uploads/upl_test"), request_line)
    }

    fn temp_file(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, bytes).unwrap();
        file
    }

    #[tokio::test]
    async fn an_answer_cut_off_on_the_way_back_is_a_failure() {
        let file = temp_file(b"hello pages");
        let url = answer_once(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 64\r\nconnection: close\r\n\r\n{\"status\":").await;

        let error = send(&url, Source::File(file.path()), DOCUMENT)
            .await
            .unwrap_err();

        assert!(
            error.message.starts_with("The upload's answer was cut off"),
            "{}",
            error.message
        );
        // How to try again is the save's to say (pages.rs).
        assert!(!error.message.contains("Retry"), "{}", error.message);
        assert!(error.retry);
    }

    #[tokio::test]
    async fn a_whole_answer_comes_back_as_sent() {
        let file = temp_file(b"hello pages");
        let url = answer_once(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 29\r\nconnection: close\r\n\r\n{\"status\":\"awaiting_publish\"}").await;

        let (status, text) = send(&url, Source::File(file.path()), DOCUMENT)
            .await
            .expect("answered");

        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(text, r#"{"status":"awaiting_publish"}"#);
    }

    #[tokio::test]
    async fn text_is_put_as_the_raw_body_with_its_length() {
        let (url, request) = record_upload(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 22\r\nconnection: close\r\n\r\n{\"status\":\"published\"}").await;

        let (_, answer) = upload(
            &url,
            Source::Text("<p>日本語 pages</p>".as_bytes().to_vec()),
            DOCUMENT,
        )
        .await
        .expect("uploaded");

        assert_eq!(answer["status"], "published");
        let request = request.await.unwrap();
        let end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
        assert!(head.starts_with("put /v1/uploads/upl_test "), "{head}");
        assert!(head.contains("content-length: 22"), "{head}");
        assert!(
            head.contains("content-type: application/octet-stream"),
            "{head}"
        );
        assert_eq!(&request[end + 4..], "<p>日本語 pages</p>".as_bytes());
    }

    #[tokio::test]
    async fn a_redirect_is_a_failure_and_nothing_is_sent_on() {
        let (elsewhere, mut request) = record_upload(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 22\r\nconnection: close\r\n\r\n{\"status\":\"published\"}").await;
        let redirect = format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: {elsewhere}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        let url = answer_once(Box::leak(redirect.into_bytes().into_boxed_slice())).await;

        let error = upload(&url, Source::Text(b"<p>private</p>".to_vec()), DOCUMENT)
            .await
            .unwrap_err();

        assert_eq!(error.message, "upload_failed: HTTP 307 Temporary Redirect");
        assert!(!error.retry);
        assert!(request.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_endpoint_error_is_its_code_and_message() {
        let file = temp_file(b"hello pages");
        let url = answer_once(b"HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\ncontent-length: 60\r\nconnection: close\r\n\r\n{\"error\":\"file_too_large\",\"message\":\"Over the 10 MB limit.\"}").await;

        let error = upload(&url, Source::File(file.path()), DOCUMENT)
            .await
            .unwrap_err();

        assert_eq!(error.message, "file_too_large: Over the 10 MB limit.");
        // The same file is refused again: no retry is offered.
        assert!(!error.retry);
    }

    #[tokio::test]
    async fn an_endpoint_error_that_asks_for_another_try_can_be_retried() {
        let file = temp_file(b"hello pages");
        let url = answer_once(b"HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: 102\r\nconnection: close\r\n\r\n{\"error\":\"temporarily_unavailable\",\"message\":\"The upload could not be processed. Retry the same PUT.\"}").await;

        let error = upload(&url, Source::File(file.path()), DOCUMENT)
            .await
            .unwrap_err();

        assert!(error.message.starts_with("temporarily_unavailable: "));
        assert!(error.retry);
    }

    #[tokio::test]
    async fn a_server_error_without_its_json_can_be_retried() {
        let file = temp_file(b"hello pages");
        let url = answer_once(b"HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain\r\ncontent-length: 11\r\nconnection: close\r\n\r\nbad gateway").await;

        let error = upload(&url, Source::File(file.path()), DOCUMENT)
            .await
            .unwrap_err();

        assert_eq!(error.message, "upload_failed: HTTP 502 Bad Gateway");
        assert!(error.retry);
    }

    #[tokio::test]
    async fn cancel_posts_to_the_cancel_address_of_the_upload() {
        let (url, request_line) = record_once(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 22\r\nconnection: close\r\n\r\n{\"status\":\"cancelled\"}").await;

        cancel(&url).await;

        assert_eq!(
            request_line.await.unwrap(),
            "POST /v1/uploads/upl_test/cancel HTTP/1.1"
        );
    }

    #[tokio::test]
    async fn cancel_that_cannot_reach_the_endpoint_returns_quietly() {
        // Nothing listens there: the upload expires on its own.
        cancel("http://127.0.0.1:9/v1/uploads/upl_test").await;
    }

    #[test]
    fn json_gives_the_uploads_own_status_as_its_outcome() {
        let answer = serde_json::json!({
            "status": "superseded",
            "url": "https://alicia.linklyai.page/q3-growth",
            "manage_url": "https://linkly.ai/dashboard/pages/q3-growth",
        });
        assert_eq!(
            json_answer(&answer),
            serde_json::json!({
                "outcome": "superseded",
                "url": "https://alicia.linklyai.page/q3-growth",
                "manage_url": "https://linkly.ai/dashboard/pages/q3-growth",
            })
        );
    }

    #[test]
    fn an_image_address_encodes_each_part_of_its_path() {
        let base = "https://api.linkly.ai/v1/uploads/upl_abc";
        assert_eq!(
            image_address(base, "img/截图 (1).png"),
            format!("{base}/assets/img/%E6%88%AA%E5%9B%BE%20%281%29.png")
        );
        assert_eq!(
            image_address(base, "a%b/c?d#e.png"),
            format!("{base}/assets/a%25b/c%3Fd%23e.png")
        );
    }

    #[tokio::test]
    async fn an_image_goes_with_its_type_and_a_document_says_how_many_went_before_it() {
        let file = temp_file(b"\x89PNG\r\n\x1a\nimage");
        let (url, head) = head_once(json_response("200 OK", r#"{"status":"stored"}"#)).await;
        let image = Body {
            content_type: "image/png",
            images: None,
            unchanged_since: None,
        };
        upload(
            &image_address(&url, "img/a.png"),
            Source::File(file.path()),
            image,
        )
        .await
        .expect("stored");
        let head = head.await.unwrap().to_ascii_lowercase();
        assert!(
            head.starts_with("put /v1/uploads/upl_test/assets/img/a.png "),
            "{head}"
        );
        assert!(head.contains("content-type: image/png"), "{head}");
        assert!(!head.contains("x-linkly-images"), "{head}");

        let (url, head) =
            head_once(json_response("200 OK", r#"{"status":"awaiting_publish"}"#)).await;
        let document = Body {
            images: Some(3),
            ..DOCUMENT
        };
        upload(&url, Source::File(file.path()), document)
            .await
            .expect("uploaded");
        let head = head.await.unwrap().to_ascii_lowercase();
        assert!(head.contains("x-linkly-images: 3"), "{head}");
        assert!(
            head.contains("content-type: application/octet-stream"),
            "{head}"
        );
    }

    #[tokio::test]
    async fn a_file_changed_since_it_was_measured_is_not_sent() {
        let file = temp_file(b"hello pages");
        let then = Snapshot {
            len: 3,
            modified: None,
        };
        // Nothing listens there: the change is caught before any connection.
        let body = Body {
            unchanged_since: Some(then),
            ..DOCUMENT
        };
        let error = send(
            "http://127.0.0.1:9/v1/uploads/upl_test",
            Source::File(file.path()),
            body,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.starts_with("file_changed: "),
            "{}",
            error.message
        );
        assert!(error.retry);
    }

    #[tokio::test]
    async fn an_image_redirect_is_not_followed() {
        let file = temp_file(b"\x89PNG\r\n\x1a\nimage");
        let (elsewhere, mut request) =
            record_upload(json_response("200 OK", r#"{"status":"stored"}"#)).await;
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {elsewhere}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        let url = answer_once(Box::leak(redirect.into_bytes().into_boxed_slice())).await;
        let image = Body {
            content_type: "image/png",
            unchanged_since: Some(Snapshot::of(&file.as_file().metadata().unwrap())),
            ..DOCUMENT
        };

        let error = upload(&url, Source::File(file.path()), image)
            .await
            .unwrap_err();

        assert_eq!(error.message, "upload_failed: HTTP 307 Temporary Redirect");
        assert!(!error.retry);
        assert!(request.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_file_changed_while_sending_is_a_retryable_failure() {
        use tokio::io::AsyncWriteExt;
        let file = temp_file(b"hello pages");
        let path = file.path().to_path_buf();
        let body = Body {
            unchanged_since: Some(Snapshot::of(&file.as_file().metadata().unwrap())),
            ..DOCUMENT
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            std::fs::write(path, b"changed after the upload started").unwrap();
            socket
                .write_all(json_response("200 OK", r#"{"status":"stored"}"#))
                .await
                .unwrap();
            request
        });

        let error = upload(
            &format!("http://{addr}/v1/uploads/upl_test"),
            Source::File(file.path()),
            body,
        )
        .await
        .unwrap_err();

        let request = server.await.unwrap();
        assert!(request.ends_with(b"hello pages"));
        assert_eq!(
            error.message,
            format!(
                "file_changed: {} changed while it was being uploaded.",
                file.path().display()
            )
        );
        assert!(error.retry);
    }

    #[tokio::test]
    async fn the_image_limits_come_from_the_uploads_description() {
        let url = answer_once(json_response(
            "200 OK",
            r#"{"status":"pending","max_total_bytes":8000000,"max_images":50}"#,
        ))
        .await;
        assert_eq!(
            image_limits(&url).await.expect("described"),
            Some(ImageLimits {
                max_total_bytes: 8_000_000,
                max_images: 50
            })
        );

        let url = answer_once(json_response(
            "200 OK",
            r#"{"status":"pending","max_total_bytes":null,"max_images":null}"#,
        ))
        .await;
        assert_eq!(image_limits(&url).await.expect("described"), None);

        let url = answer_once(json_response(
            "410 Gone",
            r#"{"error":"expired","message":"This upload address has expired."}"#,
        ))
        .await;
        let error = image_limits(&url).await.unwrap_err();
        assert!(error.message.starts_with("expired: "), "{}", error.message);
        assert!(error.retry);
    }

    #[tokio::test]
    async fn a_success_comes_back_parsed_and_as_sent() {
        let file = temp_file(b"hello pages");
        let url = answer_once(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 40\r\nconnection: close\r\n\r\n{\"status\":\"published\",\"access\":\"public\"}").await;

        let (text, answer) = upload(&url, Source::File(file.path()), DOCUMENT)
            .await
            .expect("answered");

        assert_eq!(text, r#"{"status":"published","access":"public"}"#);
        assert_eq!(answer["access"], "public");
    }
}
