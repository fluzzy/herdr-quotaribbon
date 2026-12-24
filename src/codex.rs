use std::path::Path;

use serde_json::{Value, json};

use crate::run::{Cli, Session};
use crate::state::{self, Failure, Reason, Usage, Window, identity, nonempty, number, percent};

pub fn collect(cli: &Cli<'_>, profile: &Path) -> Result<Usage, Failure> {
    let mut session = cli.start(&["app-server"], Some(check))?;
    let init = request(
        &mut session,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"quotaribbon","title":"QuotaRibbon","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":false,"requestAttestation":false}
        }),
    )?;
    if !init.is_object() {
        return Err(Reason::ResponseError.into());
    }
    if let Some(home) = init["codexHome"].as_str()
        && Path::new(home).is_absolute()
        && !state::same_path(Path::new(home), profile)
    {
        return Err(Reason::ProfileMismatch.into());
    }
    session.send(json!({"method":"initialized"}))?;
    let before = read_account(&mut session, 2)?;
    query(session, &before).map_err(|reason| Failure {
        reason,
        account: Some(before.0),
    })
}

fn query(mut session: Session, before: &(String, Option<String>)) -> Result<Usage, Reason> {
    let response = request(
        &mut session,
        3,
        "account/rateLimits/read",
        json!({"excludeResetCreditDetails":true}),
    )?;
    let measured = state::now();
    let after = read_account(&mut session, 4)?;
    session.finish()?;
    let response_account = &response["accountId"];
    if *before != after
        || (!response_account.is_null()
            && nonempty(response_account).is_none_or(|id| Some(id) != before.1.as_deref()))
    {
        return Err(Reason::AccountChanged);
    }
    Ok(Usage {
        account: Some(before.0.clone()),
        measured,
        windows: windows(&response)?,
    })
}

fn read_account(session: &mut Session, id: i64) -> Result<(String, Option<String>), Reason> {
    account(&request(
        session,
        id,
        "account/read",
        json!({"refreshToken":false}),
    )?)
}

fn account(result: &Value) -> Result<(String, Option<String>), Reason> {
    let account = result.get("account").ok_or(Reason::ResponseError)?;
    if account.is_null() {
        return Err(Reason::LoggedOut);
    }
    match account["type"].as_str() {
        Some("chatgpt") => {}
        Some("apiKey" | "amazonBedrock" | "gcp") => return Err(Reason::ApiAuth),
        _ => return Err(Reason::Unsupported),
    }
    let routing = nonempty(&result["workspaceRouting"]["chatgptAccountId"]);
    let user = nonempty(&result["userId"]);
    let email = nonempty(&account["email"]);
    let identifier = user.or(email).ok_or(Reason::UnknownAccount)?;
    Ok((
        identity(&[
            if user.is_some() { "userId" } else { "email" },
            identifier,
            routing.unwrap_or_default(),
        ]),
        routing.map(str::to_owned),
    ))
}

fn check(message: &Value) -> Result<(), Reason> {
    let Some(method) = message.get("method") else {
        return Ok(());
    };
    let method = method.as_str().ok_or(Reason::ResponseError)?;
    if matches!(method, "applyPatchApproval" | "execCommandApproval")
        || [
            "turn/",
            "item/",
            "thread/",
            "rawResponse/",
            "rawResponseItem/",
            "model/",
            "hook/",
            "command/",
            "process/",
        ]
        .iter()
        .any(|p| method.starts_with(p))
    {
        return Err(Reason::ModelTurn);
    }
    Ok(())
}

fn request(session: &mut Session, id: i64, method: &str, params: Value) -> Result<Value, Reason> {
    session.send(json!({"id":id,"method":method,"params":params}))?;
    loop {
        let mut message = session.receive()?;
        if message.get("method").is_some() {
            if let Some(id) = message.get("id") {
                let valid = id.as_i64().is_some_and(|n| n.unsigned_abs() <= 1 << 53)
                    || id.as_str().is_some_and(|s| {
                        (1..=64).contains(&s.len())
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
                    });
                if !valid {
                    return Err(Reason::ResponseError);
                }
                session.send(
                    json!({"id":id,"error":{"code":-32601,"message":"unsupported by quotaribbon"}}),
                )?;
            }
        } else if message["id"].as_i64() == Some(id) {
            return message
                .get_mut("result")
                .map(Value::take)
                .ok_or(Reason::ResponseError);
        }
    }
}

fn windows(result: &Value) -> Result<Vec<Window>, Reason> {
    if !result.is_object() {
        return Err(Reason::ResponseError);
    }
    let bucket = if result["rateLimitsByLimitId"].is_null() {
        let legacy = &result["rateLimits"];
        if legacy["limitId"] != "codex" {
            return Err(Reason::NoUsage);
        }
        legacy
    } else {
        &result["rateLimitsByLimitId"]["codex"]
    };
    let mut windows = Vec::new();
    for id in ["primary", "secondary"] {
        let w = &bucket[id];
        let Some(minutes) = number(&w["windowDurationMins"])
            .filter(|m| m.fract() == 0.0 && (1.0..=f64::from(u32::MAX / 60)).contains(m))
        else {
            continue;
        };
        let reset = number(&w["resetsAt"])
            .filter(|r| *r > 0.0 && *r < 10_000_000_000.0)
            .map(f64::floor);
        let used = (reset.is_some() || w["resetsAt"].is_null())
            .then(|| percent(&w["usedPercent"]))
            .flatten();
        windows.push(Window {
            seconds: minutes as u32 * 60,
            used,
            reset,
        });
    }
    windows.sort_by_key(|w| w.seconds);
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_user_id_and_workspace_with_email_fallback() {
        let snapshot = |user: Option<&str>, email: Option<&str>, workspace: Option<&str>| {
            account(
                &json!({"account":{"type":"chatgpt","email":email},"userId":user,
                "workspaceRouting":{"chatgptAccountId":workspace}}),
            )
            .unwrap()
        };
        let before = snapshot(Some("user"), None, Some("workspace"));
        assert_eq!(
            before,
            snapshot(Some("user"), Some("changed"), Some("workspace"))
        );
        assert_ne!(before, snapshot(Some("other"), None, Some("workspace")));
        assert_ne!(before, snapshot(Some("user"), None, Some("other")));
        assert!(snapshot(Some("user"), None, None).1.is_none());
        assert_eq!(
            account(&json!({"account":{"type":"chatgpt"},
                "workspaceRouting":{"chatgptAccountId":"workspace"}})),
            Err(Reason::UnknownAccount)
        );
        assert_ne!(
            snapshot(None, Some("one"), None),
            snapshot(None, Some("two"), None)
        );
    }

    #[test]
    fn failed_query_reports_the_confirmed_account() {
        let dir = crate::TestDir::new();
        let exe = dir.0.join("codex");
        state::write(
            &exe,
            br#"#!/bin/sh
while read -r line; do
  case $line in
    *'"id":1,'*) echo '{"id":1,"result":{}}' ;;
    *'"id":2,'*) echo '{"id":2,"result":{"account":{"type":"chatgpt"},"userId":"user"}}' ;;
    *'"id":3,'*) exit 1 ;;
  esac
done
"#,
            0o700,
        )
        .unwrap();
        let cli = Cli {
            exe: &exe,
            cwd: &dir.0,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
            vars: &[],
            remove: &[],
        };
        let failure = collect(&cli, &dir.0).err().unwrap();
        assert!(failure.reason.transient(), "{failure:?}");
        assert_eq!(failure.account, Some(identity(&["userId", "user", ""])));
    }

    #[test]
    fn selects_codex_limits_and_blocks_approval() {
        let body = json!({"rateLimitsByLimitId":{"codex":{
            "primary":{"windowDurationMins":10080,"usedPercent":21},
            "secondary":{"windowDurationMins":300,"usedPercent":54,"resetsAt":200}
        },"other":{"primary":{"windowDurationMins":1,"usedPercent":99}}}});
        assert_eq!(
            windows(&body).unwrap(),
            [
                Window {
                    seconds: 18000,
                    used: Some(54.0),
                    reset: Some(200.0)
                },
                Window {
                    seconds: 604800,
                    used: Some(21.0),
                    reset: None
                },
            ]
        );
        assert_eq!(
            account(&json!({"account":{"type":"apiKey"}})),
            Err(Reason::ApiAuth)
        );
        assert_eq!(account(&json!({"account":null})), Err(Reason::LoggedOut));
        assert_eq!(
            check(&json!({"method":"item/commandExecution/requestApproval","id":5})),
            Err(Reason::ModelTurn)
        );
    }
}
