use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::i18n;

const INSTANCE_ID_ENV: &str = "PAPERCLIP_INSTANCE_ID";
const DEFAULT_INSTANCE: &str = "default";
/// The embedded PostgreSQL lets go of its files a moment after it was ended.
const REMOVE_ATTEMPTS: u32 = 10;
const REMOVE_RETRY: Duration = Duration::from_millis(500);

/// The two files the server reads its configuration from; both are optional.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ConfigFile {
    Config,
    Env,
}

impl ConfigFile {
    const ALL: [Self; 2] = [Self::Config, Self::Env];

    fn name(self) -> &'static str {
        match self {
            Self::Config => "config.json",
            Self::Env => ".env",
        }
    }
}

/// Marks an instance whose Streamlined UI the app turned off; it lives and goes with the instance's database.
const STREAMLINED_UI_OFF: &str = ".paperclipdesk-streamlined-ui-off";

/// Turns Paperclip's experimental Streamlined UI off the first time the app runs this instance's server, which then
/// leaves it to the user. A server in authenticated mode refuses the request, and the next start tries again.
pub fn turn_streamlined_ui_off_once(instance: &Path, origin: &str) {
    let marker = instance.join(STREAMLINED_UI_OFF);
    if marker.exists() {
        return;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(10))).build().into();
    match agent.patch(format!("{origin}/api/instance/settings/experimental")).send_json(serde_json::json!({ "enableStreamlinedUi": false })) {
        Ok(_) => {
            if let Err(e) = std::fs::write(&marker, "") {
                tracing::warn!("writing {}: {e}", marker.display());
            }
        }
        Err(e) => tracing::warn!("turning Streamlined UI off: {e}"),
    }
}

/// Where the local server keeps its database, companies, secrets and configuration.
pub fn instance_dir(paperclip_home: &Path) -> PathBuf {
    let id = std::env::var(INSTANCE_ID_ENV).ok().filter(|id| !id.trim().is_empty()).unwrap_or_else(|| DEFAULT_INSTANCE.into());
    paperclip_home.join("instances").join(id)
}

pub fn config_path(instance: &Path, file: ConfigFile) -> PathBuf {
    instance.join(file.name())
}

/// A file that does not exist yet reads as empty.
pub fn read_config(instance: &Path, file: ConfigFile) -> String {
    std::fs::read_to_string(config_path(instance, file)).unwrap_or_default()
}

/// Empty content removes the file, so the server falls back to its defaults.
pub fn write_config(instance: &Path, file: ConfigFile, content: &str) -> Result<(), String> {
    let path = config_path(instance, file);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    if content.trim().is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
            _ => Ok(()),
        };
    }
    if file == ConfigFile::Config {
        serde_json::from_str::<serde_json::Value>(content).map_err(|e| i18n::f("config.json ist kein gültiges JSON: {}", &[&e]))?;
    }
    std::fs::create_dir_all(instance).map_err(failed)?;
    std::fs::write(&path, content).map_err(failed)
}

/// Signs the tokens the server's agents work with. Paperclip's own onboarding, which the app skips, writes it to the same file.
const AGENT_SECRET: &str = "PAPERCLIP_AGENT_JWT_SECRET";

/// Without the secret agents run without `PAPERCLIP_API_KEY` and cannot finish their tasks. The rest of `.env` stays as it is.
pub fn ensure_agent_secret(instance: &Path) -> std::io::Result<()> {
    let path = config_path(instance, ConfigFile::Env);
    let content = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        read => read?,
    };
    let is_set = |line: &str| {
        let line = line.trim_start();
        line.strip_prefix("export ").unwrap_or(line).split_once('=').is_some_and(|(name, value)| name.trim() == AGENT_SECRET && !value.trim().trim_matches(['"', '\'']).is_empty())
    };
    if content.lines().any(is_set) {
        return Ok(());
    }
    std::fs::create_dir_all(instance)?;
    let separator = if content.is_empty() || content.ends_with('\n') { "" } else { "\n" };
    let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(format!("{separator}{AGENT_SECRET}={secret}\n").as_bytes())
}

/// Empties the instance. `backup` moves the old data aside under the returned path instead of deleting it;
/// `keep_config` carries config.json and .env over.
pub fn reset(instance: &Path, keep_config: bool, backup: bool, stamp: &str) -> Result<Option<PathBuf>, String> {
    if !instance.exists() {
        return Ok(None);
    }
    let failed = |e: std::io::Error| i18n::f("Die Server-Daten ließen sich nicht zurücksetzen: {}", &[&e]);
    let kept: Vec<(ConfigFile, String)> = ConfigFile::ALL.into_iter().filter(|_| keep_config).map(|file| (file, read_config(instance, file))).collect();

    let moved = backup.then(|| backup_path(instance, stamp));
    retry(|| match &moved {
        Some(target) => std::fs::rename(instance, target),
        None => std::fs::remove_dir_all(instance),
    })
    .map_err(failed)?;

    for (file, content) in kept {
        write_config(instance, file, &content)?;
    }
    Ok(moved)
}

/// Copies the instance next to itself, e.g. before a newer server migrates its database; `None` when there is nothing to copy.
pub fn backup(instance: &Path, stamp: &str) -> Result<Option<PathBuf>, String> {
    if !instance.exists() {
        return Ok(None);
    }
    let target = backup_path(instance, stamp);
    copy_dir(instance, &target).map_err(|e| i18n::f("Die Server-Daten ließen sich nicht sichern: {}", &[&e]))?;
    Ok(Some(target))
}

fn backup_path(instance: &Path, stamp: &str) -> PathBuf {
    let name = instance.file_name().unwrap_or_default().to_string_lossy();
    instance.with_file_name(format!("{name}.backup-{stamp}"))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        // A linked folder is a skill's, which Paperclip links again with the next run.
        if kind.is_symlink() && !entry.path().is_file() {
            continue;
        }
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn retry(action: impl Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut attempt = 1;
    loop {
        match action() {
            Err(_) if attempt < REMOVE_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(REMOVE_RETRY);
            }
            done => return done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_instance() -> PathBuf {
        let instance = std::env::temp_dir().join(format!("paperclip-instance-{}", uuid::Uuid::new_v4())).join("default");
        std::fs::create_dir_all(instance.join("db")).unwrap();
        std::fs::write(instance.join("db").join("PG_VERSION"), "17").unwrap();
        instance
    }

    #[test]
    fn config_must_be_json_and_empty_content_removes_the_file() {
        let instance = temp_instance();
        assert!(write_config(&instance, ConfigFile::Config, "{ not json").is_err());
        write_config(&instance, ConfigFile::Config, r#"{"server":{"port":3200}}"#).unwrap();
        write_config(&instance, ConfigFile::Env, "PAPERCLIP_PUBLIC_URL=http://localhost").unwrap();
        assert_eq!(read_config(&instance, ConfigFile::Env), "PAPERCLIP_PUBLIC_URL=http://localhost");

        write_config(&instance, ConfigFile::Config, "  ").unwrap();
        assert!(!config_path(&instance, ConfigFile::Config).exists());
        assert_eq!(read_config(&instance, ConfigFile::Config), "");
        std::fs::remove_dir_all(instance.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_agent_secret_is_added_once_and_leaves_the_rest_of_the_file() {
        let instance = temp_instance();
        ensure_agent_secret(&instance).unwrap();
        let created = read_config(&instance, ConfigFile::Env);
        assert_eq!(created.trim_end().strip_prefix("PAPERCLIP_AGENT_JWT_SECRET=").map(str::len), Some(64));
        ensure_agent_secret(&instance).unwrap();
        assert_eq!(read_config(&instance, ConfigFile::Env), created);

        for own in ["PAPERCLIP_AGENT_JWT_SECRET=mine", "export PAPERCLIP_AGENT_JWT_SECRET = \"mine\"\r\nA=1\r\n"] {
            write_config(&instance, ConfigFile::Env, own).unwrap();
            ensure_agent_secret(&instance).unwrap();
            assert_eq!(read_config(&instance, ConfigFile::Env), own);
        }

        for other in ["A=1", "# PAPERCLIP_AGENT_JWT_SECRET=old\nPAPERCLIP_AGENT_JWT_SECRET=\n"] {
            write_config(&instance, ConfigFile::Env, other).unwrap();
            ensure_agent_secret(&instance).unwrap();
            let content = read_config(&instance, ConfigFile::Env);
            let added = content.strip_prefix(other).unwrap().trim_start();
            assert_eq!(added.trim_end().strip_prefix("PAPERCLIP_AGENT_JWT_SECRET=").map(str::len), Some(64));
        }

        std::fs::write(config_path(&instance, ConfigFile::Env), [0xff, 0xfe, b'A']).unwrap();
        assert!(ensure_agent_secret(&instance).is_err());
        std::fs::remove_dir_all(instance.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_reset_keeps_the_configuration_and_moves_the_data_aside() {
        let instance = temp_instance();
        write_config(&instance, ConfigFile::Config, "{}").unwrap();

        let backup = reset(&instance, true, true, "20261011-120000").unwrap().unwrap();
        assert!(backup.join("db").join("PG_VERSION").is_file());
        assert!(!instance.join("db").exists());
        assert_eq!(read_config(&instance, ConfigFile::Config), "{}");

        assert_eq!(reset(&instance, false, false, "x").unwrap(), None);
        assert!(!instance.exists());
        assert_eq!(reset(&instance, false, false, "x").unwrap(), None);
        std::fs::remove_dir_all(instance.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_backup_copies_the_data_and_leaves_it_in_place() {
        let instance = temp_instance();
        let backup = backup(&instance, "20261026-120000").unwrap().unwrap();
        assert!(backup.join("db").join("PG_VERSION").is_file());
        assert!(instance.join("db").join("PG_VERSION").is_file());
        std::fs::remove_dir_all(instance.parent().unwrap()).unwrap();
        assert_eq!(super::backup(&instance, "x").unwrap(), None);
    }

    #[test]
    fn a_backup_leaves_linked_folders_out() {
        let instance = temp_instance();
        let skill = instance.with_file_name("skill");
        let link = |name: &str| {
            std::fs::create_dir_all(&skill).unwrap();
            assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&instance.join(name), &skill]).output().unwrap().status.success());
        };
        link("broken");
        std::fs::remove_dir(&skill).unwrap();
        assert!(super::backup(&instance, "1").unwrap().is_some());
        std::fs::remove_dir(instance.join("broken")).unwrap();

        link("linked");
        std::fs::write(skill.join("SKILL.md"), "").unwrap();
        let backup = super::backup(&instance, "2").unwrap().unwrap();
        assert!(backup.join("db").join("PG_VERSION").is_file());
        assert!(!backup.join("linked").exists());
        std::fs::remove_dir_all(instance.parent().unwrap()).unwrap();
    }
}
