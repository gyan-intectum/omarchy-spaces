//! `~/.config/omarchy-spaces/config.toml`, the global config: what Spaces
//! itself does. What Omarchy has a setting for, such as which terminal to
//! open, is Omarchy's to say (`launch.rs`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};

use crate::paths;

/// Settings that aren't ours: misspelled, or an older or newer Spaces'. Each
/// table takes its own, to warn of them; the rest of the file still counts.
type Unknown = BTreeMap<String, IgnoredAny>;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    /// What runs inside new terminals (`space shell`).
    pub terminal: Terminal,
    /// What comes back after a restart (`space restore`).
    pub restore: Restore,
    /// The sounds when an agent needs you (`sound.rs`).
    pub sounds: Sounds,
    /// What a new space opens with (`space new`).
    pub new_space: OnNew,
    /// What a new tab opens with (`space tab new`).
    pub new_tab: OnNew,
    #[serde(flatten)]
    unknown: Unknown,
}

/// `[new_space]` and `[new_tab]`: a command to run in place of the terminal
/// that a new space or tab opens with.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct OnNew {
    /// `None` opens the terminal as always. A command is run by `sh -c` in the
    /// space's folder, with `SPACE_ID`, `SPACE_DIR` and `SPACE_TAB` set, and
    /// `""` opens nothing at all, an empty space or tab.
    pub command: Option<String>,
    #[serde(flatten)]
    unknown: Unknown,
}

/// `[terminal]`: what runs inside new terminals (`space shell`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Terminal {
    /// A command your shell runs through, such as `["space", "rex", "shell"]`
    /// or `["ssh", "-t", "hal-1"]`. It gets no arguments for a plain terminal
    /// (start your shell there), and `-- <argv...>` for a command to run in
    /// that shell. Skipped by `--exec` and by restores that resume a command.
    #[serde(deserialize_with = "deserialize_wrapper")]
    pub wrapper: Option<Vec<String>>,
    #[serde(flatten)]
    unknown: Unknown,
}

fn deserialize_wrapper<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    let argv: Option<Vec<String>> = Option::deserialize(deserializer)?;
    if let Some(ref argv) = argv
        && argv.first().is_none_or(|arg| arg.trim().is_empty())
    {
        return Err(serde::de::Error::custom(
            "terminal.wrapper must be a non-empty command array (e.g. [\"space\", \"rex\", \"shell\"])",
        ));
    }
    Ok(argv)
}

/// `[restore]`: whether your spaces open again after a restart. What comes back
/// isn't configurable: everything that can.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Restore {
    /// Whether the plugin opens your last spaces again after a restart. `space
    /// restore` does either way. 0.4.0 called it `auto`.
    #[serde(alias = "auto")]
    pub enabled: bool,
    /// The programs a restart opens again in the terminals that were running
    /// them, as their command names (`nvim`), without what they were given.
    pub programs: Vec<String>,
    #[serde(flatten)]
    unknown: Unknown,
}

impl Default for Restore {
    fn default() -> Self {
        Self {
            enabled: true,
            programs: [
                "nvim",
                "vim",
                "hx",
                "lazygit",
                "lazydocker",
                "btop",
                "htop",
                "top",
                "yazi",
            ]
            .map(String::from)
            .to_vec(),
            unknown: Unknown::new(),
        }
    }
}

/// `[sounds]`: whether to play them, and files in place of the defaults.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Sounds {
    pub enabled: bool,
    /// When an agent finishes while you aren't looking.
    pub done: Option<String>,
    /// When an agent starts waiting for you.
    pub waiting: Option<String>,
    #[serde(flatten)]
    unknown: Unknown,
}

impl Config {
    /// Reads the config file, or the defaults when there is none.
    pub fn load() -> Result<Self> {
        Self::load_from(&paths::config_file())
    }

    /// Reads the config file, warning and falling back to defaults when it
    /// can't be read.
    pub fn load_or_default() -> Self {
        Self::load().unwrap_or_else(|e| {
            eprintln!("space: warning: {e:#}");
            Self::default()
        })
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let config: Self = toml::from_str(&text)
                    .with_context(|| format!("can't read {}", paths::tilde(path)))?;
                for setting in config.unknown() {
                    eprintln!(
                        "space: warning: there's no setting '{setting}', in {}",
                        paths::tilde(path)
                    );
                }
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("can't read {}", paths::tilde(path))),
        }
    }

    /// The settings that aren't ours, as `sounds.bell`.
    fn unknown(&self) -> Vec<String> {
        [
            ("", &self.unknown),
            ("terminal.", &self.terminal.unknown),
            ("restore.", &self.restore.unknown),
            ("sounds.", &self.sounds.unknown),
            ("new_space.", &self.new_space.unknown),
            ("new_tab.", &self.new_tab.unknown),
        ]
        .into_iter()
        .flat_map(|(table, unknown)| unknown.keys().map(move |key| format!("{table}{key}")))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        Config::load_from(&path)
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load_from(&dir.path().join("config.toml")).unwrap();
        let restore = config.restore;
        assert!(restore.enabled);
        assert!(!config.sounds.enabled, "no new noises unless you ask");
        assert_eq!(config.terminal.wrapper, None);
    }

    #[test]
    fn reads_terminal_wrapper() {
        let config = read("[terminal]\nwrapper = [\"space\", \"rex\", \"shell\"]\n").unwrap();
        assert_eq!(
            config.terminal.wrapper,
            Some(vec!["space".into(), "rex".into(), "shell".into()])
        );
        assert!(read("[terminal]\nwrapper = []\n").is_err());
        assert!(read("[terminal]\nwrapper = [\"\"]\n").is_err());
        assert!(read("[terminal]\nwrapper = \"space-rex\"\n").is_err());
    }

    #[test]
    fn reads_restore() {
        let config = read("[restore]\nenabled = false\n").unwrap();
        assert!(!config.restore.enabled);
        let config = read("[restore]\nauto = false\n").unwrap();
        assert!(!config.restore.enabled, "0.4.0's name still works");
        assert!(config.unknown().is_empty());
        let config = read("[restore]\nprograms = [\"lazygit\"]\n").unwrap();
        assert_eq!(config.restore.programs, ["lazygit"]);
        assert!(
            Config::default()
                .restore
                .programs
                .contains(&"nvim".to_string())
        );
    }

    #[test]
    fn reads_sounds() {
        let sounds = read("[sounds]\nenabled = true\ndone = \"~/ding.oga\"\n")
            .unwrap()
            .sounds;
        assert!(sounds.enabled);
        assert_eq!(sounds.done.as_deref(), Some("~/ding.oga"));
        assert_eq!(sounds.waiting, None);
    }

    #[test]
    fn reads_what_a_new_space_or_tab_opens_with() {
        let config = read("").unwrap();
        assert_eq!(config.new_space.command, None, "unset opens the terminal");
        assert_eq!(config.new_tab.command, None);

        let config = read(
            "[new_space]\ncommand = \"space terminal -- claude\"\n\
             [new_tab]\ncommand = \"\"\n",
        )
        .unwrap();
        assert_eq!(
            config.new_space.command.as_deref(),
            Some("space terminal -- claude")
        );
        assert_eq!(
            config.new_tab.command.as_deref(),
            Some(""),
            "empty is not unset"
        );

        let config = read("[new_tab]\ncmd = \"x\"\n").unwrap();
        assert_eq!(config.new_tab.command, None);
        assert_eq!(config.unknown(), ["new_tab.cmd"]);
        assert!(read("[new_space]\ncommand = 3\n").is_err());
    }

    #[test]
    fn unknown_settings_leave_the_others_be() {
        let config = read(
            "roots = [\"~/dev\"]\n\
             [terminal]\nfont = \"mono\"\n\
             [restore]\nenabled = false\nbrowsers = false\n\
             [sounds]\nenabled = true\nbell = { a = 1.5 }\n\
             [icons]\nsize = 2\n",
        )
        .unwrap();
        assert!(!config.restore.enabled);
        assert!(config.sounds.enabled);
        assert_eq!(
            config.unknown(),
            [
                "icons",
                "roots",
                "terminal.font",
                "restore.browsers",
                "sounds.bell",
            ]
        );

        // A value of the wrong kind is still a mistake.
        assert!(read("[sounds]\nenabled = \"no\"\n").is_err());
    }
}
