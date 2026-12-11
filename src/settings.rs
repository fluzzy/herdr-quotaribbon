use std::path::{Path, PathBuf};
use std::{fs, io};

use rustix::fs::{Mode as FileMode, OFlags, fchmod};
use serde::{Deserialize, Serialize};

use crate::state;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
    Agy,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Agy];

    pub fn id(self) -> &'static str {
        ["claude", "codex", "agy"][self as usize]
    }

    pub fn name(self) -> &'static str {
        ["Claude", "Codex", "Agy"][self as usize]
    }

    pub fn profile_var(self) -> Option<&'static str> {
        [Some("CLAUDE_CONFIG_DIR"), Some("CODEX_HOME"), None][self as usize]
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_dir: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Providers {
    claude: Service,
    codex: Service,
    #[serde(default)]
    agy: Service,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Used,
    Remaining,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Full,
    Compact,
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Display {
    pub mode: Mode,
    pub format: Format,
    pub show_reset: bool,
    pub window_labels: bool,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            mode: Mode::Used,
            format: Format::Full,
            show_reset: true,
            window_labels: true,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Refresh {
    interval_seconds: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    stale_after_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hide_values_after_seconds: Option<u32>,
}

impl Default for Refresh {
    fn default() -> Self {
        Self {
            interval_seconds: 120,
            stale_after_seconds: None,
            hide_values_after_seconds: None,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    schema_version: u32,
    providers: Providers,
    #[serde(default)]
    pub display: Display,
    #[serde(default)]
    refresh: Refresh,
}

impl Default for Settings {
    fn default() -> Self {
        let on = Service {
            enabled: true,
            ..Service::default()
        };
        Self {
            schema_version: 1,
            providers: Providers {
                claude: on.clone(),
                codex: on,
                agy: Service::default(),
            },
            display: Display::default(),
            refresh: Refresh::default(),
        }
    }
}

impl Settings {
    pub fn service(&self, p: Provider) -> &Service {
        [
            &self.providers.claude,
            &self.providers.codex,
            &self.providers.agy,
        ][p as usize]
    }

    pub fn service_mut(&mut self, p: Provider) -> &mut Service {
        [
            &mut self.providers.claude,
            &mut self.providers.codex,
            &mut self.providers.agy,
        ][p as usize]
    }

    pub fn interval(&self) -> u32 {
        self.refresh.interval_seconds
    }

    pub fn set_interval(&mut self, seconds: u32) {
        self.refresh.interval_seconds = seconds;
        if !self.valid_refresh() {
            self.refresh.stale_after_seconds = None;
            self.refresh.hide_values_after_seconds = None;
        }
    }

    pub fn ages(&self) -> (u32, u32) {
        let interval = self.interval();
        let defaults = (
            300.max(interval.saturating_mul(2)),
            900.max(interval.saturating_mul(3)),
        );
        let (stale, hide) = (
            self.refresh.stale_after_seconds,
            self.refresh.hide_values_after_seconds,
        );
        if (stale, hide) == (Some(300), Some(900)) {
            return defaults;
        }
        let stale = stale.unwrap_or(defaults.0);
        let fallback = if defaults.1 > stale {
            defaults.1
        } else {
            stale.saturating_add(interval).min(3600)
        };
        (stale, hide.unwrap_or(fallback))
    }

    fn valid_refresh(&self) -> bool {
        let interval = self.interval();
        let (stale, hide) = self.ages();
        (60..=900).contains(&interval) && stale >= 2 * interval && stale < hide && hide <= 3600
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let settings: Self = serde_json::from_slice(bytes).ok()?;
        let valid_paths = Provider::ALL.into_iter().all(|p| {
            let service = settings.service(p);
            [&service.binary, &service.profile_dir]
                .into_iter()
                .flatten()
                .all(|path| path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0))
        });
        (settings.schema_version == 1
            && settings.valid_refresh()
            && valid_paths
            && settings.providers.agy.profile_dir.is_none())
        .then_some(settings)
    }

    pub fn load(dir: &Path) -> io::Result<Self> {
        match state::read(&dir.join("settings.json"), 64 << 10) {
            Ok(bytes) => Self::parse(&bytes).ok_or_else(|| state::invalid("invalid settings.json")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        state::private_dir(dir)?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        state::write(&dir.join("settings.json"), &bytes, 0o600)
    }

    pub fn restore(dir: &Path) -> io::Result<()> {
        state::private_dir(dir)?;
        let path = dir.join("settings.json");
        let backup = state::unique(dir, "settings.invalid", ".json");
        fchmod(
            state::regular(&path, OFlags::RDONLY)?,
            FileMode::RUSR | FileMode::WUSR,
        )?;
        fs::rename(&path, &backup)?;
        if let Err(error) = Self::default().save(dir) {
            let _ = fs::rename(backup, path);
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_legacy_settings_with_default_ages() {
        let old = br#"{
          "schema_version": 1,
          "providers": {"claude":{"enabled":false,"profile_dir":"/old"}, "codex":{"enabled":true}},
          "refresh":{"interval_seconds":600,"stale_after_seconds":300,"hide_values_after_seconds":900}
        }"#;
        let settings = Settings::parse(old).unwrap();
        assert!(!settings.service(Provider::Claude).enabled);
        assert!(!settings.service(Provider::Agy).enabled);
        assert_eq!(settings.ages(), (1200, 1800));
        assert_eq!(settings.display.format, Format::Full);
        let changed = String::from_utf8_lossy(old).replace("/old", "relative");
        assert!(Settings::parse(changed.as_bytes()).is_none());
        let changed = String::from_utf8_lossy(old).replace("600", "901");
        assert!(Settings::parse(changed.as_bytes()).is_none());
    }

    #[test]
    fn reset_backs_up_invalid_bytes_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::TestDir::new();
        let path = dir.0.join("settings.json");
        let bytes = vec![b'x'; (64 << 10) + 1];
        fs::write(&path, &bytes).unwrap();
        assert!(Settings::load(&dir.0).is_err());
        Settings::restore(&dir.0).unwrap();
        assert_eq!(Settings::load(&dir.0).unwrap().interval(), 120);
        let backup = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b"settings.invalid")
            })
            .unwrap();
        assert_eq!(fs::read(&backup).unwrap(), bytes);
        for path in [path, backup] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
