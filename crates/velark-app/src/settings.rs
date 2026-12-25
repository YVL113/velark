//! What is kept between two runs.
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use velark_voice::session::Devices;

const FILE: &str = "settings.txt";

/// Where this program keeps its files, by the custom of the system.
pub fn folder() -> PathBuf {
    let from = |name: &str| {
        env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        from("APPDATA")
    } else if cfg!(target_os = "macos") {
        from("HOME").map(|home| home.join("Library/Application Support"))
    } else {
        from("XDG_CONFIG_HOME").or_else(|| from("HOME").map(|home| home.join(".config")))
    };
    base.unwrap_or_default().join("velark")
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub name: String,
    pub devices: Devices,
    /// The invite of the last room of a friend that let us in.
    pub last: Option<String>,
    /// The name of the key for push to talk. Whether it is used is in `devices`.
    pub talk_key: Option<String>,
    /// No chimes. Asked this way round so that they are on unless turned off.
    pub quiet: bool,
}
impl Settings {
    /// Starts afresh if there is no file, and skips lines that make no sense.
    pub fn load(folder: &Path) -> Self {
        let mut settings = Self::default();
        let text = fs::read_to_string(folder.join(FILE)).unwrap_or_default();
        for (what, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let value = value.to_owned();
            match what {
                "name" => settings.name = value,
                "microphone" => settings.devices.mic = Some(value),
                "speakers" => settings.devices.speakers = Some(value),
                "last" => settings.last = Some(value),
                "raw" => settings.devices.raw = value == "yes",
                "talk" => settings.devices.push_to_talk = value == "hold",
                "key" => settings.talk_key = Some(value),
                "sounds" => settings.quiet = value == "off",
                _ => {}
            }
        }
        settings
    }

    pub fn save(&self, folder: &Path) -> io::Result<()> {
        let mut lines = vec![("name", self.name.as_str())];
        lines.extend(self.devices.mic.as_deref().map(|m| ("microphone", m)));
        lines.extend(self.devices.speakers.as_deref().map(|s| ("speakers", s)));
        lines.extend(self.last.as_deref().map(|l| ("last", l)));
        lines.push(("raw", if self.devices.raw { "yes" } else { "no" }));
        let talk = if self.devices.push_to_talk {
            "hold"
        } else {
            "always"
        };
        lines.push(("talk", talk));
        lines.extend(self.talk_key.as_deref().map(|k| ("key", k)));
        lines.push(("sounds", if self.quiet { "off" } else { "on" }));
        let text: String = lines
            .iter()
            // The name of a device could be anything.
            .map(|(what, value)| format!("{what}={}\n", value.replace(['\r', '\n'], " ")))
            .collect();
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // Whoever reads the invite can enter that room.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        // Beside it first: a crash or a full disk in the middle leaves the old ones.
        let new = folder.join(format!("{FILE}.new"));
        let mut file = options.open(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(new, folder.join(FILE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_saved_comes_back() {
        let folder = crate::engine::tests::fresh_folder("settings");
        assert_eq!(Settings::load(&folder).name, "");
        let mut settings = Settings {
            name: "ann".into(),
            ..Default::default()
        };
        settings.devices.mic = Some("USB = good\nname=eve".into());
        settings.last = Some("vlk0".into());
        settings.devices.push_to_talk = true;
        settings.talk_key = Some("Caps Lock".into());
        settings.quiet = true;
        settings.save(&folder).unwrap();
        let back = Settings::load(&folder);
        assert_eq!(back.name, "ann");
        assert_eq!(back.last.as_deref(), Some("vlk0"));
        assert_eq!(back.devices.mic.unwrap(), "USB = good name=eve");
        assert!(back.devices.speakers.is_none() && !back.devices.raw);
        assert!(back.devices.push_to_talk);
        assert_eq!(back.talk_key.as_deref(), Some("Caps Lock"));
        assert!(back.quiet);
        // From before there were chimes.
        fs::write(folder.join(FILE), "name=ann\nraw=no\n").unwrap();
        assert!(!Settings::load(&folder).quiet);
        fs::write(folder.join(FILE), b"\xff\xfe nonsense").unwrap();
        assert_eq!(Settings::load(&folder).name, "");
    }

    #[test]
    fn what_cannot_be_saved_leaves_the_old_ones() {
        let folder = crate::engine::tests::fresh_folder("settings-kept");
        let mut settings = Settings {
            name: "ann".into(),
            ..Default::default()
        };
        settings.save(&folder).unwrap();
        // As if there was no room for the new ones.
        fs::create_dir(folder.join(format!("{FILE}.new"))).unwrap();
        settings.name = "ben".into();
        assert!(settings.save(&folder).is_err());
        assert_eq!(Settings::load(&folder).name, "ann");
    }
}
