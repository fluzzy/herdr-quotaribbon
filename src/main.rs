mod agy;
mod claude;
mod codex;
mod herdr;
mod popup;
mod render;
mod run;
mod settings;
mod setup;
mod state;

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use settings::{Provider, Settings};
use state::{Dirs, invalid};

const PLUGIN_ID: &str = "fluzzy.herdr-quotaribbon";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USAGE: &str = "usage: quotaribbon --version | launch <config> | startup | refresh | settings | settings-ui | toggle <claude|codex|agy> | setup | detach";

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let command = args.first().and_then(|s| s.to_str()).unwrap_or("");
    let rest = args.get(1..).unwrap_or_default();
    let result = match (command, rest) {
        ("--version", []) => {
            println!("quotaribbon {VERSION}");
            Ok(())
        }
        ("-h" | "--help", []) => {
            println!("{USAGE}");
            Ok(())
        }
        ("launch", [config]) => {
            tick(Path::new(config));
            Ok(())
        }
        ("refresh-worker", [config, state, socket]) => {
            // Stdin owns the launcher's refresh lock until this process exits.
            let _ = Dirs::new(config.into(), state.into())
                .and_then(|d| d.refresh(Path::new(socket), false));
            Ok(())
        }
        _ => dispatch(command, rest),
    };
    if let Err(error) = result {
        eprintln!("QuotaRibbon: {error}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn dirs() -> io::Result<Dirs> {
    let home = state::home();
    let dir = |key, fallback: PathBuf| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map_or(fallback, Into::into)
    };
    Dirs::new(
        dir(
            "HERDR_PLUGIN_CONFIG_DIR",
            home.join(".config/herdr/plugins/config").join(PLUGIN_ID),
        ),
        dir(
            "HERDR_PLUGIN_STATE_DIR",
            home.join(".local/state/herdr/plugins").join(PLUGIN_ID),
        ),
    )
}

fn socket() -> PathBuf {
    env::var_os("HERDR_SOCKET_PATH").unwrap_or_default().into()
}

fn tick(config: &Path) {
    if std::thread::Builder::new()
        .stack_size(64 << 10)
        .spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            std::process::exit(0);
        })
        .is_err()
    {
        return;
    }
    let root = match herdr::registry(config) {
        Ok(None) => return,
        Ok(Some(plugin)) if plugin.enabled == Some(false) => return,
        Ok(Some(plugin)) if plugin.enabled == Some(true) => plugin.plugin_root,
        _ => None,
    };
    let socket = &socket();
    let Ok((dirs, build)) = setup::launcher_dirs(config) else {
        return;
    };
    if let Some(root) = root {
        setup::follow_update(&dirs, &root, build.as_deref());
    }
    let Ok(settings) = Settings::load(&dirs.config) else {
        println!("QuotaRibbon: settings error");
        return;
    };
    let now = state::now();
    let line = render::line(&dirs, &settings, now);
    if !line.is_empty() {
        println!("{line}");
        let _ = io::stdout().flush();
    }
    if !dirs.due(&settings, now, false).is_empty()
        && let Ok(Some(lock)) = dirs.refresh_lock()
        && let Ok(exe) = env::current_exe()
    {
        let _ = run::command(&exe)
            .arg("refresh-worker")
            .args([&dirs.config, &dirs.state, socket])
            .stdin(Stdio::from(lock))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn dispatch(command: &str, rest: &[OsString]) -> io::Result<()> {
    let dirs = dirs()?;
    let socket = socket();
    match (command, rest) {
        ("startup", []) => {
            state::private_dir(&dirs.config)?;
            state::private_dir(&dirs.state)?;
            setup::update_launcher(&dirs)?;
        }
        ("refresh", []) => {
            let message = if let Some(_lock) = dirs.refresh_lock()? {
                dirs.refresh(&socket, true)?
            } else {
                "already running"
            };
            println!("QuotaRibbon refresh: {message}");
        }
        ("settings" | "setup" | "detach", []) => {
            let pane = match command {
                "settings" => "settings-ui",
                "setup" => "setup-ui",
                _ => "detach-ui",
            };
            herdr::request(
                &socket,
                "plugin.pane.open",
                serde_json::json!({"plugin_id": PLUGIN_ID, "entrypoint": pane}),
            )?;
        }
        ("settings-ui", []) => popup::settings(&dirs)?,
        ("setup-ui" | "detach-ui", []) => {
            let result = popup::edit(&dirs, &socket, command == "setup-ui", None);
            if let Err(e) = &result {
                println!("QuotaRibbon: {e}");
            }
            popup::wait_to_close();
            result?;
        }
        ("setup" | "detach", args) => {
            let install = command == "setup";
            let usage = if install {
                "usage: quotaribbon setup --herdr-config <path> [--dry-run | --yes] [--no-reload] [--pin-cli]"
            } else {
                "usage: quotaribbon detach --herdr-config <path> [--dry-run | --yes] [--no-reload]"
            };
            if matches!(args, [arg] if arg == "-h" || arg == "--help") {
                println!("{usage}");
            } else {
                let options = edit_options(args, install).ok_or_else(|| invalid(usage))?;
                popup::edit(&dirs, &socket, install, Some(options))?;
            }
        }
        ("toggle", [provider]) => {
            let p = Provider::ALL
                .into_iter()
                .find(|p| provider == p.id())
                .ok_or_else(|| invalid("expected claude, codex or agy"))?;
            println!(
                "QuotaRibbon: {} {}",
                popup::name(p),
                popup::on(popup::toggle(&dirs, p)?)
            );
        }
        _ => return Err(invalid(USAGE)),
    }
    Ok(())
}

fn edit_options(args: &[OsString], install: bool) -> Option<popup::Options> {
    let mut path = None;
    let mut apply = None;
    let mut reload = true;
    let mut pin = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "--herdr-config" if path.is_none() => {
                path = Some(std::path::absolute(args.next().filter(|p| !p.is_empty())?).ok()?);
            }
            "--dry-run" if apply.is_none() => apply = Some(false),
            "--yes" if apply.is_none() => apply = Some(true),
            "--no-reload" => reload = false,
            "--pin-cli" if install => pin = true,
            _ => return None,
        }
    }
    Some(popup::Options {
        path: path?,
        apply: apply.unwrap_or(false),
        reload,
        pin,
    })
}

#[cfg(test)]
struct TestDir(PathBuf);

#[cfg(test)]
impl TestDir {
    fn new() -> Self {
        let path = state::unique(&env::temp_dir(), "quotaribbon-test", "");
        state::private_dir(&path).unwrap();
        Self(path)
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
