//! The Linkly AI guide: how to use Linkly AI, built from the linkly-ai-skills
//! repo (`scripts/build-guide.py`) and bundled at build time, so it always
//! matches the binary that serves it and works offline.
//!
//! `linkly guide` serves the CLI part. `linkly mcp` forwards the `guide` tool
//! to its upstream (the Desktop, or the gateway with `--remote`), whose copy
//! matches the tools it serves; the bundled Desktop and gateway parts answer
//! only when the upstream cannot (offline, or a Desktop without the tool).
//!
//! The three answers (overview, search, read) must match the skills repo's
//! reference implementation exactly: the Desktop and the cloud gateway serve
//! the same text. The tests replay `guide/guide-cases.json`, which comes from
//! the same guide release as the bundled JSON (`scripts/sync-guide.sh`). Change
//! the rules in build-guide.py first, never here alone.
//!
//! SYNC: the answer code is identical in linkly-ai-desktop-v3
//! (`src-tauri/src/mcp/guide.rs`); only the loading differs.

use std::sync::LazyLock;

use serde::Deserialize;

const SEARCH_LIMIT: usize = 5;
const HIT_LINES: usize = 3;
const HIT_LINE_CHARS: usize = 160;
const MAX_TERMS: usize = 10;

/// Parts of the guide this binary carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Cli,
    Desktop,
    Gateway,
}

impl Audience {
    fn name(self) -> &'static str {
        match self {
            Audience::Cli => "cli",
            Audience::Desktop => "desktop",
            Audience::Gateway => "gateway",
        }
    }
}

static CLI: LazyLock<Guide> =
    LazyLock::new(|| parse(include_str!("../guide/guide-cli.json"), Audience::Cli));
static DESKTOP: LazyLock<Guide> = LazyLock::new(|| {
    parse(
        include_str!("../guide/guide-desktop.json"),
        Audience::Desktop,
    )
});
static GATEWAY: LazyLock<Guide> = LazyLock::new(|| {
    parse(
        include_str!("../guide/guide-gateway.json"),
        Audience::Gateway,
    )
});

/// A malformed bundled file is a build defect the tests catch, so parsing it
/// may panic.
fn parse(json: &str, audience: Audience) -> Guide {
    let guide: Guide = serde_json::from_str(json).expect("bundled guide JSON is valid");
    assert_eq!(guide.schema, 1, "bundled guide schema");
    assert_eq!(guide.audience, audience.name(), "bundled guide audience");
    guide
}

/// The bundled guide for `audience`.
pub fn bundled(audience: Audience) -> &'static Guide {
    match audience {
        Audience::Cli => &CLI,
        Audience::Desktop => &DESKTOP,
        Audience::Gateway => &GATEWAY,
    }
}

#[derive(Debug, Deserialize)]
pub struct Guide {
    pub schema: u32,
    /// The guide release; only the tests read it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub version: String,
    pub audience: String,
    pub overview: String,
    pub toc: String,
    pub strings: GuideStrings,
    pub sections: Vec<GuideSection>,
}

#[derive(Debug, Deserialize)]
pub struct GuideStrings {
    pub read_hint: String,
    pub no_match: String,
    pub unknown_id: String,
}

#[derive(Debug, Deserialize)]
pub struct GuideSection {
    pub id: String,
    pub title: String,
    pub body: String,
}

/// One answer of the tool. `is_error` only for an unknown section id.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    pub is_error: bool,
}

impl Guide {
    /// The tool call: a non-blank `read` (trimmed) wins over `search`; neither
    /// gives the overview. `None` stands for an omitted or `null` argument.
    pub fn answer(&self, search: Option<&str>, read: Option<&str>) -> Answer {
        let read = read.map(ws_trim).unwrap_or("");
        if !read.is_empty() {
            return self.read(read);
        }
        match search {
            Some(query) => self.search(query),
            None => self.overview(),
        }
    }

    pub fn overview(&self) -> Answer {
        Answer {
            text: self.overview.clone(),
            is_error: false,
        }
    }

    pub fn read(&self, id: &str) -> Answer {
        match self.sections.iter().find(|s| s.id == id) {
            Some(s) => Answer {
                text: format!("# {}\n\n{}", s.title, s.body),
                is_error: false,
            },
            None => Answer {
                text: format!(
                    "{}\n\n{}",
                    self.strings.unknown_id.replace("{id}", id),
                    self.toc
                ),
                is_error: true,
            },
        }
    }

    pub fn search(&self, query: &str) -> Answer {
        let terms = query_terms(query);
        if terms.is_empty() {
            return self.overview();
        }
        let shown = ws_trim(query);
        let mut scored: Vec<(usize, usize, &GuideSection)> = Vec::new();
        for (order, s) in self.sections.iter().enumerate() {
            let head = format!("{} {}", s.id, s.title).to_lowercase();
            let body = s.body.to_lowercase();
            let mut score = 0;
            for t in &terms {
                if head.contains(t.as_str()) {
                    score += 3;
                } else if body.contains(t.as_str()) {
                    score += 1;
                }
            }
            if score > 0 {
                scored.push((score, order, s));
            }
        }
        if scored.is_empty() {
            return Answer {
                text: format!(
                    "{}\n\n{}",
                    self.strings.no_match.replace("{query}", shown),
                    self.toc
                ),
                is_error: false,
            };
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let hits = &scored[..scored.len().min(SEARCH_LIMIT)];

        let mut out = vec![format!(
            "{} of {} guide sections match \"{}\":",
            hits.len(),
            scored.len(),
            shown
        )];
        for (_, _, s) in hits {
            out.push(String::new());
            out.push(format!("## `{}` {}", s.id, s.title));
            let mut ranked: Vec<(usize, usize, &str)> = Vec::new();
            for (i, line) in s.body.split('\n').enumerate() {
                if ws_trim(line).is_empty() {
                    continue;
                }
                let low = line.to_lowercase();
                let count = terms.iter().filter(|t| low.contains(t.as_str())).count();
                if count > 0 {
                    ranked.push((count, i + 1, line));
                }
            }
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            ranked.truncate(HIT_LINES);
            ranked.sort_by_key(|r| r.1);
            for (_, n, line) in ranked {
                out.push(format!("L{}: {}", n, cut(line)));
            }
        }
        out.push(String::new());
        out.push(self.strings.read_hint.clone());
        Answer {
            text: out.join("\n"),
            is_error: false,
        }
    }
}

/// Whitespace is exactly this set on all three ends: Rust's, Python's and
/// JavaScript's own definitions disagree on U+FEFF, U+0085 and U+001C-U+001F.
fn is_ws(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\n' | '\r' | '\x0c' | '\x0b' | '\u{a0}' | '\u{3000}'
    )
}

fn ws_trim(s: &str) -> &str {
    s.trim_matches(is_ws)
}

fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for t in query.to_lowercase().split(is_ws) {
        if t.is_empty() {
            continue;
        }
        if !terms.iter().any(|x| x == t) {
            terms.push(t.to_string());
        }
    }
    terms.truncate(MAX_TERMS);
    terms
}

/// Cut by characters (code points), as the reference implementation does.
fn cut(line: &str) -> String {
    let trimmed = ws_trim(line);
    if trimmed.chars().count() > HIT_LINE_CHARS {
        let mut s: String = trimmed.chars().take(HIT_LINE_CHARS).collect();
        s.push('…');
        s
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Cases {
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    struct Case {
        audience: String,
        args: serde_json::Map<String, serde_json::Value>,
        text: String,
        is_error: bool,
    }

    /// Every pinned answer, byte for byte, for each bundled part.
    #[test]
    fn answers_match_the_reference_implementation() {
        let cases: Cases =
            serde_json::from_str(include_str!("../guide/guide-cases.json")).expect("cases");
        for audience in [Audience::Cli, Audience::Desktop, Audience::Gateway] {
            let mine: Vec<&Case> = cases
                .cases
                .iter()
                .filter(|c| c.audience == audience.name())
                .collect();
            assert!(mine.len() > 10, "cases cover {audience:?}");
            for case in mine {
                let arg = |key: &str| case.args.get(key).and_then(|v| v.as_str());
                let answer = bundled(audience).answer(arg("search"), arg("read"));
                assert_eq!(answer.text, case.text, "{audience:?} args {:?}", case.args);
                assert_eq!(
                    answer.is_error, case.is_error,
                    "{audience:?} args {:?}",
                    case.args
                );
            }
        }
    }

    #[test]
    fn bundled_parts_share_one_release() {
        let version = &bundled(Audience::Cli).version;
        assert_eq!(&bundled(Audience::Desktop).version, version);
        assert_eq!(&bundled(Audience::Gateway).version, version);
        assert!(bundled(Audience::Cli).overview.len() <= 3 * 1024);
    }
}
