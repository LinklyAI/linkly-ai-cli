use std::time::{Duration, Instant};

use anyhow::Result;
use owo_colors::OwoColorize;
use serde::Deserialize;

use crate::cli::{ConnectionArgs, COMMUNITY_URL};
use crate::client::McpClient;
use crate::commands::auth::{mask_key, mask_lan_token, remote_key_origin};
use crate::connection::{self, ConnectionInfo, ConnectionMode, RemoteHealthResponse};

/// Individual check result.
struct Check {
    name: &'static str,
    ok: bool,
    detail: String,
    latency_ms: Option<u64>,
    advice: Option<String>,
}

/// Local / LAN health response.
#[derive(Deserialize)]
struct LocalHealthResponse {
    version: String,
    doc_count: u64,
    index_status: String,
}

/// Entry point from main.
///
/// With a connection flag (`--remote`, `--lan`, `--endpoint`) only that
/// connection is diagnosed, exactly as before. Without one, every connection
/// this machine can use is diagnosed at once and reported in groups: the
/// local Desktop always, the remote gateway and the LAN Desktop when
/// credentials for them are saved. The run succeeds when at least one group
/// is usable — an agent on a server with no Desktop but a working remote
/// connection is healthy, not broken.
pub async fn run_from_args(
    args: &ConnectionArgs,
    client: Option<&str>,
    json_mode: bool,
) -> Result<()> {
    if args.remote || args.lan || args.endpoint.is_some() {
        let (mode, checks) = diagnose(
            args.endpoint.as_deref(),
            args.token.as_deref(),
            args.lan,
            args.remote,
            client,
        )
        .await;
        let (mode_name, title) = match &mode {
            ConnectionMode::Local => ("local", "Local (this machine)"),
            ConnectionMode::Remote => ("remote", "Remote (--remote)"),
            ConnectionMode::Lan { saved: true, .. } => ("lan", "LAN (--lan)"),
            ConnectionMode::Lan { .. } => ("lan", "LAN (--endpoint)"),
        };
        // `--remote` / `--lan` without saved credentials fail like any other
        // check, but the JSON must not claim they were configured.
        let configured = match &mode {
            ConnectionMode::Remote => !matches!(connection::remote_api_key(), Ok(None)),
            ConnectionMode::Lan { saved: true, .. } => {
                !matches!(connection::read_lan_credentials(), Ok(None))
            }
            _ => true,
        };
        let group = Group {
            mode: mode_name,
            title,
            checks: Some(checks),
            configured,
            setup_hint: "",
        };
        if json_mode {
            // Same envelope as the flagless run, plus the single-connection
            // fields this command printed before groups existed, kept at the
            // top level for existing consumers.
            let mut obj = groups_json(std::slice::from_ref(&group));
            if let (Some(map), Some(checks)) = (obj.as_object_mut(), group.checks.as_ref()) {
                if let serde_json::Value::Object(legacy) = checks_json(checks, &mode) {
                    for (key, value) in legacy {
                        map.entry(key).or_insert(value);
                    }
                }
            }
            println!("{}", obj);
        } else {
            print_groups_human(std::slice::from_ref(&group));
        }
        if !group.usable() {
            // Empty message: the printed checks already explained.
            anyhow::bail!("");
        }
        return Ok(());
    }
    run_all(client, json_mode).await
}

/// Resolve one connection and run its checks. A resolution failure (no port
/// file, no saved credentials) becomes a single failed "Connection" check.
async fn diagnose(
    endpoint: Option<&str>,
    token: Option<&str>,
    lan: bool,
    remote: bool,
    client: Option<&str>,
) -> (ConnectionMode, Vec<Check>) {
    let mode = if remote {
        ConnectionMode::Remote
    } else if endpoint.is_some() || lan {
        ConnectionMode::Lan {
            endpoint: endpoint.unwrap_or_default().to_string(),
            saved: lan,
        }
    } else {
        ConnectionMode::Local
    };

    match connection::resolve(endpoint, token, lan, remote, client) {
        Ok(conn) => {
            let checks = match &conn.mode {
                ConnectionMode::Local => run_local(&conn).await,
                ConnectionMode::Lan { .. } => run_lan(&conn).await,
                ConnectionMode::Remote => run_remote(&conn).await,
            };
            (conn.mode, checks)
        }
        Err(e) => {
            let advice = match &mode {
                ConnectionMode::Local => {
                    "Launch Linkly AI Desktop on this machine, or use --remote / --lan."
                }
                ConnectionMode::Remote => concat!(
                    "Run `linkly auth login` to sign in ",
                    crate::agent_login_hint!(),
                    ".\n    Or paste a key from https://linkly.ai (Dashboard > API Keys): linkly auth set-key <your-api-key>"
                ),
                ConnectionMode::Lan { saved: true, .. } => {
                    "Run `linkly auth set-key <token> --lan --endpoint <url>` to save your LAN connection.\n    Find the address and token in Linkly AI Desktop > Agent usage > View MCP connection settings."
                }
                ConnectionMode::Lan { .. } => "Check --endpoint and --token values.",
            };
            // The error's first line states the problem; its how-to-connect
            // paragraph would repeat what the advice and the other groups say.
            let message = e.to_string();
            let checks = vec![Check {
                name: "Connection",
                ok: false,
                detail: message.lines().next().unwrap_or_default().to_string(),
                latency_ms: None,
                advice: Some(advice.to_string()),
            }];
            (mode, checks)
        }
    }
}

/// Failed checks that make a connection unusable. An outdated Desktop or an
/// inconclusive Desktop probe is worth reporting but does not block commands.
fn hard_failures(checks: &[Check]) -> usize {
    checks
        .iter()
        .filter(|c| !c.ok && c.name != "Version" && c.name != "Desktop probe")
        .count()
}

/// One connection in the all-connections report.
struct Group {
    /// "local" / "remote" / "lan" — the JSON `mode`.
    mode: &'static str,
    /// Human heading, naming the flag that selects this connection.
    title: &'static str,
    /// `None` when there are no credentials for it: shown, not diagnosed.
    checks: Option<Vec<Check>>,
    /// Whether the connection is set up at all. False also when a flag asked
    /// for a connection that has no saved credentials (diagnosed, and failed).
    configured: bool,
    /// What to run to set it up, for the not-configured case.
    setup_hint: &'static str,
}

impl Group {
    fn status(&self) -> &'static str {
        match &self.checks {
            None => "not_configured",
            Some(checks) if hard_failures(checks) > 0 => "error",
            Some(checks) if checks.iter().any(|c| !c.ok) => "warning",
            Some(_) => "ok",
        }
    }

    fn usable(&self) -> bool {
        matches!(self.status(), "ok" | "warning")
    }
}

async fn run_all(client: Option<&str>, json_mode: bool) -> Result<()> {
    // A corrupted credentials file counts as "configured": diagnosing it
    // surfaces the error instead of hiding it behind "not configured".
    let remote_saved = !matches!(connection::remote_api_key(), Ok(None));
    let lan_saved = !matches!(connection::read_lan_credentials(), Ok(None));

    // Run concurrently: the slowest connection sets the total time.
    let (local, remote, lan) = tokio::join!(
        diagnose(None, None, false, false, client),
        async {
            if remote_saved {
                Some(diagnose(None, None, false, true, client).await.1)
            } else {
                None
            }
        },
        async {
            if lan_saved {
                Some(diagnose(None, None, true, false, client).await.1)
            } else {
                None
            }
        },
    );

    let groups = [
        Group {
            mode: "local",
            title: "Local (this machine)",
            checks: Some(local.1),
            configured: true,
            setup_hint: "",
        },
        Group {
            mode: "remote",
            title: "Remote (--remote)",
            configured: remote.is_some(),
            checks: remote,
            setup_hint: concat!(
                "Not configured. Run `linkly auth login` to enable --remote ",
                crate::agent_login_hint!(),
                "."
            ),
        },
        Group {
            mode: "lan",
            title: "LAN (--lan)",
            configured: lan.is_some(),
            checks: lan,
            setup_hint:
                "Not configured. Run `linkly auth set-key <token> --lan --endpoint <url>` to enable --lan.",
        },
    ];

    if json_mode {
        println!("{}", groups_json(&groups));
    } else {
        print_groups_human(&groups);
    }

    if !groups.iter().any(Group::usable) {
        anyhow::bail!("");
    }
    Ok(())
}

// ── Local mode checks ────────────────────────────────────

async fn run_local(conn: &ConnectionInfo) -> Vec<Check> {
    let mut checks = Vec::new();

    // 1. Port file (already validated by resolve(), so if we're here it's ok)
    checks.push(Check {
        name: "Port file",
        ok: true,
        detail: "~/.linkly/port readable".to_string(),
        latency_ms: None,
        advice: None,
    });

    // 2. HTTP connectivity + 3. App status
    run_health_check(&mut checks, conn, false).await;

    // 4. MCP round-trip — Desktop's HTTP /health endpoint can be alive
    // while the MCP server is broken (initialize handshake hangs, tools/list
    // fails, transport mismatch). Without this check `linkly doctor` would
    // report "all green" yet every subsequent tool call fails. Mirrors the
    // remote-mode flow so all three connection modes have the same
    // diagnostic depth.
    let all_ok = checks.iter().all(|c| c.ok);
    if all_ok {
        run_mcp_roundtrip(&mut checks, conn).await;
    }

    checks
}

// ── LAN mode checks ─────────────────────────────────────

async fn run_lan(conn: &ConnectionInfo) -> Vec<Check> {
    let mut checks = Vec::new();

    // 0. Credentials — which address and token are in play.
    let token_preview = conn
        .auth_header
        .as_ref()
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(mask_lan_token)
        .unwrap_or_default();
    let detail = match &conn.mode {
        ConnectionMode::Lan { saved: true, .. } => format!(
            "LAN connection saved ({}, token {})",
            conn.base_url, token_preview
        ),
        _ => format!(
            "Using --endpoint and --token ({}, token {})",
            conn.base_url, token_preview
        ),
    };
    checks.push(Check {
        name: "Credentials",
        ok: true,
        detail,
        latency_ms: None,
        advice: None,
    });

    // 1. HTTP connectivity + 2. Auth + 3. App status
    run_health_check(&mut checks, conn, false).await;

    // 4. MCP round-trip (same rationale as `run_local`).
    let all_ok = checks.iter().all(|c| c.ok);
    if all_ok {
        run_mcp_roundtrip(&mut checks, conn).await;
    }

    checks
}

// ── Remote mode checks ──────────────────────────────────

async fn run_remote(conn: &ConnectionInfo) -> Vec<Check> {
    let mut checks = Vec::new();

    // 1. Credentials — same masking and wording as `linkly auth status`.
    let key_preview = conn
        .auth_header
        .as_ref()
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(mask_key)
        .unwrap_or_default();
    checks.push(Check {
        name: "Credentials",
        ok: true,
        detail: format!(
            "API key configured ({}, {})",
            key_preview,
            remote_key_origin()
        ),
        latency_ms: None,
        advice: None,
    });

    // 2. Server reachability + 3. Auth + 4. Tunnel status + the computers
    run_health_check(&mut checks, conn, true).await;
    name_the_account(&mut checks, conn).await;

    // 5. MCP round-trip (only if all previous checks passed)
    let all_ok = checks.iter().all(|c| c.ok);
    if all_ok {
        run_mcp_roundtrip(&mut checks, conn).await;
    }

    checks
}

/// Once the key works, say whose it is and on which plan. Without an answer
/// the Auth check stays as it was: the key did authenticate.
async fn name_the_account(checks: &mut [Check], conn: &ConnectionInfo) {
    let Some(auth) = checks.iter_mut().find(|c| c.name == "Auth" && c.ok) else {
        return;
    };
    let Some(key) = conn
        .auth_header
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer "))
    else {
        return;
    };
    if let Ok(account) = crate::account::lookup(&conn.base_url, key).await {
        auth.detail = account_detail(&account);
    }
}

fn account_detail(account: &crate::account::Account) -> String {
    format!(
        "Signed in as {}, {} plan",
        account.label(),
        crate::account::display_plan(account.plan.as_deref())
    )
}

/// The Computers check: how many the plan allows, how many are online, and
/// each one on a line of its own.
fn describe_devices(devices: &connection::RemoteDevices) -> String {
    let mut detail = format!(
        "{} of {} in use, {} online",
        devices.list.len(),
        devices.limit,
        devices.online
    );
    if let Some(plan) = devices.plan.as_deref() {
        detail.push_str(&format!(
            " ({} plan)",
            crate::account::display_plan(Some(plan))
        ));
    }
    let width = devices
        .list
        .iter()
        .map(|d| d.name.chars().count())
        .max()
        .unwrap_or(0);
    for device in &devices.list {
        let mut state = vec![if device.online { "online" } else { "offline" }.to_string()];
        if device.primary {
            state.push("primary".to_string());
        }
        if let Some(version) = &device.app_version {
            state.push(format!("v{}", version));
        }
        detail.push_str(&format!(
            "\n{:width$}  {}",
            device.name,
            state.join(", "),
            width = width
        ));
    }
    detail
}

// ── Shared health check ─────────────────────────────────

async fn run_health_check(checks: &mut Vec<Check>, conn: &ConnectionInfo, is_remote: bool) {
    let health_url = if is_remote {
        // `devices=1`: the account's computers too, for the Computers check.
        format!("{}/mcp/health?devices=1", conn.base_url)
    } else {
        format!("{}/health", conn.base_url)
    };

    let client = match crate::http::client_builder()
        .timeout(connection::health_check_timeout(is_remote))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            checks.push(Check {
                name: "Server",
                ok: false,
                detail: format!("HTTP client error: {}", e),
                latency_ms: None,
                advice: None,
            });
            return;
        }
    };

    let mut req = client.get(&health_url);
    if let Some(header) = &conn.auth_header {
        req = req.header("Authorization", header);
    }

    let start = Instant::now();
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let detail = if e.is_connect() {
                format!("{} unreachable", conn.base_url)
            } else if e.is_timeout() {
                format!("{} timed out", conn.base_url)
            } else {
                format!("Connection error: {}", e)
            };
            let base_advice = match &conn.mode {
                ConnectionMode::Local => "The CLI could not reach Linkly AI Desktop. This does not prove that Linkly AI Desktop is stopped.\n    If this command is running inside an AI-agent network sandbox:\n      1. Use the Linkly MCP integration if it is configured.\n      2. Otherwise, approve retrying this Linkly CLI command outside the network sandbox.\n    If that retry still fails, launch Linkly AI Desktop and try again."
                    .to_string(),
                ConnectionMode::Lan { .. } => "The CLI could not reach the configured Linkly AI Desktop endpoint. Check that the endpoint is correct, but note that this does not prove that Linkly AI Desktop is stopped.\n    If this command is running inside an AI-agent network sandbox:\n      1. Use the Linkly MCP integration if it is configured.\n      2. Otherwise, approve retrying this Linkly CLI command outside the network sandbox.\n    If that retry still fails, confirm Linkly AI Desktop is running on the target machine."
                    .to_string(),
                ConnectionMode::Remote => "Check your network connection.".to_string(),
            };
            // `doctor` exists to point at the real cause; a proxy silently in
            // the path is exactly the case where the raw error misleads.
            let advice = Some(match crate::connection::proxy_interception_note(conn) {
                Some(note) => format!("{}\n    {}", base_advice, note.replace('\n', "\n    ")),
                None => base_advice,
            });
            checks.push(Check {
                name: "Server",
                ok: false,
                detail,
                latency_ms: None,
                advice,
            });
            return;
        }
    };
    let latency = start.elapsed().as_millis() as u64;

    let status = resp.status().as_u16();

    // Auth check
    if status == 401 || status == 403 {
        let body = resp.text().await.unwrap_or_default();
        let (detail, advice) = match status {
            401 => {
                let advice = match &conn.mode {
                    ConnectionMode::Lan { saved: true, .. } => {
                        "The saved LAN token was rejected. Copy the current token from Desktop > Agent usage > View MCP connection settings\n    and run `linkly auth set-key <token> --lan --endpoint <url>`."
                    }
                    ConnectionMode::Lan { .. } => {
                        "Check your --token value (find it in Desktop > Agent usage > View MCP connection settings)."
                    }
                    ConnectionMode::Remote => crate::key_rejected_hint!(),
                    _ => "Unexpected auth failure for local connection.",
                };
                (
                    format!("Authentication failed (401): {}", body.trim()),
                    advice.to_string(),
                )
            }
            _ => {
                let advice = if body.contains("disabled") {
                    "Ask the Desktop owner to turn on \"Allow LAN access\" on the Agent usage page."
                } else {
                    "Check your credentials and permissions."
                };
                (
                    format!("Access denied (403): {}", body.trim()),
                    advice.to_string(),
                )
            }
        };
        // Server is reachable
        checks.push(Check {
            name: "Server",
            ok: true,
            detail: format!("{} reachable ({}ms)", conn.base_url, latency),
            latency_ms: Some(latency),
            advice: None,
        });
        checks.push(Check {
            name: "Auth",
            ok: false,
            detail,
            latency_ms: None,
            advice: Some(advice),
        });
        return;
    }

    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        checks.push(Check {
            name: "Server",
            ok: false,
            detail: match crate::connection::proxy_interception_note(conn) {
                Some(note) => format!(
                    "HTTP {}: {} — {}",
                    status,
                    body.trim(),
                    note.lines().next().unwrap_or_default().trim()
                ),
                None => format!("HTTP {}: {}", status, body.trim()),
            },
            latency_ms: Some(latency),
            advice: None,
        });
        return;
    }

    // Server OK
    let host_label = if is_remote {
        "mcp.linkly.ai".to_string()
    } else {
        conn.base_url.clone()
    };
    checks.push(Check {
        name: "Server",
        ok: true,
        detail: format!("{} reachable ({}ms)", host_label, latency),
        latency_ms: Some(latency),
        advice: None,
    });

    // Auth OK (implicit for 2xx)
    if conn.auth_header.is_some() {
        checks.push(Check {
            name: "Auth",
            ok: true,
            detail: "Authenticated".to_string(),
            latency_ms: None,
            advice: None,
        });
    }

    // Parse response body
    let body = resp.text().await.unwrap_or_default();

    if is_remote {
        // Remote: check tunnel status
        if let Ok(health) = serde_json::from_str::<RemoteHealthResponse>(&body) {
            let tunnel_status = health.tunnel.as_deref().unwrap_or("unknown");
            let ok = tunnel_status == "connected";
            checks.push(Check {
                name: "Tunnel",
                ok,
                detail: if ok {
                    "Desktop is connected".to_string()
                } else {
                    "Desktop is disconnected".to_string()
                },
                latency_ms: None,
                advice: if ok {
                    None
                } else {
                    Some(
                        "Launch Linkly AI Desktop and turn on \"Allow local access\" on the Agent usage page."
                            .to_string(),
                    )
                },
            });
            if let Some(devices) = &health.devices {
                checks.push(Check {
                    name: "Computers",
                    ok: true,
                    detail: describe_devices(devices),
                    latency_ms: None,
                    advice: None,
                });
            }
        }
    } else {
        // Local/LAN: parse app status
        if let Ok(health) = serde_json::from_str::<LocalHealthResponse>(&body) {
            checks.push(Check {
                name: "App",
                ok: true,
                detail: format!(
                    "v{}, {} docs, index: {}",
                    health.version, health.doc_count, health.index_status
                ),
                latency_ms: None,
                advice: None,
            });

            // Compatibility check is split out from the connectivity-focused
            // App check so the user can tell "Desktop is reachable" apart
            // from "Desktop has the features this CLI expects". A non-SemVer
            // app version (dev build, …) makes `check_desktop_version` return
            // Ok and we skip pushing a Version check entirely — false alarms
            // would be more annoying than the missing reassurance.
            match crate::version_check::check_desktop_version(&health.version) {
                Ok(()) => {
                    if semver::Version::parse(&health.version).is_ok() {
                        checks.push(Check {
                            name: "Version",
                            ok: true,
                            detail: format!(
                                "Desktop v{} meets CLI requirements (≥ v{})",
                                health.version,
                                crate::version_check::MIN_DESKTOP_VERSION_FOR_FULL_FEATURES
                                    .trim_end_matches("-beta.0")
                            ),
                            latency_ms: None,
                            advice: None,
                        });
                    }
                }
                Err(gap) => {
                    checks.push(Check {
                        name: "Version",
                        ok: false,
                        detail: format!(
                            "Desktop v{} is older than v{} (missing {})",
                            gap.actual, gap.required, gap.missing_features
                        ),
                        latency_ms: None,
                        advice: Some(format!(
                            "Update Desktop to v{} or later. Open Linkly AI Desktop > Settings > About > Check for Updates,\n    or download the latest installer from https://linkly.ai.",
                            gap.required
                        )),
                    });
                }
            }
        }
    }
}

// ── MCP round-trip check ────────────────────────────────

async fn run_mcp_roundtrip(checks: &mut Vec<Check>, conn: &ConnectionInfo) {
    let start = Instant::now();
    // The outer timeout overrides the per-operation timeouts inside connect (30s, remote 45s) / call_tool (60s),
    // since doctor should give a quick verdict rather than making the user wait.
    // Remote gets 65s: connect runs its own health check first (up to 15s there), then opens
    // the session with the same 45s every remote command has, so doctor never fails a
    // connection that the commands can use.
    // Uses tools/list (MCP built-in) instead of calling a specific tool, so it works
    // regardless of which tools the Desktop registers.
    let limit = if conn.is_remote {
        Duration::from_secs(65)
    } else {
        Duration::from_secs(10)
    };
    let result = tokio::time::timeout(limit, async {
        let client = McpClient::connect(conn).await?;
        let tools = client.list_tools().await?;
        anyhow::Ok((client, tools))
    })
    .await;

    let latency = start.elapsed().as_millis() as u64;

    match result {
        Ok(Ok((client, tools))) => {
            checks.push(Check {
                name: "MCP",
                ok: true,
                detail: format!(
                    "Round-trip OK, {} tools available ({}ms)",
                    tools.len(),
                    latency
                ),
                latency_ms: Some(latency),
                advice: None,
            });
            // The gateway answers tools/list itself, whatever state the Desktop is in.
            let tunnel_ok = checks.iter().any(|c| c.name == "Tunnel" && c.ok);
            if conn.is_remote && tunnel_ok {
                checks.extend(check_remote_desktop(&client, conn).await);
            }
        }
        Ok(Err(e)) => {
            checks.push(Check {
                name: "MCP",
                ok: false,
                detail: format!("MCP session failed: {}", e),
                latency_ms: Some(latency),
                advice: Some(roundtrip_advice(conn).to_string()),
            });
        }
        Err(_) => {
            checks.push(Check {
                name: "MCP",
                ok: false,
                detail: format!("Round-trip timed out ({}s)", limit.as_secs()),
                latency_ms: Some(latency),
                advice: Some(roundtrip_advice(conn).to_string()),
            });
        }
    }
}

fn roundtrip_advice(conn: &ConnectionInfo) -> &'static str {
    if conn.is_remote {
        "The MCP handshake or tool list did not complete at the remote gateway.\n    Check your network and try again in a moment."
    } else {
        "The MCP handshake or tool list did not complete.\n    Try again; if it keeps failing, restart Linkly AI Desktop."
    }
}

/// Whether the Desktop on the other end of the tunnel answers: the gateway's
/// `list_libraries` asks it. A failed request reports a diagnostic warning,
/// not a verdict about the Desktop.
async fn check_remote_desktop(client: &McpClient, conn: &ConnectionInfo) -> Option<Check> {
    let start = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        client.call_tool("list_libraries", serde_json::json!({}), conn),
    )
    .await;
    let answer = match &result {
        Ok(Ok(text)) => Ok(text.as_str()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out (30s)".to_string()),
    };
    remote_desktop_check(answer, start.elapsed().as_millis() as u64)
}

/// Reads only how the local section starts: what follows, and the cloud
/// section, carry names and descriptions written by users.
fn remote_desktop_check(answer: Result<&str, String>, latency: u64) -> Option<Check> {
    let probe_failed = answer.is_err();
    let (ok, detail, advice) = match answer {
        Ok(text) => {
            let local = text
                .split_once("## Local libraries\n")
                .map(|(_, rest)| rest);
            let local = local.unwrap_or_default().trim_start();
            if local.starts_with("### Libraries") {
                (
                    true,
                    "Answered a request through the tunnel".to_string(),
                    None,
                )
            } else if local.starts_with("Local Desktop could not be reached") {
                (
                    false,
                    "The gateway got no answer through the tunnel".to_string(),
                    Some("The Desktop may be busy or asleep, or its connection may have dropped.\n    Try again; if it keeps failing, restart Linkly AI Desktop. Pages and cloud libraries do not need it."),
                )
            } else {
                return None;
            }
        }
        Err(e) => (
            false,
            format!("Could not check whether the Desktop answers: {e}"),
            Some("Try again in a moment."),
        ),
    };
    Some(Check {
        name: if probe_failed {
            "Desktop probe"
        } else {
            "Desktop"
        },
        ok,
        detail,
        latency_ms: Some(latency),
        advice: advice.map(str::to_string),
    })
}

// ── Output formatters ───────────────────────────────────

/// The check lines of one connection, followed by advice for failed ones.
fn print_checks(checks: &[Check]) {
    let max_name_len = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);

    for check in checks {
        let label = if check.ok {
            "[ok]".green().to_string()
        } else if check.name == "Desktop probe" {
            "[WARN]".yellow().to_string()
        } else {
            "[FAIL]".red().to_string()
        };
        // Lines after the first line up under it.
        let indent = format!(
            "\n{}",
            " ".repeat(2 + max_name_len + 1 + 2 + strip_len(&label) + 1)
        );
        println!(
            "  {:width$}  {} {}",
            format!("{}:", check.name).dimmed(),
            label,
            check.detail.replace('\n', &indent),
            width = max_name_len + 1
        );
    }

    let advices: Vec<&str> = checks
        .iter()
        .filter(|c| !c.ok)
        .filter_map(|c| c.advice.as_deref())
        .collect();
    if !advices.is_empty() {
        println!();
        for advice in &advices {
            println!("  {}", advice);
        }
    }
}

/// Visible length of a label that may carry color codes.
fn strip_len(label: &str) -> usize {
    ["[ok]", "[WARN]", "[FAIL]"]
        .iter()
        .find(|plain| label.contains(*plain))
        .map_or(label.len(), |plain| plain.len())
}

fn print_groups_human(groups: &[Group]) {
    println!("{}", "Linkly AI Doctor".bold());
    for group in groups {
        println!();
        println!("{}", group.title.bold());
        match &group.checks {
            Some(checks) => print_checks(checks),
            None => println!("  {}", group.setup_hint.dimmed()),
        }
    }

    println!();
    let summary: Vec<String> = groups
        .iter()
        .map(|g| {
            let state = match g.status() {
                "ok" => "ok".green().to_string(),
                "warning" => "ok, with warnings".yellow().to_string(),
                "error" => "failed".red().to_string(),
                _ => "not configured".dimmed().to_string(),
            };
            let name = if g.mode == "lan" { "LAN" } else { g.mode };
            format!("{} {}", name, state)
        })
        .collect();
    println!("{} {}", "Summary:".bold(), summary.join(", "));
    if groups.iter().any(|g| g.status() == "error") {
        println!("Still stuck? Ask the community: {}", COMMUNITY_URL);
    }
}

fn groups_json(groups: &[Group]) -> serde_json::Value {
    let usable = groups.iter().filter(|g| g.usable()).count();
    let clean = groups
        .iter()
        .filter(|g| g.checks.is_some())
        .all(|g| g.status() == "ok");
    let status = if usable == 0 {
        "error"
    } else if clean {
        "ok"
    } else {
        "warning"
    };
    let groups_json: Vec<serde_json::Value> = groups
        .iter()
        .map(|g| match &g.checks {
            Some(checks) => {
                let mut obj = checks_json_for(checks, g.mode);
                obj["configured"] = serde_json::json!(g.configured);
                obj
            }
            None => serde_json::json!({
                "mode": g.mode,
                "configured": false,
                "status": "not_configured",
                "hint": g.setup_hint,
            }),
        })
        .collect();
    serde_json::json!({ "status": status, "groups": groups_json })
}

/// The single-connection JSON envelope (`doctor --remote --json` etc.).
fn checks_json(checks: &[Check], mode: &ConnectionMode) -> serde_json::Value {
    let mode = match mode {
        ConnectionMode::Local => "local",
        ConnectionMode::Lan { .. } => "lan",
        ConnectionMode::Remote => "remote",
    };
    checks_json_for(checks, mode)
}

fn checks_json_for(checks: &[Check], mode: &str) -> serde_json::Value {
    // Version and an inconclusive Desktop probe are warnings, not proof that
    // the connection is unusable. Keep JSON status and exit code consistent.
    let hard_failures = checks
        .iter()
        .filter(|c| !c.ok && c.name != "Version" && c.name != "Desktop probe")
        .count();
    let warnings = checks
        .iter()
        .filter(|c| !c.ok && (c.name == "Version" || c.name == "Desktop probe"))
        .count();
    let total_issues = hard_failures + warnings;

    let envelope_status = if hard_failures > 0 {
        "error"
    } else if warnings > 0 {
        "warning"
    } else {
        "ok"
    };

    let checks_json: Vec<serde_json::Value> = checks
        .iter()
        .map(|c| {
            let mut obj = serde_json::json!({
                "name": c.name,
                "ok": c.ok,
                "detail": c.detail,
            });
            if let Some(ms) = c.latency_ms {
                obj["latency_ms"] = serde_json::json!(ms);
            }
            if let Some(advice) = &c.advice {
                obj["advice"] = serde_json::json!(advice);
            }
            obj
        })
        .collect();

    // Collect advice from all failed checks
    let advice: String = checks
        .iter()
        .filter(|c| !c.ok && c.advice.is_some())
        .map(|c| c.advice.as_deref().unwrap())
        .collect::<Vec<_>>()
        .join("\n");

    serde_json::json!({
        "status": envelope_status,
        "mode": mode,
        "checks": checks_json,
        "issues": total_issues,
        "hard_failures": hard_failures,
        "warnings": warnings,
        "advice": if advice.is_empty() { serde_json::Value::Null } else { serde_json::json!(advice) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REACHED: &str = "# Libraries\n\n## Local libraries\n\n### Libraries\n\n- notes\n\n## Cloud libraries\n\n- Local Desktop could not be reached";
    const NOT_REACHED: &str = "# Libraries\n\n## Local libraries\n\nLocal Desktop could not be reached — your local libraries cannot be\nlisted or searched right now.\n\n## Cloud libraries\n\n### Libraries";
    const FREE: &str = "## Local libraries\n\nRemote access to local libraries (via the Linkly AI tunnel) requires a Pro\nsubscription";

    #[test]
    fn the_desktop_check_goes_by_the_local_section_alone() {
        // Text in the cloud section does not count, either way.
        assert!(remote_desktop_check(Ok(REACHED), 200).unwrap().ok);
        assert!(!remote_desktop_check(Ok(NOT_REACHED), 10_500).unwrap().ok);
        // Nobody asked the Desktop: no verdict.
        assert!(remote_desktop_check(Ok(FREE), 200).is_none());
        assert!(remote_desktop_check(Ok("No libraries available"), 200).is_none());
        assert_eq!(
            remote_desktop_check(Err("refused".into()), 200)
                .unwrap()
                .name,
            "Desktop probe"
        );
    }

    /// A remote gateway on loopback: health, the handshake, tools/list, and
    /// `list_libraries` answered with `libraries`, or with a JSON-RPC error
    /// when it is `None`.
    async fn fake_gateway(libraries: Option<&'static str>) -> ConnectionInfo {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, body) = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&request).to_string();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break (head.to_string(), body.to_string());
                        }
                    };
                    let body: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let reply = if head.starts_with("GET /mcp/health") {
                        serde_json::json!({ "status": "ok", "tunnel": "connected" })
                    } else if libraries.is_none() && body["method"] == "tools/call" {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "error": { "code": -32603, "message": "Internal error" }
                        })
                    } else if head.starts_with("POST ") && body.get("id").is_some() {
                        let result = match body["method"].as_str().unwrap_or_default() {
                            "initialize" => serde_json::json!({
                                "protocolVersion": body["params"]["protocolVersion"],
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "fake-gateway", "version": "0.0.0" }
                            }),
                            "tools/list" => serde_json::json!({ "tools": [] }),
                            _ => {
                                serde_json::json!({ "content": [{ "type": "text", "text": libraries }] })
                            }
                        };
                        serde_json::json!({ "jsonrpc": "2.0", "id": body["id"], "result": result })
                    } else {
                        serde_json::Value::Null
                    };
                    let response = if !reply.is_null() {
                        let reply = reply.to_string();
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
                    } else if head.starts_with("POST ") {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        ConnectionInfo {
            mcp_url: format!("{base_url}/mcp"),
            base_url,
            auth_header: None,
            is_remote: true,
            mode: ConnectionMode::Remote,
            client_name: None,
        }
    }

    #[tokio::test]
    async fn a_connected_tunnel_gets_a_desktop_check_and_a_disconnected_one_does_not() {
        for (libraries, expected) in [
            (REACHED, Some(true)),
            (NOT_REACHED, Some(false)),
            (FREE, None),
        ] {
            let conn = fake_gateway(Some(libraries)).await;
            let mut checks = vec![check("Tunnel", true)];
            run_mcp_roundtrip(&mut checks, &conn).await;
            let find = |name: &str| checks.iter().find(|c| c.name == name).map(|c| c.ok);
            assert_eq!(
                find("MCP"),
                Some(true),
                "the handshake works whatever the Desktop does"
            );
            assert_eq!(find("Desktop"), expected);
        }
        let conn = fake_gateway(Some(NOT_REACHED)).await;
        let mut checks = vec![check("Tunnel", false)];
        run_mcp_roundtrip(&mut checks, &conn).await;
        assert!(checks.iter().all(|c| c.name != "Desktop"));
    }

    #[tokio::test]
    async fn a_failed_desktop_request_gives_no_verdict_and_keeps_remote_usable() {
        let conn = fake_gateway(None).await;
        let mut checks = vec![check("Tunnel", true)];
        run_mcp_roundtrip(&mut checks, &conn).await;
        let find = |name: &str| checks.iter().find(|c| c.name == name).map(|c| c.ok);
        assert_eq!(find("MCP"), Some(true));
        assert_eq!(
            find("Desktop"),
            None,
            "a failed request says nothing about the Desktop"
        );
        assert_eq!(find("Desktop probe"), Some(false));
        let group = group(Some(checks));
        assert_eq!(group.status(), "warning");
        assert!(group.usable(), "`doctor --remote` must not fail on it");
        let json = checks_json_for(group.checks.as_ref().unwrap(), "remote");
        assert_eq!(json["hard_failures"], 0);
        assert_eq!(json["warnings"], 1);
        assert_eq!(json["status"], "warning");
    }

    #[test]
    fn the_computers_check_lists_each_one() {
        let devices: connection::RemoteDevices = serde_json::from_value(serde_json::json!({
            "plan": "max",
            "limit": 5,
            "online": 1,
            "list": [
                { "name": "MacBook Pro", "os": "macos", "online": true, "primary": true, "app_version": "1.9.0" },
                { "name": "Office PC", "os": "windows", "online": false, "primary": false, "app_version": null }
            ]
        }))
        .unwrap();
        assert_eq!(
            describe_devices(&devices),
            "2 of 5 in use, 1 online (Max plan)\nMacBook Pro  online, primary, v1.9.0\nOffice PC    offline"
        );
    }

    #[test]
    fn a_health_answer_without_computers_still_parses() {
        let health: RemoteHealthResponse =
            serde_json::from_str(r#"{"status":"ok","tunnel":"connected"}"#).unwrap();
        assert!(health.devices.is_none());
    }

    #[test]
    fn the_auth_check_names_the_account_and_plan() {
        let account = crate::account::Account {
            email: Some("a@b.c".to_string()),
            username: Some("ann".to_string()),
            plan: Some("max".to_string()),
        };
        assert_eq!(
            account_detail(&account),
            "Signed in as a@b.c (@ann), Max plan"
        );
    }

    fn check(name: &'static str, ok: bool) -> Check {
        Check {
            name,
            ok,
            detail: String::new(),
            latency_ms: None,
            advice: None,
        }
    }

    fn group(checks: Option<Vec<Check>>) -> Group {
        Group {
            mode: "remote",
            title: "Remote (--remote)",
            configured: checks.is_some(),
            checks,
            setup_hint: "",
        }
    }

    #[test]
    fn group_status_separates_failures_warnings_and_unconfigured() {
        assert_eq!(group(None).status(), "not_configured");
        assert_eq!(group(Some(vec![check("Server", true)])).status(), "ok");
        assert_eq!(
            group(Some(vec![check("Server", true), check("Version", false)])).status(),
            "warning"
        );
        assert_eq!(
            group(Some(vec![check("Server", false), check("Version", false)])).status(),
            "error"
        );
    }

    #[test]
    fn only_diagnosed_groups_without_hard_failures_are_usable() {
        assert!(!group(None).usable());
        assert!(group(Some(vec![check("Version", false)])).usable());
        assert!(!group(Some(vec![check("Connection", false)])).usable());
    }

    #[test]
    fn local_without_a_desktop_reports_a_connection_failure() {
        // No port file in a fresh HOME: resolution fails before any network.
        crate::test_helpers::with_temp_home("doctor_no_desktop", |_home| {
            let (mode, checks) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(diagnose(None, None, false, false, None));
            assert!(matches!(mode, ConnectionMode::Local));
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "Connection");
            assert!(!checks[0].ok);
        });
    }
}
