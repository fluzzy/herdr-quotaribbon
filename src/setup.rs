use std::env;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, value};

use crate::run;
use crate::state::{self, Dirs, invalid};

const WRAPPER: &str = "tabbar.sh";
const LAUNCHER: &str = "quotaribbon-launcher";
const METADATA: &str = "launcher.json";
const RIGHT: &str = "tab_bar_right";

pub fn config_path(config: Option<&Path>, plugin_config: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(path) = config {
        return path.is_absolute().then(|| path.to_owned()).ok_or_else(|| {
            invalid(
                "HERDR_CONFIG_PATH must be absolute. Specify the full path with --herdr-config.",
            )
        });
    }
    // Debug servers use a separate config root.
    let root = plugin_config
        .and_then(Path::parent)
        .filter(|p| p.ends_with("plugins/config"))
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|p| p.is_absolute() && (p.ends_with("herdr") || p.ends_with("herdr-dev")))
        .ok_or_else(|| invalid("Cannot determine the Herdr config path. Use --herdr-config."))?;
    Ok(root.join("config.toml"))
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("launcher paths must be UTF-8"))
}

fn shell_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\"'\"'"))
}

fn entry(dirs: &Dirs) -> io::Result<InlineTable> {
    let wrapper = dirs.config.join(WRAPPER);
    let path = path_text(&wrapper)?;
    let quoted = if path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        path.to_owned()
    } else {
        shell_quote(path)
    };
    let mut entry = InlineTable::new();
    entry.insert("type", "command".into());
    entry.insert(
        "command",
        format!("/bin/sh {quoted} 2>/dev/null || :").into(),
    );
    entry.insert("interval_seconds", 5.into());
    entry.insert("timeout_seconds", 2.into());
    Ok(entry)
}

fn edit(original: &str, expected: &InlineTable, install: bool) -> io::Result<Option<String>> {
    let mut doc: DocumentMut = original
        .parse()
        .map_err(|_| invalid("Herdr config is not valid TOML"))?;
    if !doc.contains_key("ui") && install {
        doc["ui"] = Item::Table(Table::new());
    }
    let Some(ui) = doc.get_mut("ui") else {
        return Ok(None);
    };
    let ui = ui
        .as_table_mut()
        .filter(|t| !t.is_dotted())
        .ok_or_else(|| invalid("expected a [ui] table"))?;
    if !ui.contains_key(RIGHT) && install {
        ui[RIGHT] = value(Array::new());
    }
    let Some(right) = ui.get_mut(RIGHT) else {
        return Ok(None);
    };
    let array = right
        .as_array_mut()
        .ok_or_else(|| invalid("expected ui.tab_bar_right to be an array"))?;
    let mut indices = Vec::new();
    for (i, existing) in array.iter().enumerate() {
        let Some(table) = existing.as_inline_table() else {
            continue;
        };
        if table.get("command").and_then(toml_edit::Value::as_str)
            != expected.get("command").and_then(toml_edit::Value::as_str)
        {
            continue;
        }
        if table.len() != 4
            || table.get("type").and_then(toml_edit::Value::as_str) != Some("command")
            || table
                .get("interval_seconds")
                .and_then(toml_edit::Value::as_integer)
                != Some(5)
            || table
                .get("timeout_seconds")
                .and_then(toml_edit::Value::as_integer)
                != Some(2)
        {
            return Err(invalid("the QuotaRibbon entry was modified"));
        }
        indices.push(i);
    }
    match (install, indices.is_empty()) {
        (true, true) => array.push(expected.clone()),
        (false, false) => {
            for i in indices.into_iter().rev() {
                array.remove(i);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(doc.to_string()))
}

pub struct Plan {
    path: PathBuf,
    resolved: PathBuf,
    before: Option<Vec<u8>>,
    after: Option<String>,
}

impl Plan {
    pub fn new(path: &Path, dirs: &Dirs, install: bool) -> io::Result<Self> {
        let resolved = resolve(path)?;
        let before = snapshot(&resolved)?;
        let text = std::str::from_utf8(before.as_deref().unwrap_or_default())
            .map_err(|_| invalid("Herdr config must be UTF-8"))?;
        let after = edit(text, &entry(dirs)?, install)?;
        Ok(Self {
            path: path.into(),
            resolved,
            before,
            after,
        })
    }

    pub fn changes(&self) -> bool {
        self.after.is_some()
    }

    pub fn target(&self) -> &Path {
        &self.resolved
    }

    pub fn apply(self, dirs: &Dirs, install: bool) -> io::Result<()> {
        let _lock = dirs.settings_lock()?;
        if resolve(&self.path)? != self.resolved || snapshot(&self.resolved)? != self.before {
            return Err(invalid("Herdr config changed since the preview"));
        }
        if install {
            install_launcher(dirs)?;
            if !dirs.config.join("settings.json").exists() {
                crate::settings::Settings::default().save(&dirs.config)?;
            }
        }
        let Some(after) = self.after else {
            return Ok(());
        };
        if let Some(before) = &self.before {
            backup(dirs, before)?;
        }
        fs::create_dir_all(
            self.resolved
                .parent()
                .ok_or_else(|| invalid("missing config directory"))?,
        )?;
        if resolve(&self.path)? != self.resolved || snapshot(&self.resolved)? != self.before {
            return Err(invalid("Herdr config changed since the preview"));
        }
        let mode = fs::metadata(&self.resolved).map_or(0o600, |m| m.permissions().mode() & 0o777);
        state::write(&self.resolved, after.as_bytes(), mode)
    }
}

fn resolve(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
            let parent = path
                .parent()
                .ok_or_else(|| invalid("missing config directory"))?;
            let name = path
                .file_name()
                .ok_or_else(|| invalid("missing config name"))?;
            Ok(parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_owned())
                .join(name))
        }
        Err(e) => Err(e),
    }
}

fn snapshot(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match state::read(path, 1 << 20) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn backup(dirs: &Dirs, contents: &[u8]) -> io::Result<()> {
    let dir = dirs.state.join("backups");
    state::private_dir(&dir)?;
    state::write(&state::unique(&dir, "config", ".toml"), contents, 0o600)?;
    let mut backups: Vec<_> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            name.as_encoded_bytes().starts_with(b"config-")
                && name.as_encoded_bytes().ends_with(b".toml")
        })
        .map(|e| e.path())
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(5);
    for path in backups.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

fn build_id(m: &Metadata) -> String {
    format!("{}:{}:{}:{}", m.ino(), m.mtime(), m.mtime_nsec(), m.len())
}

fn install_launcher(dirs: &Dirs) -> io::Result<()> {
    state::private_dir(&dirs.config)?;
    state::private_dir(&dirs.state)?;
    let exe = env::current_exe()?;
    let build = build_id(&exe.metadata()?);
    let metadata = dirs.config.join(METADATA);
    let launcher = dirs.config.join(LAUNCHER);
    let wrapper = dirs.config.join(WRAPPER);
    let info =
        json!({"state_dir":path_text(&dirs.state)?,"version":crate::VERSION,"build_id":build});
    let current = state::read(&metadata, 64 << 10)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let script = format!(
        "exec 2>/dev/null </dev/null\nexec {} launch {}\n",
        shell_quote(path_text(&launcher)?),
        shell_quote(path_text(&dirs.config)?)
    );
    if current.as_ref() == Some(&info)
        && launcher.is_file()
        && state::read(&wrapper, script.len()).is_ok_and(|b| b == script.as_bytes())
    {
        return Ok(());
    }
    state::write(&launcher, &fs::read(exe)?, 0o700)?;
    state::write(&wrapper, script.as_bytes(), 0o600)?;
    state::write(&metadata, &serde_json::to_vec(&info)?, 0o600)
}

pub fn update_launcher(dirs: &Dirs) -> io::Result<()> {
    if dirs.config.join(WRAPPER).is_file() {
        let _lock = dirs.settings_lock()?;
        install_launcher(dirs)?;
    }
    Ok(())
}

pub fn follow_update(dirs: &Dirs, root: &Path, installed: Option<&str>) {
    if let Some(exe) = updated_binary(root, installed) {
        let _ = run::command(&exe)
            .arg("startup")
            .env("HERDR_PLUGIN_CONFIG_DIR", &dirs.config)
            .env("HERDR_PLUGIN_STATE_DIR", &dirs.state)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn updated_binary(root: &Path, installed: Option<&str>) -> Option<PathBuf> {
    if !root.is_absolute() {
        return None;
    }
    let exe = root.join("bin/quotaribbon");
    let metadata = exe.symlink_metadata().ok()?;
    if !metadata.is_file() || installed == Some(build_id(&metadata).as_str()) {
        return None;
    }
    // Reject symlinked path components before spawning from the registry.
    (exe.canonicalize().ok()? == exe).then_some(exe)
}

pub fn launcher_dirs(config: &Path) -> io::Result<(Dirs, Option<String>)> {
    if !config.is_absolute() {
        return Err(invalid("launcher config directory must be absolute"));
    }
    let meta: Value = serde_json::from_slice(&state::read(&config.join(METADATA), 64 << 10)?)
        .map_err(|_| invalid("invalid launcher metadata"))?;
    let state = meta["state_dir"]
        .as_str()
        .ok_or_else(|| invalid("missing launcher state directory"))?;
    let dirs = Dirs::new(config.to_owned(), state.into())?;
    Ok((dirs, meta["build_id"].as_str().map(str::to_owned)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_a_changed_regular_binary_in_the_registered_root() {
        let dir = crate::TestDir::new();
        let root = dir.0.canonicalize().unwrap();
        let bin = root.join("bin");
        let exe = bin.join("quotaribbon");
        fs::create_dir(&bin).unwrap();
        assert_eq!(updated_binary(&root, None), None);
        fs::create_dir(&exe).unwrap();
        assert_eq!(updated_binary(&root, None), None);
        fs::remove_dir(&exe).unwrap();
        fs::write(&exe, b"build A").unwrap();
        let installed = build_id(&exe.metadata().unwrap());
        assert_eq!(updated_binary(&root, Some(&installed)), None);
        fs::write(&exe, b"updated build B").unwrap();
        assert_eq!(updated_binary(&root, Some(&installed)), Some(exe.clone()));
        let elsewhere = root.join("elsewhere");
        fs::rename(&bin, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &bin).unwrap();
        assert_eq!(updated_binary(&root, Some(&installed)), None);
        fs::remove_file(&bin).unwrap();
        fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("quotaribbon"), exe).unwrap();
        assert_eq!(updated_binary(&root, Some(&installed)), None);
    }

    #[test]
    fn finds_debug_config_and_rejects_relative_override() {
        let plugin = Some(Path::new("/xdg/herdr-dev/plugins/config/quotaribbon"));
        assert_eq!(
            config_path(None, plugin).unwrap(),
            Path::new("/xdg/herdr-dev/config.toml")
        );
        assert!(config_path(Some(Path::new("relative.toml")), plugin).is_err());
        assert!(config_path(None, None).is_err());
    }

    #[test]
    fn retries_launcher_upgrade_if_wrapper_is_still_legacy() {
        let dir = crate::TestDir::new();
        let dirs = Dirs::new(dir.0.join("config"), dir.0.join("state")).unwrap();
        install_launcher(&dirs).unwrap();
        let wrapper = dirs.config.join(WRAPPER);
        let expected = fs::read(&wrapper).unwrap();
        fs::write(&wrapper, b"exec python3 legacy.py\n").unwrap();
        update_launcher(&dirs).unwrap();
        assert_eq!(fs::read(wrapper).unwrap(), expected);
    }

    #[test]
    fn adds_and_removes_the_existing_launcher_shape() {
        let dirs = Dirs::new("/plugin/root's dir".into(), "/state".into()).unwrap();
        let entry = entry(&dirs).unwrap();
        assert_eq!(
            entry.get("command").unwrap().as_str().unwrap(),
            "/bin/sh '/plugin/root'\"'\"'s dir/tabbar.sh' 2>/dev/null || :"
        );
        let before = "# config\n[ui]\ntab_bar_right = [\"clock\"] # clock\n[other]\nvalue = 1\n";
        let after = edit(before, &entry, true).unwrap().unwrap();
        assert!(after.contains("# clock"));
        assert!(edit(&after, &entry, true).unwrap().is_none());
        assert_eq!(edit(&after, &entry, false).unwrap().unwrap(), before);
        assert!(edit("[[ui.tab_bar_right]]\ntype = 'time'\n", &entry, true).is_err());
    }

    #[test]
    fn approval_refuses_a_changed_config() {
        let dir = crate::TestDir::new();
        let config = dir.0.join("herdr.toml");
        let dirs = Dirs::new(dir.0.join("config"), dir.0.join("state")).unwrap();
        let plan = Plan::new(&config, &dirs, true).unwrap();
        fs::write(&config, "# changed\n").unwrap();
        assert!(plan.apply(&dirs, true).is_err());
        assert!(!dirs.config.exists());
    }
}
