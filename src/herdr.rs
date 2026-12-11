use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket, sockopt};
use serde_json::{Value, json};

use crate::state::{self, invalid};
use crate::{run, setup};

pub fn request(path: &Path, method: &str, params: Value) -> io::Result<Value> {
    if !path.is_absolute() {
        return Err(invalid("Herdr socket path is unavailable"));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&fd, FdFlags::CLOEXEC)?;
    run::nonblocking(&fd)?;
    match connect(&fd, &SocketAddrUnix::new(path)?) {
        Ok(()) => {}
        Err(rustix::io::Errno::INPROGRESS) => {
            run::ready(&mut [PollFd::new(&fd, PollFlags::OUT)], deadline)?;
            sockopt::socket_error(&fd)??;
        }
        Err(e) => return Err(e.into()),
    }
    let conn = UnixStream::from(fd);
    let line = format!(
        "{}\n",
        json!({"id":"quotaribbon","method":method,"params":params})
    );
    run::write_before(&conn, line.as_bytes(), deadline)?;
    let mut answer = Vec::new();
    let mut chunk = [0; 8192];
    while answer.len() < 256 << 10 {
        run::ready(&mut [PollFd::new(&conn, PollFlags::IN)], deadline)?;
        let n = match (&conn).read(&mut chunk) {
            Err(e) if run::retry(&e) => continue,
            result => result?,
        };
        let end = chunk[..n].iter().position(|&b| b == b'\n');
        answer.extend_from_slice(&chunk[..end.unwrap_or(n)]);
        if n == 0 || end.is_some() {
            break;
        }
    }
    if answer.len() >= 256 << 10 {
        return Err(invalid("Herdr response too large"));
    }
    let mut reply: Value =
        serde_json::from_slice(&answer).map_err(|_| invalid("invalid Herdr response"))?;
    if reply["id"] != "quotaribbon" || reply.get("error").is_some() {
        return Err(invalid("Herdr request failed"));
    }
    reply
        .get_mut("result")
        .map(Value::take)
        .ok_or_else(|| invalid("missing Herdr result"))
}

#[derive(Debug, PartialEq, Eq)]
pub struct RegistryEntry {
    pub enabled: Option<bool>,
    pub plugin_root: Option<PathBuf>,
}

pub fn registry(launcher_config: &Path) -> io::Result<Option<RegistryEntry>> {
    // Herdr's plugin paths use the registry root even with a custom config file.
    let path = setup::config_path(None, Some(launcher_config))?.with_file_name("plugins.json");
    registry_entry(&path)
}

fn registry_entry(path: &Path) -> io::Result<Option<RegistryEntry>> {
    // Herdr supports symlinked registries.
    let path = match path.canonicalize() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let bytes = state::read(&path, 1 << 20)?;
    let entries: Vec<Value> = serde_json::from_slice(&bytes)?;
    Ok(entries
        .iter()
        .find(|p| p["plugin_id"] == crate::PLUGIN_ID)
        .map(|entry| RegistryEntry {
            enabled: entry["enabled"].as_bool(),
            plugin_root: entry["plugin_root"]
                .as_str()
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
        }))
}

pub fn integrations(path: &Path) -> io::Result<[bool; 3]> {
    let result = request(path, "integration.list", json!({}))?;
    let entries = result["integrations"]
        .as_array()
        .ok_or_else(|| invalid("missing integrations"))?;
    Ok(["claude", "codex", "antigravity_cli"].map(|target| {
        entries.iter().any(|e| {
            e["target"] == target && matches!(e["state"].as_str(), Some("current" | "outdated"))
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reads_only_the_matching_plugin_from_a_bounded_registry() {
        let dir = crate::TestDir::new();
        let path = dir.0.join("plugins.json");
        assert_eq!(registry_entry(&path).unwrap(), None);
        for (id, enabled, root, expected_root) in [
            (crate::PLUGIN_ID, true, "/plugin", Some("/plugin")),
            (crate::PLUGIN_ID, false, "relative", None),
            ("other", false, "/other", None),
        ] {
            let bytes =
                json!([{ "plugin_id": id, "enabled": enabled, "plugin_root": root }]).to_string();
            fs::write(&path, bytes).unwrap();
            assert_eq!(
                registry_entry(&path).unwrap(),
                (id == crate::PLUGIN_ID).then(|| RegistryEntry {
                    enabled: Some(enabled),
                    plugin_root: expected_root.map(PathBuf::from),
                })
            );
        }
        assert!(registry_entry(&path.join("plugins.json")).is_err());
        let link = dir.0.join("registry-link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let mut bytes = json!([{ "plugin_id": crate::PLUGIN_ID, "enabled": false }])
            .to_string()
            .into_bytes();
        fs::write(&path, &bytes).unwrap();
        assert_eq!(registry_entry(&link).unwrap().unwrap().enabled, Some(false));
        bytes.resize((1 << 20) + 1, b' ');
        fs::write(&path, bytes).unwrap();
        assert!(registry_entry(&path).is_err());
        fs::write(&path, b"{").unwrap();
        assert!(registry_entry(&path).is_err());
    }
}
