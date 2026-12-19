//! `linkly pages`: Linkly AI Pages moved to its own CLI, `pages` (npm
//! linkly-pages-cli). Every old command gets the same answer: how to install
//! and sign in to the new one, and which `pages` command replaces it.

use crate::output;

/// What `linkly pages …` prints, whatever followed it.
pub const MOVED: &str = "\
Linkly AI Pages has moved to its own CLI, the Linkly Pages CLI (`pages`). \
`linkly pages` no longer publishes or manages Pages.

Install it and sign in once (needs Node.js 20 or later):
  npm install -g linkly-pages-cli
  pages auth login

The same commands there:
  linkly pages save --file-path <file> [--url <url>]  ->  pages page save <file> [--url <url>]
  linkly pages list                                   ->  pages page list
  linkly pages get --url <url>                        ->  pages page get <url>
  linkly pages update --url <url> ...                 ->  pages page update <url> ...
  linkly pages delete --url <url>                     ->  pages page delete <url>
  linkly pages setup                                  ->  pages site create

Run `pages help` for everything else. Docs: https://pages.linkly.ai";

/// Answer an old `linkly pages` command: always an error, so a script or an
/// agent that ran it does not take it for done. `--json` after `pages` counts
/// too, as it did when the command was parsed.
pub fn run(args: &[String], json_mode: bool) -> anyhow::Result<()> {
    let json = json_mode || args.iter().any(|arg| arg == "--json");
    output::print_error(MOVED, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_old_command_fails_with_the_moved_notice() {
        let save = ["save", "--file-path", "/Users/me/q3.html"].map(String::from);
        assert!(run(&save, false).is_err());
        assert!(run(&[], true).is_err());
        assert!(run(&["list".to_string(), "--json".to_string()], false).is_err());
    }

    #[test]
    fn the_notice_names_the_package_the_sign_in_and_each_old_command() {
        assert!(MOVED.contains("npm install -g linkly-pages-cli"));
        assert!(MOVED.contains("pages auth login"));
        for old in ["save", "list", "get", "update", "delete", "setup"] {
            assert!(MOVED.contains(&format!("linkly pages {old}")), "{old}");
        }
    }
}
