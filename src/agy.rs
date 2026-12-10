use serde_json::Value;

use crate::claude::timestamp;
use crate::run::Cli;
use crate::state::{self, Reason, Usage, Window, number};

pub fn collect(cli: &Cli<'_>) -> Result<Usage, Reason> {
    let cli = Cli {
        remove: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        ..*cli
    };
    let out = cli.output(&["--log-file", "/dev/null", "--version"])?;
    if !out.status.success() || !version(&out.stdout).is_some_and(|v| v >= (1, 5, 27)) {
        return Err(Reason::Unsupported);
    }
    let out = cli.output(&["--log-file", "/dev/null", "usage", "--json"])?;
    if !out.status.success() {
        let sign_in = [&out.stderr, &out.stdout]
            .into_iter()
            .any(|s| s.windows(7).any(|w| w.eq_ignore_ascii_case(b"sign in")));
        return Err(if sign_in {
            Reason::LoggedOut
        } else {
            Reason::ResponseError
        });
    }
    let body = serde_json::from_slice::<Value>(&out.stdout).map_err(|_| Reason::ResponseError)?;
    Ok(Usage {
        account: None,
        measured: state::now(),
        windows: windows(&body["command"]["data"]["groups"]),
    })
}

fn windows(groups: &Value) -> Vec<Window> {
    let buckets = groups
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| g["buckets"].as_array().into_iter().flatten());
    [("gemini-5h", 18000), ("gemini-weekly", 604800)]
        .into_iter()
        .filter_map(|(id, seconds)| {
            buckets
                .clone()
                .filter(|b| b["id"] == id)
                .find_map(|b| window(b, seconds))
        })
        .collect()
}

fn version(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    let mut parts = std::str::from_utf8(bytes).ok()?.trim().split('.');
    let mut read = || {
        let part = parts.next()?;
        part.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
        part.parse().ok()
    };
    let version = (read()?, read()?, read()?);
    parts.next().is_none().then_some(version)
}

fn window(bucket: &Value, seconds: u32) -> Option<Window> {
    let remaining = number(&bucket["remaining_fraction"]).filter(|p| (0.0..=1.0).contains(p))?;
    let whole = (remaining * 100.0).round();
    let used = if remaining == whole / 100.0 {
        100.0 - whole
    } else {
        (1.0 - remaining) * 100.0
    };
    let reset = bucket["reset_time"]
        .as_str()
        .and_then(timestamp)
        .filter(|&r| r != 0.0);
    Some(Window {
        seconds,
        used: Some(used),
        reset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recognizes_gemini_windows_and_exact_hundredths() {
        assert_eq!(version(b"1.5.27\n"), Some((1, 5, 27)));
        assert_eq!(version(b"agy 1.5.27"), None);
        let bucket =
            |id| json!({"id":id,"remaining_fraction":0.8,"reset_time":"1970-01-01T00:00:00Z"});
        assert_eq!(
            windows(&json!([{"buckets":[bucket("gemini-5h"),bucket("3p-5h")]},
                {"buckets":[bucket("gemini-5h")]}])),
            [Window {
                seconds: 18000,
                used: Some(20.0),
                reset: None
            }]
        );
    }

    #[test]
    fn strips_keys_from_both_agy_commands() {
        let dir = crate::TestDir::new();
        let exe = dir.0.join("agy");
        state::write(
            &exe,
            br#"#!/bin/sh
[ -z "${GEMINI_API_KEY+x}${GOOGLE_API_KEY+x}" ] || exit 1
if [ "$3" = --version ]; then echo 1.5.27; else echo '{}'; fi
"#,
            0o700,
        )
        .unwrap();
        let key = std::ffi::OsStr::new("test-key");
        let cli = Cli {
            exe: &exe,
            cwd: &dir.0,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(2),
            vars: &[("GEMINI_API_KEY", key), ("GOOGLE_API_KEY", key)],
            remove: &[],
        };
        assert!(collect(&cli).is_ok());
    }
}
