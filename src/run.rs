use std::collections::VecDeque;
use std::env;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde_json::Value;
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};

use crate::state::Reason;

type Check = fn(&Value) -> Result<(), Reason>;

const STDOUT_LIMIT: usize = 1 << 20;
const STDERR_LIMIT: usize = 64 << 10;
static CANCELLED: OnceLock<Arc<AtomicBool>> = OnceLock::new();

pub fn handle_cancel() -> io::Result<()> {
    let flag = CANCELLED.get_or_init(|| Arc::new(AtomicBool::new(false)));
    for signal in [SIGINT, SIGTERM, SIGHUP, SIGQUIT] {
        signal_hook::flag::register(signal, flag.clone())?;
    }
    Ok(())
}

pub fn cancelled() -> bool {
    CANCELLED
        .get()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

pub fn find(name: &str, configured: Option<&Path>) -> Option<PathBuf> {
    let executable = |path: &Path| {
        path.is_absolute()
            && path
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = configured {
        return executable(path).then(|| path.to_owned());
    }
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| executable(p))
}

pub fn command(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    for (key, _) in env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"HERDR_") {
            command.env_remove(key);
        }
    }
    command.process_group(0);
    command
}

pub fn nonblocking(fd: impl AsFd) -> io::Result<()> {
    fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
    Ok(())
}

pub fn ready(fds: &mut [PollFd<'_>], deadline: Instant) -> io::Result<()> {
    loop {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if CANCELLED.get().is_some() {
            left = left.min(Duration::from_millis(50));
        }
        let timeout = Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: left.subsec_nanos().into(),
        };
        match poll(fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

pub fn retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

pub fn write_before(
    mut fd: impl Write + AsFd,
    mut bytes: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    while !bytes.is_empty() {
        ready(&mut [PollFd::new(&fd, PollFlags::OUT)], deadline)?;
        match fd.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if retry(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub struct Cli<'a> {
    pub exe: &'a Path,
    pub cwd: &'a Path,
    pub deadline: Instant,
    pub vars: &'a [(&'a str, &'a OsStr)],
    pub remove: &'a [&'a str],
}

impl Cli<'_> {
    pub fn start(&self, args: &[&str], check: Option<Check>) -> Result<Session, Reason> {
        let mut command = command(self.exe);
        command
            .args(args)
            .current_dir(self.cwd)
            .envs(self.vars.iter().copied());
        for key in self.remove {
            command.env_remove(key);
        }
        Session::start(command, self.deadline, check).map_err(Reason::from)
    }

    pub fn output(&self, args: &[&str]) -> Result<Output, Reason> {
        let mut session = self.start(args, None)?;
        while session.pump()? {}
        Ok(Output {
            status: session.status.unwrap(),
            stdout: std::mem::take(&mut session.stdout.data),
            stderr: std::mem::take(&mut session.stderr.data),
        })
    }
}

struct Pipe<T> {
    source: Option<T>,
    data: Vec<u8>,
}

impl<T: Read> Pipe<T> {
    fn new(source: Option<T>) -> Self {
        Self {
            source,
            data: Vec::new(),
        }
    }

    fn read(&mut self, limit: usize, exited: bool) -> Result<(), Reason> {
        let Some(source) = self.source.as_mut() else {
            return Ok(());
        };
        let mut buf = [0; 8192];
        match source.read(&mut buf) {
            Ok(0) => self.source = None,
            Ok(n) => {
                if self.data.len() + n > limit {
                    return Err(Reason::OutputLimit);
                }
                self.data.extend_from_slice(&buf[..n]);
            }
            // With the leader gone, an empty pipe has no more leader output.
            Err(e) if exited && e.kind() == io::ErrorKind::WouldBlock => self.source = None,
            Err(e) if retry(&e) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

pub struct Session {
    child: Option<Child>,
    status: Option<ExitStatus>,
    input: Option<ChildStdin>,
    stdout: Pipe<ChildStdout>,
    stderr: Pipe<ChildStderr>,
    deadline: Instant,
    offset: usize,
    check: Option<Check>,
    messages: VecDeque<Value>,
}

impl Session {
    fn start(mut command: Command, deadline: Instant, check: Option<Check>) -> io::Result<Self> {
        check_time(deadline)?;
        let mut child = command
            .stdin(if check.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let session = Self {
            input: child.stdin.take(),
            stdout: Pipe::new(child.stdout.take()),
            stderr: Pipe::new(child.stderr.take()),
            child: Some(child),
            status: None,
            deadline,
            offset: 0,
            check,
            messages: VecDeque::new(),
        };
        for fd in [
            session.input.as_ref().map(AsFd::as_fd),
            session.stdout.source.as_ref().map(AsFd::as_fd),
            session.stderr.source.as_ref().map(AsFd::as_fd),
        ]
        .into_iter()
        .flatten()
        {
            nonblocking(fd)?;
        }
        Ok(session)
    }

    fn pump(&mut self) -> Result<bool, Reason> {
        if let Some(child) = &self.child {
            check_time(self.deadline)?;
            let pid = Pid::from_child(child);
            let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
            match waitid(WaitId::Pid(pid), options) {
                Ok(Some(_)) => self.status = Some(self.cleanup()?),
                Ok(None) | Err(rustix::io::Errno::INTR) => {
                    let mut fds: Vec<_> = [
                        self.stdout.source.as_ref().map(AsFd::as_fd),
                        self.stderr.source.as_ref().map(AsFd::as_fd),
                    ]
                    .into_iter()
                    .flatten()
                    .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
                    .collect();
                    let step = Instant::now() + Duration::from_millis(25);
                    match ready(&mut fds, self.deadline.min(step)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(true),
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(e) => return Err(io::Error::from(e).into()),
            }
        }
        let exited = self.status.is_some();
        self.stdout.read(STDOUT_LIMIT, exited)?;
        self.stderr.read(STDERR_LIMIT, exited)?;
        if let Some(check) = self.check {
            self.parse(check)?;
        }
        Ok(!exited || self.stdout.source.is_some() || self.stderr.source.is_some())
    }

    pub fn send(&mut self, value: Value) -> Result<(), Reason> {
        check_time(self.deadline)?;
        let input = self.input.as_mut().ok_or(Reason::ResponseError)?;
        let mut data = serde_json::to_vec(&value).map_err(|_| Reason::ResponseError)?;
        data.push(b'\n');
        write_before(input, &data, self.deadline).map_err(Reason::from)
    }

    fn parse(&mut self, check: Check) -> Result<(), Reason> {
        let tail = &self.stdout.data[self.offset..];
        let end = if self.stdout.source.is_none() {
            tail.len()
        } else {
            tail.iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1)
        };
        self.offset += end;
        for line in tail[..end]
            .split(|&b| b == b'\n')
            .map(<[u8]>::trim_ascii)
            .filter(|line| !line.is_empty())
        {
            let value: Value = serde_json::from_slice(line).map_err(|_| Reason::ResponseError)?;
            if !value.is_object() {
                return Err(Reason::ResponseError);
            }
            check(&value)?;
            self.messages.push_back(value);
        }
        Ok(())
    }

    pub fn receive(&mut self) -> Result<Value, Reason> {
        loop {
            check_time(self.deadline)?;
            if let Some(message) = self.messages.pop_front() {
                return Ok(message);
            }
            if self.stdout.source.is_none() {
                return Err(Reason::ResponseError);
            }
            self.pump()?;
        }
    }

    pub fn finish(mut self) -> Result<(), Reason> {
        self.input.take();
        while self.pump()? {}
        self.status
            .unwrap()
            .success()
            .then_some(())
            .ok_or(Reason::ResponseError)
    }

    fn cleanup(&mut self) -> io::Result<ExitStatus> {
        let mut child = self.child.take().unwrap();
        // The unreaped leader keeps the group ID reserved until after the signal.
        let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.cleanup();
        }
    }
}

fn check_time(deadline: Instant) -> io::Result<()> {
    if cancelled() {
        Err(io::ErrorKind::Interrupted.into())
    } else if Instant::now() >= deadline {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(body: &str, timeout: Duration) -> Result<Output, Reason> {
        let dir = crate::TestDir::new();
        let path = dir.0.join("fake");
        crate::state::write(&path, format!("#!/bin/sh\n{body}\n").as_bytes(), 0o700).unwrap();
        Cli {
            exe: &path,
            cwd: &dir.0,
            deadline: Instant::now() + timeout,
            vars: &[],
            remove: &[],
        }
        .output(&[])
    }

    #[test]
    fn cleans_up_groups_across_exit_paths() {
        let dir = crate::TestDir::new();
        let path = dir.0.join("cli");
        for (end, expected) in [
            ("exit 0", Ok(())),
            ("exit 7", Err(Reason::ResponseError)),
            ("wait", Err(Reason::Timeout)),
        ] {
            let script = format!(
                "#!/bin/sh\n(sleep 2; touch escaped) </dev/null >/dev/null &\necho '{{}}'\n{end}\n"
            );
            crate::state::write(&path, script.as_bytes(), 0o700).unwrap();
            let cli = Cli {
                exe: &path,
                cwd: &dir.0,
                deadline: Instant::now() + Duration::from_secs(1),
                vars: &[],
                remove: &[],
            };
            let mut session = cli.start(&[], Some(|_| Ok(()))).unwrap();
            assert_eq!(
                session.receive().unwrap_or_else(|e| panic!("{end}: {e:?}")),
                serde_json::json!({})
            );
            assert_eq!(session.finish(), expected);
        }
        std::thread::sleep(Duration::from_secs(2));
        assert!(!dir.0.join("escaped").exists());
    }

    #[test]
    fn reads_leader_output_and_status_with_inherited_pipes() {
        let out = script(
            "sleep 2 &\nprintf payload\nprintf diagnostic >&2\nsleep 0.05\nexit 7",
            Duration::from_millis(1500),
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(7));
        assert_eq!(out.stdout, b"payload");
        assert_eq!(out.stderr, b"diagnostic");
    }

    #[test]
    fn aborts_when_model_activity_arrives_alongside_a_response() {
        let dir = crate::TestDir::new();
        let path = dir.0.join("cli");
        let script = br#"#!/bin/sh
printf '%s' '{"result":{}}
{"type":"user"}
'
read -r line
"#;
        crate::state::write(&path, script, 0o700).unwrap();
        let cli = Cli {
            exe: &path,
            cwd: &dir.0,
            deadline: Instant::now() + Duration::from_secs(2),
            vars: &[],
            remove: &[],
        };
        let mut session = cli.start(&[], Some(crate::claude::check)).unwrap();
        assert!(matches!(session.receive(), Err(Reason::ModelTurn)));
    }

    #[test]
    fn limits_both_pipes() {
        let timeout = Duration::from_secs(2);
        assert!(matches!(
            script("exec /bin/cat /dev/zero", timeout),
            Err(Reason::OutputLimit)
        ));
        assert!(matches!(
            script("exec /bin/cat /dev/zero >&2", timeout),
            Err(Reason::OutputLimit)
        ));
    }
}
