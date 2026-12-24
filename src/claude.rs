use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde_json::{Value, json};

use crate::run::{Cli, Session};
use crate::state::{self, Failure, Reason, Usage, Window, identity, nonempty, number, percent};

const FLAGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--safe-mode",
    "--no-session-persistence",
];

pub fn collect(cli: &Cli<'_>, profile: &Path) -> Result<Usage, Failure> {
    let user = std::env::var_os("USER")
        .filter(|u| Path::new(u).file_name() == Some(u.as_os_str()))
        .ok_or(Reason::ManagedPolicy)?;
    if managed(
        Path::new("/Library/Application Support/ClaudeCode"),
        Path::new("/Library/Managed Preferences"),
        &user,
    ) {
        return Err(Reason::ManagedPolicy.into());
    }
    let before = read_auth(cli, profile)?;
    query(cli, profile, &before).map_err(|reason| Failure {
        reason,
        account: Some(before.0),
    })
}

fn query(
    cli: &Cli<'_>,
    profile: &Path,
    before: &(String, Option<String>),
) -> Result<Usage, Reason> {
    let mut session = cli.start(FLAGS, Some(check))?;
    let init = request(
        &mut session,
        "quotaribbon-init-1",
        json!({"subtype":"initialize"}),
    )?;
    if let Some(init) = init {
        let account = &init["account"];
        if !account["apiKeySource"].is_null() || account["tokenSource"] == "none" {
            return Err(Reason::AccountChanged);
        }
        let gate = nonempty(&account["email"])
            .zip(nonempty(&account["organization"]))
            .map(|(email, org)| identity(&[email, org]));
        if gate.is_none() || gate != before.1 {
            return Err(Reason::AccountChanged);
        }
    }
    let body = request(
        &mut session,
        "quotaribbon-usage-1",
        json!({"subtype":"get_usage","skip_behaviors":true}),
    )?
    .ok_or(Reason::ResponseError)?;
    let received = state::now();
    session.finish()?;
    if read_auth(cli, profile)?.0 != before.0 {
        return Err(Reason::AccountChanged);
    }
    let (measured, windows) = usage(&body, received)?;
    if measured > received {
        return Err(Reason::NoUsage);
    }
    Ok(Usage {
        account: Some(before.0.clone()),
        measured,
        windows,
    })
}

fn read_auth(cli: &Cli<'_>, profile: &Path) -> Result<(String, Option<String>), Reason> {
    let out = cli.output(&["auth", "status", "--json"])?;
    let auth = serde_json::from_slice(&out.stdout).map_err(|_| Reason::ResponseError)?;
    let identity = parse_auth(&auth, profile)?;
    out.status
        .success()
        .then_some(identity)
        .ok_or(Reason::ResponseError)
}

fn parse_auth(auth: &Value, profile: &Path) -> Result<(String, Option<String>), Reason> {
    if !auth["loggedIn"].as_bool().ok_or(Reason::ResponseError)? {
        return Err(Reason::LoggedOut);
    }
    let method = auth["authMethod"].as_str().ok_or(Reason::ResponseError)?;
    if !auth["apiKeySource"].is_null() || matches!(method, "api_key" | "third_party") {
        return Err(Reason::ApiAuth);
    }
    if method != "claude.ai"
        || !(auth["apiProvider"].is_null() || auth["apiProvider"] == "firstParty")
    {
        return Err(Reason::Unsupported);
    }
    let reported = nonempty(&auth["configDirectory"]).ok_or(Reason::ProfileMismatch)?;
    if !state::same_path(Path::new(reported), profile) {
        return Err(Reason::ProfileMismatch);
    }
    let email = nonempty(&auth["email"]).ok_or(Reason::UnknownAccount)?;
    let org = nonempty(&auth["orgId"]).ok_or(Reason::UnknownAccount)?;
    let gate = nonempty(&auth["orgName"]).map(|org| identity(&[email, org]));
    Ok((identity(&[org, email]), gate))
}

pub(crate) fn check(message: &Value) -> Result<(), Reason> {
    if matches!(
        message["type"].as_str(),
        Some("assistant" | "user" | "result" | "stream_event")
    ) {
        return Err(Reason::ModelTurn);
    }
    Ok(())
}

fn request(session: &mut Session, id: &str, body: Value) -> Result<Option<Value>, Reason> {
    session.send(json!({"type":"control_request","request_id":id,"request":body}))?;
    loop {
        let mut message = session.receive()?;
        if message["type"] != "control_response" {
            continue;
        }
        let response = &mut message["response"];
        if response["request_id"] == id {
            return match response["subtype"].as_str() {
                Some("success") => Ok(Some(response["response"].take())),
                Some("error") => Ok(None),
                _ => Err(Reason::ResponseError),
            };
        }
    }
}

fn usage(body: &Value, received: f64) -> Result<(f64, Vec<Window>), Reason> {
    match body["rate_limits_available"].as_bool() {
        Some(true) => {}
        Some(false) => return Err(Reason::NoUsage),
        None => return Err(Reason::ResponseError),
    }
    let rates = &body["rate_limits"];
    if !rates.is_object()
        || !(body["subscription_type"].is_null() || body["subscription_type"].is_string())
    {
        return Err(Reason::ResponseError);
    }
    let mut windows = Vec::new();
    for (key, seconds) in [("five_hour", 18000), ("seven_day", 604800)] {
        let w = &rates[key];
        if w.is_null() {
            continue;
        }
        if !w.is_object() {
            return Err(Reason::ResponseError);
        }
        if w["utilization"].is_null() {
            continue;
        }
        let reset = w["resets_at"]
            .as_str()
            .and_then(timestamp)
            .filter(|r| *r > 0.0)
            .map(f64::floor);
        let used = (reset.is_some() || w["resets_at"].is_null())
            .then(|| percent(&w["utilization"]))
            .flatten();
        windows.push(Window {
            seconds,
            used,
            reset: number(&w["utilization"]).and(reset),
        });
    }
    // Claude can omit the breakdown while still reporting current limits.
    let as_of = &rates["seven_day_breakdown"]["as_of"];
    let measured = if as_of.is_null() {
        received
    } else {
        as_of.as_str().and_then(timestamp).ok_or(Reason::NoUsage)?
    };
    Ok((measured, windows))
}

fn managed(root: &Path, preferences: &Path, user: &OsStr) -> bool {
    let plist = "com.anthropic.claudecode.plist";
    let present = |path| !matches!(fs::symlink_metadata(path), Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory));
    present(root.join("managed-settings.json"))
        || present(preferences.join(plist))
        || present(preferences.join(user).join(plist))
        || match fs::read_dir(root.join("managed-settings.d")) {
            Ok(mut entries) => entries
                .any(|e| !matches!(e, Ok(e) if e.file_name().as_encoded_bytes().starts_with(b"."))),
            Err(e) => e.kind() != ErrorKind::NotFound,
        }
}

pub fn timestamp(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let digits = |start, end| {
        let field = s.get(start..end)?;
        field.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
        field.parse::<i64>().ok()
    };
    if (b.get(4), b.get(7), b.get(10), b.get(13), b.get(16))
        != (
            Some(&b'-'),
            Some(&b'-'),
            Some(&b'T'),
            Some(&b':'),
            Some(&b':'),
        )
    {
        return None;
    }
    let year = digits(0, 4)?;
    let month = usize::try_from(digits(5, 7)?).ok()?;
    let day = digits(8, 10)?;
    let hour = digits(11, 13)?;
    let minute = digits(14, 16)?;
    let second = digits(17, 19)?;
    let leap = |y| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let months = [
        31,
        28 + i64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if year == 0
        || !(1..=12).contains(&month)
        || !(1..=months[month - 1]).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut zone = s.get(19..)?;
    let mut fraction = 0.0;
    if let Some(rest) = zone.strip_prefix('.') {
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=9).contains(&n) {
            return None;
        }
        fraction = s[19..20 + n].parse().ok()?;
        zone = &rest[n..];
    }
    let offset = match zone.as_bytes() {
        [b'Z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2]
            if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit) =>
        {
            let hours = i64::from((h1 - b'0') * 10 + (h2 - b'0'));
            let minutes = i64::from((m1 - b'0') * 10 + (m2 - b'0'));
            if hours > 23 || minutes > 59 {
                return None;
            }
            (hours * 3600 + minutes * 60) * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };
    let previous = year - 1;
    let days = 365 * previous + previous / 4 - previous / 100 + previous / 400 - 719_162
        + months[..month - 1].iter().sum::<i64>()
        + day
        - 1;
    Some((days * 86_400 + hour * 3600 + minute * 60 + second - offset) as f64 + fraction)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_local_managed_policy_even_for_unreadable_entries() {
        let dir = crate::TestDir::new();
        let root = dir.0.join("ClaudeCode");
        let fragments = root.join("managed-settings.d");
        let prefs = dir.0.join("preferences");
        let user = OsStr::new("someone");
        fs::create_dir_all(&fragments).unwrap();
        fs::create_dir_all(prefs.join("someone")).unwrap();
        fs::write(fragments.join(".hidden"), b"").unwrap();
        assert!(!managed(&root, &prefs, user));
        let policy = root.join("managed-settings.json");
        std::os::unix::fs::symlink(root.join("missing"), &policy).unwrap();
        assert!(managed(&root, &prefs, user));
        fs::remove_file(policy).unwrap();
        fs::write(fragments.join("policy.json"), b"").unwrap();
        assert!(managed(&root, &prefs, user));
        fs::remove_dir_all(&fragments).unwrap();
        fs::write(&fragments, b"").unwrap();
        assert!(managed(&root, &prefs, user));
        fs::remove_file(fragments).unwrap();
        for base in [prefs.clone(), prefs.join("someone")] {
            let plist = base.join("com.anthropic.claudecode.plist");
            fs::write(&plist, b"").unwrap();
            assert!(managed(&root, &prefs, user));
            fs::remove_file(plist).unwrap();
        }
    }

    #[test]
    fn reads_subscription_and_rejects_model_activity() {
        let mut auth = json!({"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty",
            "configDirectory":"/profile","orgId":"org","orgName":"Team","email":"first-account"});
        let profile = Path::new("/profile");
        let account = parse_auth(&auth, profile).unwrap().0;
        assert!(!account.contains("first-account"));
        auth["email"] = json!("second-account");
        assert_ne!(parse_auth(&auth, profile).unwrap().0, account);
        auth["apiKeySource"] = json!("environment");
        assert_eq!(parse_auth(&auth, profile), Err(Reason::ApiAuth));
        assert_eq!(check(&json!({"type":"assistant"})), Err(Reason::ModelTurn));

        let (at, windows) = usage(
            &json!({"rate_limits_available":true,"rate_limits":{
                "five_hour":{"utilization":32.9,"resets_at":"2026-01-07T10:00:00Z"},
                "seven_day_breakdown":{"as_of":"2026-01-07T09:00:00.25+01:00"}
            }}),
            0.0,
        )
        .unwrap();
        assert_eq!(Some(at), timestamp("2026-01-07T08:00:00.25Z"));
        assert_eq!(windows[0].used, Some(32.9));
        assert_eq!(windows[0].reset, Some(at + 7199.75));
        assert_eq!(timestamp("2026-02-29T00:00:00Z"), None);
    }

    #[test]
    fn failed_query_reports_the_confirmed_account() {
        let dir = crate::TestDir::new();
        let exe = dir.0.join("claude");
        let auth = json!({"loggedIn":true,"authMethod":"claude.ai","orgId":"org",
            "email":"account","configDirectory":dir.0});
        let script = format!("#!/bin/sh\n[ \"$1\" = auth ] || exit 1\necho '{auth}'\n");
        state::write(&exe, script.as_bytes(), 0o700).unwrap();
        let cli = Cli {
            exe: &exe,
            cwd: &dir.0,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
            vars: &[],
            remove: &[],
        };
        let failure = collect(&cli, &dir.0).err().unwrap();
        assert!(failure.reason.transient(), "{failure:?}");
        assert_eq!(failure.account, Some(identity(&["org", "account"])));
    }

    #[test]
    fn uses_receive_time_when_breakdown_is_missing_after_a_reset() {
        let mut body = json!({"rate_limits_available":true,"subscription_type":"max","rate_limits":{
            "five_hour":null,
            "seven_day":{"utilization":52,"resets_at":"2026-12-30T02:00:00+00:00"},
            "seven_day_breakdown":null
        }});
        let (at, windows) = usage(&body, 1234.5).unwrap();
        assert_eq!(at, 1234.5);
        assert_eq!(
            windows,
            [Window {
                seconds: 604800,
                used: Some(52.0),
                reset: timestamp("2026-12-30T02:00:00Z"),
            }]
        );
        body["rate_limits"]["seven_day_breakdown"] = json!({"as_of":"garbled"});
        assert_eq!(usage(&body, 1234.5), Err(Reason::NoUsage));
    }
}
