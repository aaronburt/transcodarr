use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

const CONFIG_FILE: &str = "transcodarr.toml";

pub struct ConfigLocation {
    pub path: PathBuf,
    in_home: bool,
}

impl ConfigLocation {
    pub fn resolve(explicit: Option<PathBuf>) -> crate::Result<Self> {
        if let Some(path) = explicit {
            return Ok(Self { path, in_home: false });
        }
        let local = PathBuf::from(CONFIG_FILE);
        if config_exists(&local)? {
            return Ok(Self { path: local, in_home: false });
        }
        let home = std::env::home_dir()
            .filter(|path| path.is_absolute())
            .ok_or("can't find your home directory, use --config FILE")?;
        Ok(Self { path: home.join(".transcodarr").join(CONFIG_FILE), in_home: true })
    }

    pub fn initialize(&self, template: Option<&Path>, run: bool) -> crate::Result<()> {
        if config_exists(&self.path)? {
            return Ok(());
        }
        if let Some(template) = template {
            let config = fs::read(template)
                .map_err(|e| format!("can't read default config {}: {e}", template.display()))?;
            if self.in_home {
                fs::create_dir_all(self.path.parent().unwrap())?;
            }
            self.write_once(&config)?;
        } else if self.in_home && run {
            self.initialize_home()?;
        }
        Ok(())
    }

    fn initialize_home(&self) -> crate::Result<()> {
        if !io::stdin().is_terminal() {
            return Err(format!(
                "no config at {}; run transcodarr run in a terminal to set up, or supply --config FILE or --default-config FILE",
                self.path.display()
            )
            .into());
        }
        let dir = self.path.parent().unwrap();
        let (input, output, profile) = ask_setup(dir, &mut io::stdin().lock(), &mut io::stderr().lock())?;
        if input == output {
            return Err("choose different input and output directories".into());
        }
        if input.starts_with(&self.path) || output.starts_with(&self.path) {
            return Err(format!("choose media directories outside {}", self.path.display()).into());
        }
        let quote = |path: &Path| -> crate::Result<String> {
            let path = path.to_str().ok_or("the media paths must be valid Unicode")?;
            Ok(serde_json::to_string(path)?.replace('\u{7f}', "\\u007f"))
        };
        let config = format!(
            r#"input = {}
output = {}
profile = "{profile}"
delete_source = false

[profiles.h264]
ext = "mp4"
args = ["-map", "0:V", "-map", "0:a?", "-c:v", "libx264", "-crf", "21", "-c:a", "aac", "-b:a", "160k"]

[profiles.hevc]
ext = "mkv"
args = ["-map", "0:V", "-map", "0:a?", "-map", "0:s?", "-map", "0:t?", "-c:v", "libx265", "-crf", "24", "-c:a", "copy", "-c:s", "copy", "-c:t", "copy"]
skip_codecs = ["hevc", "av1"]
"#,
            quote(&input)?,
            quote(&output)?
        );
        if config_exists(&self.path)? {
            return Ok(());
        }
        for folder in [input.as_path(), output.as_path(), dir] {
            fs::create_dir_all(folder).map_err(|e| format!("can't create {}: {e}", folder.display()))?;
        }
        if fs::canonicalize(&input)? == fs::canonicalize(&output)? {
            return Err("choose different input and output directories".into());
        }
        self.write_once(config.as_bytes())
    }

    fn write_once(&self, config: &[u8]) -> crate::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(e) => return Err(format!("can't create config {}: {e}", self.path.display()).into()),
        };
        if let Err(e) = file.write_all(config) {
            drop(file);
            let _ = fs::remove_file(&self.path);
            return Err(format!("can't write config {}: {e}", self.path.display()).into());
        }
        eprintln!("wrote {}", self.path.display());
        Ok(())
    }
}

fn ask_setup(
    dir: &Path,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> crate::Result<(PathBuf, PathBuf, String)> {
    let mut answer = |prompt: &str| -> crate::Result<String> {
        write!(output, "{prompt}: ")?;
        output.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err("setup cancelled before all answers were entered".into());
        }
        Ok(line.trim().to_owned())
    };
    let mut folder = |label: &str, child: &str| -> crate::Result<PathBuf> {
        let default = dir.join(child);
        let value = answer(&format!("{label} [{}]", default.display()))?;
        let path = Path::new(&value);
        if value.is_empty() {
            Ok(default)
        } else if let Ok(relative) = path.strip_prefix("~") {
            Ok(dir.parent().unwrap().join(relative))
        } else {
            Ok(std::path::absolute(path)?)
        }
    };
    let source = folder("Input folder", "in")?;
    let destination = folder("Output folder", "out")?;
    let mut prompt = "Default profile (h264 for MP4, hevc for MKV) [h264]";
    let profile = loop {
        let value = answer(prompt)?.to_ascii_lowercase();
        match value.as_str() {
            "" => break "h264".to_owned(),
            "h264" | "hevc" => break value,
            _ => prompt = "Choose h264 or hevc [h264]",
        }
    };
    Ok((source, destination, profile))
}

fn config_exists(path: &Path) -> crate::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("can't check config {}: {e}", path.display()).into()),
    }
}

#[derive(Deserialize)]
pub struct Config {
    pub input: PathBuf,
    pub output: PathBuf,
    pub profile: String,
    #[serde(default = "default_scan_secs")]
    pub scan_secs: u64,
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u64,
    #[serde(default = "default_extensions")]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default = "default_output_name")]
    pub output_name: String,
    #[serde(default = "default_jobs")]
    pub jobs: usize,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: PathBuf,
    #[serde(default = "default_ffprobe")]
    pub ffprobe: PathBuf,
    pub done_dir: Option<PathBuf>,
    pub failed_dir: Option<PathBuf>,
    #[serde(default)]
    pub delete_source: bool,
    pub log_file: Option<PathBuf>,
    #[serde(default)]
    pub folders: BTreeMap<String, String>,
    pub web: Option<Web>,
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Deserialize)]
pub struct Web {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub password: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Profile {
    pub ext: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_args: Vec<String>,
    #[serde(default = "default_true")]
    pub preserve_duration: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_codecs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_reencode: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_args: Vec<String>,
    #[serde(default)]
    pub ignore_errors: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_vmaf: Option<f64>,
    #[serde(default = "default_vmaf_subsample")]
    pub vmaf_subsample: u32,
}

#[derive(Clone)]
pub struct Watch {
    pub dir: PathBuf,
    pub profile: String,
    pub output: PathBuf,
    pub done: PathBuf,
    pub failed: PathBuf,
}

fn default_scan_secs() -> u64 {
    10
}

fn default_idle_secs() -> u64 {
    60
}

fn default_extensions() -> Vec<String> {
    ["mp4", "mkv", "mov", "avi", "m4v", "ts", "webm"].map(String::from).to_vec()
}

fn default_output_name() -> String {
    "{name}".into()
}

fn default_jobs() -> usize {
    1
}

fn default_ffmpeg() -> PathBuf {
    "ffmpeg".into()
}

fn default_ffprobe() -> PathBuf {
    "ffprobe".into()
}

fn default_vmaf_subsample() -> u32 {
    10
}

fn default_true() -> bool {
    true
}

fn default_host() -> String {
    "127.0.0.1".into()
}

fn default_port() -> u16 {
    8686
}

impl Profile {
    pub fn encoder(&self) -> &str {
        self.args
            .windows(2)
            .find(|w| matches!(w[0].as_str(), "-c:v" | "-codec:v" | "-vcodec"))
            .map_or("ffmpeg default", |w| w[1].as_str())
    }

    pub fn reencodes(&self, codec: Option<&str>) -> bool {
        codec.is_some_and(|codec| self.audio_reencode.iter().any(|c| c.eq_ignore_ascii_case(codec)))
    }

    pub fn track_audio_args(&self, track: usize) -> impl Iterator<Item = String> + '_ {
        self.audio_args.iter().map(move |arg| {
            if arg.len() > 1
                && arg.starts_with('-')
                && arg[1..].starts_with(|c: char| c.is_ascii_alphabetic())
            {
                format!("{arg}:a:{track}")
            } else {
                arg.clone()
            }
        })
    }
}

impl Config {
    pub fn load(path: &Path) -> crate::Result<Config> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("can't read config {}: {e}", path.display()))?;
        Config::parse(&text).map_err(|e| format!("{}: {e}", path.display()).into())
    }

    pub fn parse(text: &str) -> crate::Result<Config> {
        let cfg: Config = toml::from_str(text)?;
        if cfg.scan_secs == 0 {
            return Err("scan_secs must be at least 1".into());
        }
        cfg.profile(&cfg.profile)?;
        for profile in cfg.folders.values() {
            cfg.profile(profile)?;
        }
        if !cfg.output_name.contains("{name}") {
            return Err("output_name must contain {name}, or every file would get the same name".into());
        }
        if let Some((name, _)) =
            cfg.profiles.iter().find(|(_, p)| !p.audio_reencode.is_empty() && p.audio_args.is_empty())
        {
            return Err(format!("profile '{name}' has audio_reencode but no audio_args").into());
        }
        for (name, p) in &cfg.profiles {
            if p.min_vmaf.is_some_and(|v| !(0.0..=100.0).contains(&v)) {
                return Err(format!("profile {name}: min_vmaf must be between 0 and 100").into());
            }
            if p.vmaf_subsample == 0 {
                return Err(format!("profile {name}: vmaf_subsample must be at least 1").into());
            }
        }
        if cfg.jobs == 0 {
            return Err("jobs must be at least 1".into());
        }
        Ok(cfg)
    }

    pub fn watches(&self) -> Vec<Watch> {
        let root = std::iter::once((None, &self.profile));
        let subs = self.folders.iter().map(|(sub, p)| (Some(sub), p));
        root.chain(subs)
            .map(|(sub, profile)| {
                let dir = sub.map_or(self.input.clone(), |s| self.input.join(s));
                Watch {
                    output: sub.map_or(self.output.clone(), |s| self.output.join(s)),
                    done: self.done_dir.clone().unwrap_or_else(|| dir.join("done")),
                    failed: self.failed_dir.clone().unwrap_or_else(|| dir.join("failed")),
                    profile: profile.clone(),
                    dir,
                }
            })
            .collect()
    }

    pub fn web_addr(&self) -> Option<String> {
        self.web.as_ref().filter(|w| w.enabled).map(|w| format!("{}:{}", w.host, w.port))
    }

    pub fn profile(&self, name: &str) -> crate::Result<&Profile> {
        self.profiles.get(name).ok_or_else(|| {
            let known: Vec<_> = self.profiles.keys().map(String::as_str).collect();
            format!("no profile named '{name}' (have: {})", known.join(", ")).into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    const BASE: &str =
        "input = \"in\"\noutput = \"out\"\nprofile = \"p\"\n[profiles.p]\next = \"mkv\"\nargs = []\n";

    #[test]
    fn setup_accepts_paths_and_reprompts_for_unknown_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join(".transcodarr");
        let mut prompts = Vec::new();
        let (input, output, profile) =
            super::ask_setup(&app_dir, &mut &b"~/Videos\n\nunknown\nHEVC\n"[..], &mut prompts).unwrap();
        assert_eq!(input, dir.path().join("Videos"));
        assert_eq!(output, app_dir.join("out"));
        assert_eq!(profile, "hevc");
        assert!(String::from_utf8(prompts).unwrap().contains("Choose h264 or hevc"));
        assert!(!app_dir.exists());
    }

    #[test]
    fn setup_accepts_defaults_and_cancels_on_eof() {
        let dir = tempfile::tempdir().unwrap();
        let (input, output, profile) =
            super::ask_setup(dir.path(), &mut &b"\n\n\n"[..], &mut Vec::new()).unwrap();
        assert_eq!(input, dir.path().join("in"));
        assert_eq!(output, dir.path().join("out"));
        assert_eq!(profile, "h264");
        let err = super::ask_setup(dir.path(), &mut &b"\n\n"[..], &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("setup cancelled"));
    }

    #[test]
    fn vmaf_settings() {
        let cfg = Config::parse(BASE).unwrap();
        assert_eq!(cfg.profiles["p"].min_vmaf, None);
        assert_eq!(cfg.profiles["p"].vmaf_subsample, 10);
        let cfg = Config::parse(&format!("{BASE}min_vmaf = 93\nvmaf_subsample = 1\n")).unwrap();
        assert_eq!(cfg.profiles["p"].min_vmaf, Some(93.0));
        assert!(Config::parse(&format!("{BASE}min_vmaf = 120\n")).is_err());
        assert!(Config::parse(&format!("{BASE}vmaf_subsample = 0\n")).is_err());
    }

    #[test]
    fn audio_args_target_one_track() {
        let profile: super::Profile = toml::from_str(
            r#"ext = "mkv"
args = []
audio_reencode = ["truehd", "DTS"]
audio_args = ["-c", "libopus", "-b", "192k", "-af", "volume=-1dB"]"#,
        )
        .unwrap();
        assert!(
            profile.reencodes(Some("dts")) && !profile.reencodes(Some("aac")) && !profile.reencodes(None)
        );
        let args: Vec<_> = profile.track_audio_args(2).collect();
        assert_eq!(args, ["-c:a:2", "libopus", "-b:a:2", "192k", "-af:a:2", "volume=-1dB"]);
    }

    #[test]
    fn audio_reencode_needs_audio_args() {
        let err = super::Config::parse(
            r#"input = "in"
output = "out"
profile = "p"
[profiles.p]
ext = "mkv"
args = []
audio_reencode = ["dts"]"#,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("audio_args"));
    }
}
