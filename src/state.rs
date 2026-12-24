use std::env;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{Mode, OFlags, fchmod, open};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::run::{self, Cli};
use crate::settings::{Provider, Service, Settings};
use crate::{agy, claude, codex, herdr};

const CACHE_LIMIT: usize = 64 << 10;
const SETTINGS_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Reason {
    NoIntegration,
    CliMissing,
    LoggedOut,
    ApiAuth,
    Unsupported,
    ProfileMismatch,
    ManagedPolicy,
    AccountChanged,
    UnknownAccount,
    NoUsage,
    ResponseError,
    Timeout,
    OutputLimit,
    ModelTurn,
}

impl Reason {
    /// The query failed without showing that the last usage is invalid.
    pub fn transient(self) -> bool {
        matches!(
            self,
            Self::NoUsage | Self::ResponseError | Self::Timeout | Self::OutputLimit
        )
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::NoIntegration => "integration not installed",
            Self::CliMissing => "CLI not found",
            Self::LoggedOut => "not signed in",
            Self::ApiAuth => "API authentication",
            Self::Unsupported => "unsupported CLI or account",
            Self::ProfileMismatch => "profile mismatch",
            Self::ManagedPolicy => "managed Claude settings",
            Self::AccountChanged => "account changed during query",
            Self::UnknownAccount => "account could not be verified",
            Self::NoUsage => "no usable limits",
            Self::ResponseError => "CLI response error",
            Self::Timeout => "CLI timed out",
            Self::OutputLimit => "CLI output exceeded limit",
            Self::ModelTurn => "unexpected model or command activity",
        }
    }
}

impl From<io::Error> for Reason {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::TimedOut {
            Self::Timeout
        } else {
            Self::ResponseError
        }
    }
}

/// A failed query, with the account when the CLI confirmed it before failing.
#[derive(Debug)]
pub struct Failure {
    pub reason: Reason,
    pub account: Option<String>,
}

impl From<Reason> for Failure {
    fn from(reason: Reason) -> Self {
        Self {
            reason,
            account: None,
        }
    }
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct Window {
    pub seconds: u32,
    pub used: Option<f64>,
    pub reset: Option<f64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Usage {
    pub account: Option<String>,
    pub measured: f64,
    pub windows: Vec<Window>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Record {
    pub binding: String,
    pub started: f64,
    pub finished: f64,
    pub failures: u32,
    pub reason: Option<Reason>,
    pub usage: Option<Usage>,
}

pub struct Dirs {
    pub config: PathBuf,
    pub state: PathBuf,
}

impl Dirs {
    pub fn new(config: PathBuf, state: PathBuf) -> io::Result<Self> {
        if !config.is_absolute() || !state.is_absolute() {
            return Err(invalid("plugin directories must be absolute"));
        }
        Ok(Self { config, state })
    }

    fn record_path(&self, p: Provider) -> PathBuf {
        self.state.join(format!("{}.json", p.id()))
    }

    pub fn record(&self, p: Provider, service: &Service) -> Option<Record> {
        let record: Record =
            serde_json::from_slice(&read(&self.record_path(p), CACHE_LIMIT).ok()?).ok()?;
        (record.binding == binding(p, service)).then_some(record)
    }

    fn save(&self, p: Provider, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record)?;
        if bytes.len() > CACHE_LIMIT {
            return Err(invalid("usage cache exceeds size limit"));
        }
        write(&self.record_path(p), &bytes, 0o600)
    }

    pub fn clear(&self, p: Provider) -> io::Result<()> {
        match fs::remove_file(self.record_path(p)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn settings_lock(&self) -> io::Result<File> {
        let lock = lock_file(&self.state, "settings.lock")?;
        lock.lock()?;
        Ok(lock)
    }

    fn refresh_settings_lock(&self, timeout: Duration) -> io::Result<Option<File>> {
        let deadline = Instant::now() + timeout;
        let lock = lock_file(&self.state, "settings.lock")?;
        while Instant::now() < deadline {
            if run::cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match lock.try_lock() {
                Ok(()) => return Ok(Some(lock)),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(None)
    }

    pub fn refresh_lock(&self) -> io::Result<Option<File>> {
        let file = lock_file(&self.state, "refresh.lock")?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn socket_failure(&self) -> Option<f64> {
        serde_json::from_slice(&read(&self.state.join("herdr-retry.json"), 128).ok()?).ok()
    }

    pub fn due(&self, s: &Settings, now: f64, manual: bool) -> Vec<Provider> {
        if self.socket_failure().is_some_and(|last| {
            let gap = if manual { 60 } else { s.interval() };
            (0.0..f64::from(gap)).contains(&(now - last))
        }) {
            return Vec::new();
        }
        Provider::ALL
            .into_iter()
            .filter(|&p| {
                let service = s.service(p);
                service.enabled
                    && self
                        .record(p, service)
                        .is_none_or(|r| r.due(s.interval(), now, manual))
            })
            .collect()
    }

    pub fn refresh(&self, socket: &Path, manual: bool) -> io::Result<&'static str> {
        run::handle_cancel()?;
        let s = Settings::load(&self.config)?;
        let due = self.due(&s, now(), manual);
        if due.is_empty() {
            return Ok("nothing due");
        }
        let retry = self.state.join("herdr-retry.json");
        let Ok(installed) = herdr::integrations(socket) else {
            if run::cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            write(&retry, &serde_json::to_vec(&now())?, 0o600)?;
            return Ok("Herdr integrations unavailable");
        };
        if retry.exists() {
            fs::remove_file(retry)?;
        }
        let work = self.state.join("work");
        private_dir(&work)?;
        let deadline = Instant::now() + Duration::from_secs(95);
        for p in due {
            let service = s.service(p);
            let Some(held) = self.refresh_settings_lock(SETTINGS_WAIT)? else {
                return Ok("settings busy");
            };
            if Settings::load(&self.config)?.service(p) != service {
                continue;
            }
            let mut record = self.record(p, service).unwrap_or_else(|| Record {
                binding: binding(p, service),
                ..Record::default()
            });
            let started = now();
            if record.started > started {
                record.usage = None;
                record.failures = 0;
            }
            record.started = started;
            self.save(p, &record)?;
            drop(held);
            let result = if installed[p as usize] {
                collect(p, service, &work, deadline)
            } else {
                Err(Reason::NoIntegration.into())
            };
            let Some(_held) = self.refresh_settings_lock(SETTINGS_WAIT)? else {
                return Ok("settings busy");
            };
            if Settings::load(&self.config)?.service(p) != service
                || self.record(p, service).is_none_or(|r| r.started != started)
            {
                continue;
            }
            record.finished = now().max(started);
            let (_, hide) = s.ages();
            record.apply(result, hide);
            self.save(p, &record)?;
        }
        if run::cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok("complete")
    }
}

impl Record {
    fn due(&self, interval: u32, now: f64, manual: bool) -> bool {
        if now < self.started {
            return true;
        }
        if manual {
            return now >= self.started + 60.0;
        }
        let last = self.finished.max(self.started);
        match self.reason {
            Some(Reason::ModelTurn) => false,
            Some(_) => {
                let factor = 1 << self.failures.saturating_sub(1).min(4);
                now >= last + f64::from((interval * factor).min(900))
            }
            None => {
                let reset = self
                    .usage
                    .iter()
                    .flat_map(|u| {
                        u.windows.iter().filter_map(|w| {
                            w.reset
                                .filter(|&r| r > u.measured && r + 10.0 > self.started)
                        })
                    })
                    .min_by(f64::total_cmp)
                    .map_or(f64::INFINITY, |r| r + 10.0);
                let regular = self.started + f64::from(interval);
                now >= regular.min(reset).max(last + 30.0)
            }
        }
    }

    fn apply(&mut self, result: Result<Usage, Failure>, hide: u32) {
        match result.and_then(|usage| {
            if (0.0..f64::from(hide)).contains(&(self.finished - usage.measured))
                && !usage.windows.is_empty()
            {
                Ok(usage)
            } else {
                Err(Failure {
                    reason: Reason::NoUsage,
                    account: usage.account,
                })
            }
        }) {
            Ok(usage) => {
                let keep = self.usage.as_ref().is_some_and(|old| {
                    old.account == usage.account && old.measured > usage.measured
                });
                if !keep {
                    self.usage = Some(usage);
                }
                self.reason = None;
                self.failures = 0;
            }
            Err(Failure { reason, account }) => {
                // Never show one account's usage after another signs in.
                if !reason.transient() || account.is_none() {
                    self.usage = None;
                }
                self.usage.take_if(|old| old.account != account);
                self.reason = Some(reason);
                self.failures = self.failures.saturating_add(1);
            }
        }
    }
}

fn collect(
    p: Provider,
    service: &Service,
    cwd: &Path,
    deadline: Instant,
) -> Result<Usage, Failure> {
    let exe = run::find(p.id(), service.binary.as_deref()).ok_or(Reason::CliMissing)?;
    let profile = profile(p, service);
    let mut vars = Vec::new();
    if let Some(var) = p.profile_var()
        && (p == Provider::Codex
            || service.profile_dir.is_some()
            || env::var_os(var).is_some_and(|v| !v.is_empty()))
    {
        vars.push((var, profile.as_os_str()));
    }
    if p == Provider::Agy {
        vars.push(("AGY_CLI_DISABLE_AUTO_UPDATE", std::ffi::OsStr::new("true")));
    }
    let cli = Cli {
        exe: &exe,
        cwd,
        deadline: deadline.min(Instant::now() + Duration::from_secs(60)),
        vars: &vars,
        remove: &[],
    };
    match p {
        Provider::Claude => claude::collect(&cli, &profile),
        Provider::Codex => codex::collect(&cli, &profile),
        Provider::Agy => Ok(agy::collect(&cli)?),
    }
}

pub fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn profile(p: Provider, service: &Service) -> PathBuf {
    service
        .profile_dir
        .clone()
        .or_else(|| {
            env::var_os(p.profile_var()?)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| home().join([".claude", ".codex", ".gemini"][p as usize]))
}

fn binding(p: Provider, service: &Service) -> String {
    let profile = profile(p, service);
    let binary = service.binary.as_deref().unwrap_or_else(|| Path::new(""));
    identity(&[
        profile.as_os_str().as_encoded_bytes(),
        binary.as_os_str().as_encoded_bytes(),
    ])
}

pub fn identity(parts: &[impl AsRef<[u8]>]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        let part = part.as_ref();
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    let digest = hash.finalize();
    format!(
        "{:032x}",
        u128::from_be_bytes(digest[..16].try_into().unwrap())
    )
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || (a.is_absolute()
            && b.is_absolute()
            && a.canonicalize()
                .is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b)))
}

pub fn number(v: &Value) -> Option<f64> {
    let n = v.as_f64()?;
    (n.abs() <= (1u64 << 53) as f64).then_some(n)
}

pub fn percent(v: &Value) -> Option<f64> {
    number(v).filter(|v| (0.0..=100.0).contains(v))
}

pub fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let dir = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    fchmod(dir, Mode::from_raw_mode(0o700))?;
    Ok(())
}

pub fn regular(path: &Path, access: OFlags) -> io::Result<File> {
    let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?);
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular file"));
    }
    Ok(file)
}

pub fn read(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = regular(path, OFlags::RDONLY)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("file exceeds size limit"));
    }
    Ok(bytes)
}

pub fn unique(dir: &Path, prefix: &str, suffix: &str) -> PathBuf {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        "{prefix}-{stamp}-{}-{count}{suffix}",
        std::process::id()
    ))
}

pub fn write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let temp = unique(
        path.parent().ok_or_else(|| invalid("file has no parent"))?,
        ".quotaribbon",
        ".tmp",
    );
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    let mode = Mode::from_raw_mode(mode as _);
    let mut file = File::from(open(&temp, flags, mode)?);
    let result = (|| {
        fchmod(&file, mode)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn lock_file(dir: &Path, name: &str) -> io::Result<File> {
    private_dir(dir)?;
    let file = regular(&dir.join(name), OFlags::RDWR | OFlags::CREATE)?;
    fchmod(&file, Mode::RUSR | Mode::WUSR)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduling_respects_reset_backoff_and_manual_floor() {
        let mut record = Record {
            started: 100.0,
            finished: 101.0,
            usage: Some(Usage {
                account: None,
                measured: 101.0,
                windows: vec![Window {
                    seconds: 18000,
                    used: Some(1.0),
                    reset: Some(140.0),
                }],
            }),
            ..Record::default()
        };
        assert!(!record.due(120, 149.0, false));
        assert!(record.due(120, 150.0, false));
        assert!(!record.due(120, 159.0, true));
        assert!(record.due(120, 160.0, true));
        record.finished = 145.0;
        assert!(!record.due(900, 174.0, false));
        assert!(record.due(900, 175.0, false));
        record.started = 175.0;
        assert!(!record.due(900, 205.0, false));
        assert!(!record.due(900, 1074.0, false));
        assert!(record.due(900, 1075.0, false));
        record.finished = 176.0;
        record.usage.as_mut().unwrap().windows.push(Window {
            seconds: 604800,
            used: Some(1.0),
            reset: Some(210.0),
        });
        assert!(record.due(900, 220.0, false));
        record.usage.as_mut().unwrap().windows.pop();
        record.started = 100.0;
        record.finished = 145.0;
        record.usage.as_mut().unwrap().measured = 142.0;
        assert!(!record.due(900, 175.0, false));
        record.finished = 101.0;
        record.apply(Err(Reason::ResponseError.into()), 900);
        record.apply(Err(Reason::ResponseError.into()), 900);
        assert!(!record.due(120, 340.0, false));
        assert!(record.due(120, 341.0, false));
        record.started = 341.0;
        assert!(!record.due(120, 346.0, false));
        assert!(!record.due(120, 580.0, false));
        assert!(record.due(120, 581.0, false));
    }

    #[test]
    fn transient_failures_keep_only_the_same_accounts_usage() {
        let record = |account: Option<&str>| Record {
            usage: Some(Usage {
                account: account.map(str::to_owned),
                measured: 100.0,
                windows: Vec::new(),
            }),
            ..Record::default()
        };
        for reason in [
            Reason::NoUsage,
            Reason::ResponseError,
            Reason::Timeout,
            Reason::OutputLimit,
        ] {
            for (old, confirmed, kept) in [
                (Some("a"), Some("a"), true),
                (Some("a"), Some("b"), false),
                (Some("a"), None, false),
                (None, None, false),
            ] {
                let mut r = record(old);
                let account = confirmed.map(str::to_owned);
                r.apply(Err(Failure { reason, account }), 900);
                assert_eq!(r.usage.is_some(), kept, "{reason:?} {old:?} {confirmed:?}");
                assert_eq!((r.reason, r.failures), (Some(reason), 1));
            }
        }
        for reason in [Reason::LoggedOut, Reason::AccountChanged, Reason::ModelTurn] {
            let mut r = record(Some("a"));
            let account = Some("a".to_owned());
            r.apply(Err(Failure { reason, account }), 900);
            assert!(r.usage.is_none(), "{reason:?}");
        }
        for (account, kept) in [("a", true), ("b", false)] {
            let mut r = record(Some("a"));
            r.finished = 101.0;
            let empty = record(Some(account)).usage.unwrap();
            r.apply(Ok(empty), 900);
            assert_eq!(r.reason, Some(Reason::NoUsage));
            assert_eq!(r.usage.is_some(), kept);
        }
    }

    #[test]
    fn bounds_refresh_lock_wait_and_preserves_cache_on_oversize() {
        let dir = crate::TestDir::new();
        let dirs = Dirs::new(dir.0.join("config"), dir.0.join("state")).unwrap();
        let lock = dirs.settings_lock().unwrap();
        let timeout = Duration::from_millis(25);
        assert!(dirs.refresh_settings_lock(timeout).unwrap().is_none());
        drop(lock);
        assert!(dirs.refresh_settings_lock(timeout).unwrap().is_some());

        let p = Provider::Agy;
        let file = dirs.record_path(p);
        let mut record = Record::default();
        dirs.save(p, &record).unwrap();
        let bytes = fs::read(&file).unwrap();
        record.binding = "x".repeat(CACHE_LIMIT);
        assert!(dirs.save(p, &record).is_err());
        assert_eq!(fs::read(file).unwrap(), bytes);
    }
}
