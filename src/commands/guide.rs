//! `linkly guide`: the CLI part of the bundled guide (see `crate::guide`).

use anyhow::Result;

use crate::guide::{self, Audience};
use crate::outcome::Outcome;
use crate::output;

/// Print the overview, a search or a section. An unknown id is a failure; a
/// search that matches nothing is [`Outcome::Empty`] (exit 1 with `--exit-code`).
pub fn run(id: Option<String>, search: Option<String>, json_mode: bool) -> Result<Outcome> {
    let guide = guide::bundled(Audience::Cli);
    let answer = guide.answer(search.as_deref(), id.as_deref());
    if answer.is_error {
        return output::print_error(&answer.text, json_mode);
    }
    output::print_result(&answer.text, json_mode);
    // clap keeps `id` and `--search` apart, so a search answer is either hits
    // or the "nothing matches" text, which starts like its template.
    let template = &guide.strings.no_match;
    let no_match_prefix = &template[..template.find('"').unwrap_or(0)];
    let matched_nothing = search.as_deref().is_some_and(|q| !q.trim().is_empty())
        && !no_match_prefix.is_empty()
        && answer.text.starts_with(no_match_prefix);
    Ok(if matched_nothing {
        Outcome::Empty
    } else {
        Outcome::Found
    })
}
