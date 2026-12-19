//! `linkly pages …` answers with the moved notice, whatever follows it, and
//! nothing else on stdout under `--json`.

use std::process::{Command, Output};

fn run_linkly(args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("create an isolated home directory");
    Command::new(env!("CARGO_BIN_EXE_linkly"))
        .args(args)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .output()
        .expect("run the linkly binary")
}

#[test]
fn every_form_fails_with_the_notice_on_stderr() {
    for args in [
        &["pages"][..],
        &[
            "pages",
            "save",
            "--file-path",
            "/tmp/q3.html",
            "--url",
            "https://alicia.linklyai.page/q3",
        ],
        &["pages", "--client"],
        &["pages", "--help"],
    ] {
        let output = run_linkly(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("npm install -g linkly-pages-cli"),
            "{args:?}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn json_after_pages_gives_one_parseable_object() {
    let output = run_linkly(&["pages", "list", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).expect("utf-8");
    let envelope: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON object");
    assert_eq!(envelope["status"], "error");
    assert!(envelope["message"]
        .as_str()
        .unwrap()
        .contains("pages auth login"));
}

#[test]
fn exit_code_mode_marks_it_failed() {
    let output = run_linkly(&["--exit-code", "pages", "list"]);
    assert_eq!(output.status.code(), Some(2));
}
