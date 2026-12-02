//! `linkly devices`: the user's computers, as the remote gateway sees them.
//!
//! The gateway's `list_libraries` answer lists them with their libraries, ahead of the
//! linked cloud libraries:
//!
//! ```text
//! ## Local devices (3 online, …)
//!
//! ### Studio (device="mac-1a2b3c4d", default)
//! …
//! ### Windows 3c4d (device="win-3c4d5e6f")
//!
//! Did not answer, so its libraries are not listed. …
//! ### Not connected
//! …
//! ## Cloud libraries (2)
//! ```
//!
//! That part is printed as it is. Nothing here reads a library's line: its description is the
//! user's text and can span lines.

use anyhow::Result;

use crate::client::McpClient;
use crate::connection::ConnectionInfo;
use crate::output;

/// Printed below the list when there are several to look on.
const SEARCH_ANOTHER: &str = "\
Each remote command looks on one computer, the default one unless you pass --device.
To search another:
  linkly search \"<query>\" --remote --device <id>";

pub async fn list(client: &McpClient, conn: &ConnectionInfo, json_mode: bool) -> Result<()> {
    let answer = match client
        .call_tool("list_libraries", serde_json::json!({}), conn)
        .await
    {
        Ok(answer) => answer,
        Err(e) => return output::print_tool_error(&e, json_mode),
    };
    let computers = local_part(&answer);
    output::print_result(computers, json_mode);
    if !json_mode && online(computers).len() > 1 {
        println!("\n{SEARCH_ANOTHER}");
    }
    Ok(())
}

/// What a `list_libraries` answer says about the user's computers: all of it up to the cloud
/// libraries, or the whole answer when there is no such heading.
pub(crate) fn local_part(answer: &str) -> &str {
    // The last one: a description above it may hold the same words.
    match answer.rfind("\n## Cloud libraries") {
        Some(at) => answer[..at].trim_end(),
        None => answer,
    }
}

/// A computer that is online.
#[derive(Debug, PartialEq)]
pub(crate) struct OnlineComputer<'a> {
    pub name: &'a str,
    /// It told the gateway its libraries.
    pub answered: bool,
}

/// The computers that are online, in the gateway's order. Empty for an answer that does not
/// list them one by one.
pub(crate) fn online(computers: &str) -> Vec<OnlineComputer<'_>> {
    let mut found: Vec<OnlineComputer> = Vec::new();
    let mut lines = computers.lines().filter(|line| !line.trim().is_empty());
    while let Some(line) = lines.next() {
        let heading = line
            .strip_prefix("### ")
            .and_then(|rest| rest.rsplit_once(" (device=\""));
        if let Some((name, _)) = heading {
            // The line below the heading says it; what follows can be the user's text.
            let silent = lines
                .next()
                .is_some_and(|l| l.starts_with("Did not answer"));
            found.push(OnlineComputer {
                name,
                answered: !silent,
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREE: &str = "\
## Local devices (3 online, Pro plan allows 3)

Local libraries live on the user's computers. Document ids (local://<device>/<n>) work only on that device.

### Studio (device=\"mac-1a2b3c4d\", default)

Last used 2 minutes ago.

- local://mac-1a2b3c4d/work: first line
## Plans
Did not answer the mail
last line (3 docs, 1 folders)

### Windows 3c4d (device=\"win-3c4d5e6f\")

Not used since it connected.

No libraries found. Use the Settings → Libraries page to create one.

### Mac (old) (device=\"mac-5e6f7a8b\")

Did not answer, so its libraries are not listed. It may be busy or asleep.

### Not connected

- Mac 7a8b (device=\"mac-7a8b9c0d\"): waiting since 10:42 UTC because the plan limit of 3 devices was reached.";
    const CLOUD: &str = "\n\n## Cloud libraries (1)\n\n- **cloud://me/lib** (3 docs) [yours]: x\n\n## Default search scope\n\nWhen";

    #[test]
    fn the_local_part_ends_at_the_cloud_libraries() {
        assert_eq!(local_part(&format!("{THREE}{CLOUD}")), THREE);
        // Headings in a library's description do not end it.
        let described = THREE.replace("## Plans", "## Cloud libraries");
        assert_eq!(local_part(&format!("{described}{CLOUD}")), described);
        // Nothing to cut: the whole answer.
        for whole in [
            "No libraries available for this account.\n\nTo get started",
            "",
        ] {
            assert_eq!(local_part(whole), whole);
        }
    }

    #[test]
    fn online_computers_are_the_headings_with_a_device_id() {
        let names: Vec<(&str, bool)> = online(THREE).iter().map(|c| (c.name, c.answered)).collect();
        assert_eq!(
            names,
            vec![
                ("Studio", true),
                ("Windows 3c4d", true),
                ("Mac (old)", false)
            ]
        );
        // One computer, as an account gets it that cannot have several.
        let single = "## Local libraries\n\n### Libraries\n\n- work (3 docs, 1 folders)";
        assert!(online(single).is_empty());
        assert!(
            online("## Local devices\n\nRemote access has expired on this account.").is_empty()
        );
    }
}
