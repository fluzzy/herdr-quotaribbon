use std::env;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use rustix::termios::{
    LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcsetattr,
};
use serde_json::json;

use crate::settings::{Format, Mode, Provider, Settings};
use crate::state::{self, Dirs};
use crate::{herdr, render, run, setup};

struct Terminal(Termios);

impl Terminal {
    fn enter() -> io::Result<Self> {
        let stdin = io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut mode = saved.clone();
        mode.local_modes
            .remove(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG);
        mode.special_codes[SpecialCodeIndex::VMIN] = 1;
        mode.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&stdin, OptionalActions::Now, &mode)?;
        Ok(Self(saved))
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}

pub fn toggle(dirs: &Dirs, p: Provider) -> io::Result<bool> {
    let _lock = dirs.settings_lock()?;
    let mut settings = Settings::load(&dirs.config)?;
    let enabled = !settings.service(p).enabled;
    settings.service_mut(p).enabled = enabled;
    dirs.clear(p)?;
    settings.save(&dirs.config)?;
    Ok(enabled)
}

pub fn settings(dirs: &Dirs) -> io::Result<()> {
    let tty = io::stdin().is_terminal();
    let _terminal = tty.then(Terminal::enter).transpose()?;
    let mut stdin = io::stdin().lock();
    let mut error = None;
    loop {
        let settings = Settings::load(&dirs.config);
        if tty {
            print!("\x1b[2J\x1b[H");
        }
        println!("QuotaRibbon settings");
        if let Ok(s) = &settings {
            println!("  {}\n", render::line(dirs, s, state::now()));
            for (i, p) in Provider::ALL.into_iter().enumerate() {
                let service = s.service(p);
                let status = if service.enabled {
                    dirs.record(p, service)
                        .and_then(|r| r.reason)
                        .map_or("", |r| r.text())
                } else {
                    ""
                };
                println!(
                    "  {}  {:<13} {}    {status}",
                    i + 1,
                    name(p),
                    on(service.enabled)
                );
            }
            println!(
                "  m  Show: {:?}    f  Format: {:?}\n  r  Reset time: {}    l  Window labels: {}\n  i  Refresh: {}s    q  Close",
                s.display.mode,
                s.display.format,
                on(s.display.show_reset),
                on(s.display.window_labels),
                s.interval()
            );
        } else {
            println!("\n  QuotaRibbon: settings error\n  x  Reset to defaults    q  Close");
        }
        if let Some(message) = error.take() {
            println!("  {message}");
        }
        io::stdout().flush()?;
        let mut key = [0];
        loop {
            if stdin.read(&mut key)? == 0 || matches!(key[0], b'q' | 3 | 4) {
                return Ok(());
            }
            let valid = if settings.is_ok() {
                b"123mfrli".contains(&key[0])
            } else {
                key[0] == b'x'
            };
            if valid {
                break;
            }
        }
        if change(dirs, key[0]).is_err() {
            error = Some("Could not update settings");
        }
    }
}

fn change(dirs: &Dirs, key: u8) -> io::Result<()> {
    if let Some(&p) = b"123"
        .iter()
        .position(|&k| k == key)
        .and_then(|i| Provider::ALL.get(i))
    {
        return toggle(dirs, p).map(drop);
    }
    let _lock = dirs.settings_lock()?;
    if key == b'x' {
        Settings::restore(&dirs.config)?;
        for p in Provider::ALL {
            dirs.clear(p)?;
        }
        return Ok(());
    }
    let mut s = Settings::load(&dirs.config)?;
    match key {
        b'm' => {
            s.display.mode = if s.display.mode == Mode::Used {
                Mode::Remaining
            } else {
                Mode::Used
            }
        }
        b'f' => {
            s.display.format = if s.display.format == Format::Full {
                Format::Compact
            } else {
                Format::Full
            }
        }
        b'r' => s.display.show_reset = !s.display.show_reset,
        b'l' => s.display.window_labels = !s.display.window_labels,
        b'i' => s.set_interval(
            [60, 120, 300, 600]
                .into_iter()
                .find(|&v| v > s.interval())
                .unwrap_or(60),
        ),
        _ => return Ok(()),
    }
    s.save(&dirs.config)
}

pub fn on(enabled: bool) -> &'static str {
    if enabled { "ON" } else { "OFF" }
}

pub fn name(p: Provider) -> &'static str {
    if p == Provider::Agy {
        "Antigravity"
    } else {
        p.name()
    }
}

fn yes(question: &str) -> io::Result<bool> {
    prompt(&format!("{question} [y/N]"))
        .map(|answer| matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn prompt(text: &str) -> io::Result<String> {
    println!("{text}");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer)
}

pub struct Options {
    pub path: PathBuf,
    pub apply: bool,
    pub reload: bool,
    pub pin: bool,
}

pub fn edit(dirs: &Dirs, socket: &Path, install: bool, options: Option<Options>) -> io::Result<()> {
    println!("QuotaRibbon {}", if install { "setup" } else { "detach" });
    let path = match &options {
        Some(o) => o.path.clone(),
        None => setup::config_path(
            env::var_os("HERDR_CONFIG_PATH").as_deref().map(Path::new),
            env::var_os("HERDR_PLUGIN_CONFIG_DIR")
                .as_deref()
                .map(Path::new),
        )?,
    };
    let plan = setup::Plan::new(&path, dirs, install)?;
    let changed = plan.changes();
    println!("Herdr config {}", plan.target().display());
    if changed {
        let sign = if install { '+' } else { '-' };
        println!(
            "ui.tab_bar_right\n{sign} QuotaRibbon tabbar.sh command (5s interval, 2s timeout)"
        );
    } else {
        println!(
            "The QuotaRibbon entry is {}.",
            if install { "already present" } else { "absent" }
        );
    }

    if options.as_ref().is_some_and(|o| !o.apply) {
        println!("Dry run. Use --yes to apply.");
        return Ok(());
    }
    if !changed && !install {
        return Ok(());
    }
    if options.is_none() && !yes("Apply?")? {
        return Ok(());
    }
    plan.apply(dirs, install)?;
    println!(
        "{}.",
        if install {
            "Launcher installed"
        } else {
            "Entry removed"
        }
    );
    if install && options.as_ref().is_some_and(|o| o.pin) {
        let _lock = dirs.settings_lock()?;
        let mut s = Settings::load(&dirs.config)?;
        for p in Provider::ALL {
            let service = s.service_mut(p);
            if service.binary.is_none() {
                service.binary = run::find(p.id(), None);
            }
        }
        s.save(&dirs.config)?;
    }
    if changed
        && match &options {
            Some(o) => o.reload,
            None => yes("Reload the Herdr config now?")?,
        }
    {
        let response = herdr::request(socket, "server.reload_config", json!({}));
        let status = response.as_ref().ok().and_then(|r| r["status"].as_str());
        println!(
            "{}",
            match status {
                Some("applied") => "Herdr config reloaded.",
                Some("partial") => "Herdr config reload applied with warnings.",
                _ => "Herdr config reload did not apply. Run herdr server reload-config later.",
            }
        );
    }
    Ok(())
}

pub fn wait_to_close() {
    let _ = prompt("Press Enter to close.");
}
