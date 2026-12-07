//! Who a remote API key belongs to, and on which plan: the gateway's
//! `/v1/validate`, which does not use any quota.

use std::time::Duration;

use serde::Deserialize;

/// The account behind a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    pub email: Option<String>,
    pub username: Option<String>,
    /// The plan as the gateway names it ("free", "pro", "max", …). An open
    /// string: a plan this CLI does not know is shown, never rejected.
    pub plan: Option<String>,
}

impl Account {
    /// For people: the email and the username, whichever are known.
    pub fn label(&self) -> String {
        match (&self.email, &self.username) {
            (Some(email), Some(username)) => format!("{} (@{})", email, username),
            (Some(email), None) => email.clone(),
            (None, Some(username)) => format!("@{}", username),
            (None, None) => "your account".to_string(),
        }
    }
}

/// Why the account could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LookupError {
    /// The gateway refused the key (401 / 403).
    Rejected,
    /// Anything else; a short reason for people.
    Unknown(String),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LookupError::Rejected => f.write_str("key rejected"),
            LookupError::Unknown(reason) => f.write_str(reason),
        }
    }
}

#[derive(Deserialize)]
struct ValidateResponse {
    email: Option<String>,
    username: Option<String>,
    quota: Option<ValidateQuota>,
}

#[derive(Deserialize)]
struct ValidateQuota {
    plan: Option<String>,
    tier: Option<String>,
}

/// Ask the gateway at `base_url` who `api_key` belongs to.
pub(crate) async fn lookup(base_url: &str, api_key: &str) -> Result<Account, LookupError> {
    let client = crate::http::client_builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| LookupError::Unknown(e.to_string()))?;
    let resp = client
        .get(format!("{}/v1/validate", base_url))
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|_| LookupError::Unknown("gateway unreachable".to_string()))?;
    let code = resp.status().as_u16();
    if code == 401 || code == 403 {
        return Err(LookupError::Rejected);
    }
    if !(200..300).contains(&code) {
        return Err(LookupError::Unknown(format!(
            "gateway returned HTTP {}",
            code
        )));
    }
    let body: ValidateResponse = resp
        .json()
        .await
        .map_err(|_| LookupError::Unknown("unexpected gateway response".to_string()))?;
    let (plan, tier) = body.quota.map(|q| (q.plan, q.tier)).unwrap_or((None, None));
    Ok(Account {
        email: body.email,
        username: body.username,
        plan: resolve_plan(plan, tier),
    })
}

/// The account's plan. Older gateways answered "pro" in `plan` for every paid
/// plan and named the exact one in `tier`, so `tier` wins over "pro".
fn resolve_plan(plan: Option<String>, tier: Option<String>) -> Option<String> {
    match (plan, tier) {
        (Some(plan), Some(tier)) if plan == "pro" && !tier.is_empty() => Some(tier),
        (plan, tier) => plan.or(tier),
    }
}

/// A plan for people: "max" reads "Max". Any plan is shown, known or not.
pub(crate) fn display_plan(plan: Option<&str>) -> String {
    let mut chars = match plan.map(str::trim) {
        Some(plan) if !plan.is_empty() => plan.chars(),
        _ => return "unknown".to_string(),
    };
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    first.unwrap_or_default() + chars.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    #[test]
    fn display_plan_capitalizes_any_plan() {
        assert_eq!(display_plan(Some("free")), "Free");
        assert_eq!(display_plan(Some("pro")), "Pro");
        assert_eq!(display_plan(Some("max")), "Max");
        assert_eq!(display_plan(Some("team")), "Team");
        assert_eq!(display_plan(Some("")), "unknown");
        assert_eq!(display_plan(None), "unknown");
    }

    #[test]
    fn plan_reads_the_exact_paid_plan() {
        assert_eq!(resolve_plan(s("max"), s("max")), s("max"));
        assert_eq!(resolve_plan(s("pro"), s("max")), s("max"));
        assert_eq!(resolve_plan(s("pro"), None), s("pro"));
        assert_eq!(resolve_plan(s("free"), s("free")), s("free"));
        assert_eq!(resolve_plan(s("team"), s("pro")), s("team"));
        assert_eq!(resolve_plan(None, s("max")), s("max"));
        assert_eq!(resolve_plan(None, None), None);
    }

    #[test]
    fn label_shows_what_is_known() {
        let account = |email: Option<String>, username: Option<String>| Account {
            email,
            username,
            plan: None,
        };
        assert_eq!(account(s("a@b.c"), s("ann")).label(), "a@b.c (@ann)");
        assert_eq!(account(s("a@b.c"), None).label(), "a@b.c");
        assert_eq!(account(None, s("ann")).label(), "@ann");
        assert_eq!(account(None, None).label(), "your account");
    }

    /// One HTTP answer on loopback, for `lookup`.
    async fn serve_once(status: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut chunk = [0u8; 4096];
                let _ = stream.read(&mut chunk).await;
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        base_url
    }

    #[tokio::test]
    async fn lookup_reads_the_account_and_its_plan() {
        let base = serve_once(
            "200 OK",
            r#"{"valid":true,"email":"a@b.c","username":"ann","quota":{"plan":"pro","tier":"max"}}"#,
        )
        .await;
        assert_eq!(
            lookup(&base, "lkai_x").await,
            Ok(Account {
                email: s("a@b.c"),
                username: s("ann"),
                plan: s("max"),
            })
        );
    }

    #[tokio::test]
    async fn lookup_tells_a_rejected_key_from_other_failures() {
        let base = serve_once("401 Unauthorized", "{}").await;
        assert_eq!(lookup(&base, "lkai_x").await, Err(LookupError::Rejected));
        let base = serve_once("502 Bad Gateway", "{}").await;
        assert_eq!(
            lookup(&base, "lkai_x").await,
            Err(LookupError::Unknown(
                "gateway returned HTTP 502".to_string()
            ))
        );
    }
}
