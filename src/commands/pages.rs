//! `linkly pages`: Linkly AI Pages moved to its own CLI, `pages` (npm
//! linkly-pages-cli). Every old command gets the same answer: how to install
//! and sign in to the new one, and which `pages` command replaces it.
//!
//! The command is recognized from the raw arguments, before clap parses them
//! (`moved_call`), so whatever followed `pages` gets the notice: a flag clap
//! would refuse, a path that is not UTF-8, and a `--json` anywhere, which also
//! keeps the skills notice off stdout.

use std::ffi::{OsStr, OsString};

use crate::output;

/// What `linkly pages …` prints, whatever followed it.
pub const MOVED: &str = "\
Linkly AI Pages has moved to its own CLI, the Linkly Pages CLI (`pages`). \
`linkly pages` no longer publishes or manages Pages.

Install it and sign in once (needs Node.js 20 or later):
  npm install -g linkly-pages-cli
  pages auth login

The same commands there, for a Page:
  linkly pages save --file-path <file> [--url <page>]    ->  pages page save <file> [--url <page>]
  linkly pages save --content <text> --content-type <t>  ->  pages page save --content <text> --type <t>
  linkly pages list                                      ->  pages page list
  linkly pages get --url <page>                          ->  pages page get <page>
  linkly pages update --url <page> ...                   ->  pages page update <page> ...
  linkly pages delete --url <page>                       ->  pages page delete <page>
  linkly pages setup                                     ->  pages site create

For your homepage (https://<address>.linklyai.page/):
  linkly pages save --url <homepage> --file-path <file>  ->  pages site update --home <file>
  linkly pages update --url <homepage> --title/--description
                                                         ->  pages site update --name/--bio
  linkly pages delete --url <homepage>                   ->  pages site update --home default
  linkly pages get --url <homepage>                      ->  pages site get
With several sites, add --site <address> to the site commands.

To update a Page published with `linkly pages` or the desktop app, pass its
link: pages page save <file> --url <page>. Saving the same file again finds
only Pages the new CLI published.

Run `pages help` for everything else. Docs: https://pages.linkly.ai";

/// An old `linkly pages` command, with the global flags that shape its answer.
#[derive(Debug, PartialEq, Eq)]
pub struct MovedCall {
    pub json: bool,
    pub exit_code: bool,
}

/// `Some` when `args` (the whole command line, program name first) run
/// `linkly pages`: the first argument that is not a global flag is `pages`.
/// Global flags count anywhere, as clap reads them: `--json` and
/// `--exit-code` before or after `pages`.
pub fn moved_call(args: &[OsString]) -> Option<MovedCall> {
    let mut call = MovedCall {
        json: false,
        exit_code: false,
    };
    let mut rest = args.iter().skip(1);
    loop {
        let arg = rest.next()?;
        match arg.to_str() {
            Some("--json") => call.json = true,
            Some("--exit-code") => call.exit_code = true,
            // `--client` takes a value: the next argument, or after `=`.
            Some("--client") => {
                rest.next()?;
            }
            Some(flag) if flag.starts_with("--client=") => {}
            Some("pages") => break,
            // Another command, `--help`, `--version`, or something clap
            // should answer: not this one.
            _ => return None,
        }
    }
    for arg in rest {
        if is_flag(arg, "--json") {
            call.json = true;
        } else if is_flag(arg, "--exit-code") {
            call.exit_code = true;
        }
    }
    Some(call)
}

/// `arg` is `flag`, or `flag=<value>`.
fn is_flag(arg: &OsStr, flag: &str) -> bool {
    arg.to_str().is_some_and(|arg| {
        arg == flag
            || arg
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

/// Answer an old `linkly pages` command: always an error, so a script or an
/// agent that ran it does not take it for done.
pub fn run(json_mode: bool) -> anyhow::Result<()> {
    output::print_error(MOVED, json_mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        std::iter::once("linkly")
            .chain(list.iter().copied())
            .map(OsString::from)
            .collect()
    }

    fn plain() -> Option<MovedCall> {
        Some(MovedCall {
            json: false,
            exit_code: false,
        })
    }

    #[test]
    fn any_old_command_is_recognized() {
        assert_eq!(moved_call(&args(&["pages"])), plain());
        assert_eq!(
            moved_call(&args(&[
                "pages",
                "save",
                "--file-path",
                "/Users/me/q3.html"
            ])),
            plain()
        );
        // What clap would refuse is answered here too.
        assert_eq!(moved_call(&args(&["pages", "--client"])), plain());
        assert_eq!(moved_call(&args(&["pages", "--help"])), plain());
        assert_eq!(moved_call(&args(&["pages", "--bogus", "x"])), plain());
    }

    #[test]
    fn global_flags_before_or_after_pages_shape_the_answer() {
        let both = Some(MovedCall {
            json: true,
            exit_code: true,
        });
        assert_eq!(
            moved_call(&args(&["--json", "--exit-code", "pages", "list"])),
            both
        );
        assert_eq!(
            moved_call(&args(&["pages", "list", "--json", "--exit-code"])),
            both
        );
        assert_eq!(
            moved_call(&args(&[
                "--client",
                "claude-code",
                "pages",
                "list",
                "--json=1"
            ])),
            Some(MovedCall {
                json: true,
                exit_code: false,
            })
        );
        assert_eq!(moved_call(&args(&["--client=codex", "pages"])), plain());
        // Not a flag, only a value that looks like one.
        assert_eq!(moved_call(&args(&["pages", "--jsonx"])), plain());
    }

    #[test]
    fn other_commands_are_left_to_clap() {
        assert_eq!(moved_call(&args(&[])), None);
        assert_eq!(moved_call(&args(&["search", "pages"])), None);
        assert_eq!(moved_call(&args(&["--help"])), None);
        assert_eq!(moved_call(&args(&["--client"])), None);
        // `pages` as the value of --client is a name, not the command.
        assert_eq!(moved_call(&args(&["--client", "pages", "status"])), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_answered_too() {
        use std::os::unix::ffi::OsStringExt;
        let mut list = args(&["pages", "save", "--file-path"]);
        list.push(OsString::from_vec(vec![0x66, 0xff, 0x2e, 0x6d, 0x64]));
        assert_eq!(moved_call(&list), plain());
    }

    #[test]
    fn the_answer_is_an_error() {
        assert!(run(false).is_err());
        assert!(run(true).is_err());
    }

    #[test]
    fn the_notice_names_the_package_the_sign_in_and_each_old_command() {
        assert!(MOVED.contains("npm install -g linkly-pages-cli"));
        assert!(MOVED.contains("pages auth login"));
        for old in ["save", "list", "get", "update", "delete", "setup"] {
            assert!(MOVED.contains(&format!("linkly pages {old}")), "{old}");
        }
        assert!(MOVED.contains("pages site update --home <file>"));
        assert!(MOVED.contains("--type <t>"));
        // The new CLI does not find Pages the old one made from the same file.
        assert!(MOVED.contains("pages page save <file> --url <page>"));
    }
}
