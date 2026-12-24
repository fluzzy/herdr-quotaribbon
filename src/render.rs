use crate::settings::{Format, Mode, Provider, Settings};
use crate::state::{Dirs, Record, Window};

const SEPARATOR: &str = " · ";
const MAX_CHARS: usize = 80;

pub fn line(dirs: &Dirs, settings: &Settings, now: f64) -> String {
    let records = Provider::ALL.map(|p| dirs.record(p, settings.service(p)));
    render(settings, &records, now)
}

fn render(s: &Settings, records: &[Option<Record>; 3], now: f64) -> String {
    let (stale, hide) = s.ages();
    let mut parts = Vec::new();
    for stage in 0..=4 {
        let compact = s.display.format == Format::Compact || stage >= 1;
        let reset = s.display.show_reset && stage < 3;
        parts = Provider::ALL
            .into_iter()
            .filter_map(|p| {
                let record = records[p as usize].as_ref()?;
                if !s.service(p).enabled || record.reason.is_some_and(|r| !r.transient()) {
                    return None;
                }
                let name = if compact {
                    ["C", "X", "A"][p as usize]
                } else {
                    p.name()
                };
                let usage = record.usage.as_ref()?;
                let age = now - usage.measured;
                if age < 0.0 {
                    return Some(format!("{name} --"));
                }
                if age >= f64::from(hide) {
                    let pending = record.started > record.finished && now - record.started < 60.0;
                    return Some(format!("{name} {}", if pending { "…" } else { "--" }));
                }
                let windows: Vec<_> = usage.windows.iter().filter(|w| w.seconds != 0).collect();
                let labels = s.display.window_labels || windows.len() != 1;
                let shown = if stage == 4 {
                    windows
                        .iter()
                        .copied()
                        .reduce(|a, b| if used(b, now) > used(a, now) { b } else { a })
                        .into_iter()
                        .collect()
                } else {
                    windows
                };
                if shown.is_empty() {
                    return Some(format!("{name} --"));
                }
                let values = shown
                    .into_iter()
                    .map(|w| window(w, s.display.mode, labels, reset, stage < 2, now))
                    .collect::<Vec<_>>()
                    .join(if compact { " " } else { " | " });
                let suffix = if age >= f64::from(stale) {
                    format!(" [stale {}m]", ((age / 60.0) as u64).clamp(1, 99_999_999))
                } else {
                    String::new()
                };
                Some(format!("{name} {values}{suffix}"))
            })
            .collect();
        if parts.join(SEPARATOR).chars().count() <= MAX_CHARS {
            break;
        }
    }
    while parts.join(SEPARATOR).chars().count() > MAX_CHARS {
        parts.pop();
    }
    parts.join(SEPARATOR)
}

fn used(w: &Window, now: f64) -> Option<f64> {
    w.used
        .filter(|u| (0.0..=100.0).contains(u) && w.reset.is_none_or(|t| t > now))
}

fn window(w: &Window, mode: Mode, labels: bool, reset: bool, minutes: bool, now: f64) -> String {
    let value = used(w, now).map_or_else(
        || "--".to_owned(),
        |u| {
            let shown = if mode == Mode::Used { u } else { 100.0 - u };
            format!("{}%", shown.floor() as u64)
        },
    );
    let label = if labels {
        format!("{} ", duration(w.seconds))
    } else {
        String::new()
    };
    let countdown = w
        .reset
        .map(|t| t - now)
        .filter(|&t| reset && t > 0.0 && t <= f64::from(w.seconds) + 3600.0)
        .map_or_else(String::new, |t| format!(" ({})", reset_text(t, minutes)));
    format!("{label}{value}{countdown}")
}

fn duration(seconds: u32) -> String {
    for (unit, suffix) in [(86400, "d"), (3600, "h"), (60, "m")] {
        if seconds.is_multiple_of(unit) {
            return format!("{}{suffix}", seconds / unit);
        }
    }
    format!("{seconds}s")
}

fn reset_text(seconds: f64, minutes: bool) -> String {
    if seconds >= 86400.0 {
        return format!("{}d+", (seconds / 86400.0) as u64);
    }
    let total = ((seconds / 60.0) as u64).max(1);
    match (total / 60, total % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, _) if !minutes => format!("{h}h+"),
        (h, m) => format!("{h}h {m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Reason, Usage};

    const NOW: f64 = 1_765_000_000.0;

    fn record(windows: &[(u32, f64, i32)]) -> Option<Record> {
        Some(Record {
            usage: Some(Usage {
                account: None,
                measured: NOW - 10.0,
                windows: windows
                    .iter()
                    .map(|&(hours, used, reset)| Window {
                        seconds: hours * 3600,
                        used: Some(used),
                        reset: (reset != 0).then(|| NOW + f64::from(reset) * 60.0),
                    })
                    .collect(),
            }),
            ..Record::default()
        })
    }

    #[test]
    fn display_options_and_day_countdown() {
        let records = [
            record(&[(5, 32.0, 0), (168, 68.0, 0)]),
            record(&[(5, 54.0, 101), (168, 21.0, 0)]),
            None,
        ];
        let mut s = Settings::default();
        assert_eq!(
            render(&s, &records, NOW),
            "Claude 5h 32% | 7d 68% · Codex 5h 54% (1h 41m) | 7d 21%"
        );
        let records = [
            record(&[(5, 32.0, -1), (168, 68.0, 650)]),
            record(&[(168, 21.0, 1800)]),
            None,
        ];
        assert_eq!(
            render(&s, &records, NOW),
            "Claude 5h -- | 7d 68% (10h 50m) · Codex 7d 21% (1d+)"
        );
        s.display.mode = Mode::Remaining;
        s.display.window_labels = false;
        assert_eq!(
            render(&s, &records, NOW),
            "Claude 5h -- | 7d 32% (10h 50m) · Codex 79% (1d+)"
        );
        s.display.show_reset = false;
        s.display.format = Format::Compact;
        assert_eq!(render(&s, &records, NOW), "C 5h -- 7d 32% · X 79%");
    }

    #[test]
    fn shortening_stages_preserve_the_most_used_window() {
        let mut s = Settings::default();
        s.service_mut(Provider::Agy).enabled = true;
        let agy = [(5, 50.0, 141), (168, 49.0, 5820)];
        let cases: &[(&[_], &[_], &str)] = &[
            (
                &[(168, 93.0, 650)],
                &[(168, 99.0, 1740)],
                "C 7d 93% (10h 50m) · X 7d 99% (1d+) · A 5h 50% (2h 21m) 7d 49% (4d+)",
            ),
            (
                &[(5, 32.0, 239), (168, 68.0, 650)],
                &[(168, 21.0, 8640)],
                "C 5h 32% (3h+) 7d 68% (10h+) · X 7d 21% (6d+) · A 5h 50% (2h+) 7d 49% (4d+)",
            ),
            (
                &[(5, 32.0, 239), (168, 68.0, 650)],
                &[(5, 54.0, 141), (168, 21.0, 8640)],
                "C 5h 32% 7d 68% · X 5h 54% 7d 21% · A 5h 50% 7d 49%",
            ),
        ];
        for &(claude, codex, expected) in cases {
            let mut records = [record(claude), record(codex), record(&agy)];
            assert_eq!(render(&s, &records, NOW), expected);
            if claude.len() == 2 && codex.len() == 2 {
                for r in records.iter_mut().flatten() {
                    r.usage.as_mut().unwrap().measured = NOW - 899.0;
                }
                assert_eq!(
                    render(&s, &records, NOW),
                    "C 7d 68% [stale 14m] · X 5h 54% [stale 14m] · A 5h 50% [stale 14m]"
                );
            }
        }
    }

    #[test]
    fn expired_cache_waits_or_goes_blank_on_failure() {
        let mut records = [record(&[(5, 10.0, 0)]), None, None];
        let r = records[0].as_mut().unwrap();
        r.usage.as_mut().unwrap().measured = NOW - 901.0;
        r.started = NOW - 1.0;
        assert_eq!(render(&Settings::default(), &records, NOW), "Claude …");
        records[0].as_mut().unwrap().finished = NOW;
        assert_eq!(render(&Settings::default(), &records, NOW), "Claude --");
        let r = records[0].as_mut().unwrap();
        r.reason = Some(Reason::Timeout);
        assert_eq!(render(&Settings::default(), &records, NOW), "Claude --");
        let r = records[0].as_mut().unwrap();
        r.usage.as_mut().unwrap().measured = NOW - 400.0;
        assert_eq!(
            render(&Settings::default(), &records, NOW),
            "Claude 5h 10% [stale 6m]"
        );
        records[0].as_mut().unwrap().reason = Some(Reason::LoggedOut);
        assert_eq!(render(&Settings::default(), &records, NOW), "");
    }
}
