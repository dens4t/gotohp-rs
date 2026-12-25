use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Args, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    #[arg(long)]
    pub account: Option<String>,
    #[arg(long, default_value = "")]
    pub proxy: String,
    #[arg(long)]
    pub saver: bool,
    #[arg(long, help = "Count uploads against account storage")]
    pub use_quota: bool,
    #[arg(short, long)]
    pub recursive: bool,
    #[arg(short, long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..=32))]
    #[serde(rename = "upload_threads")]
    pub threads: u16,
    #[arg(short, long)]
    #[serde(rename = "force_upload")]
    pub force: bool,
    #[arg(short, long)]
    #[serde(rename = "delete_from_host")]
    pub delete: bool,
    #[arg(long)]
    #[serde(rename = "disable_unsupported_files_filter")]
    pub disable_filter: bool,
    #[arg(long)]
    #[serde(rename = "set_date_from_filename")]
    pub date_from_filename: bool,
    #[arg(short, long, default_value = "")]
    #[serde(rename = "exclude_pattern")]
    pub exclude: String,
    #[arg(
        short,
        long,
        default_value = "",
        help = "Album name, existing album key, or AUTO for folder names"
    )]
    pub album: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            account: None,
            proxy: String::new(),
            saver: false,
            use_quota: false,
            recursive: false,
            threads: 3,
            force: false,
            delete: false,
            disable_filter: false,
            date_from_filename: false,
            exclude: String::new(),
            album: String::new(),
        }
    }
}

impl Options {
    pub fn validate(&self) -> Result<()> {
        ensure!((1..=32).contains(&self.threads), "Set 1–32 upload workers");
        ensure!(
            self.proxy.len() <= 4096 && self.album.len() <= 1024 && self.exclude.len() <= 1024,
            "An upload setting is too long"
        );
        Ok(())
    }
}

pub fn recommend_threads(upload_mbps: f64) -> Result<u16> {
    ensure!(
        upload_mbps.is_finite() && upload_mbps > 0.0,
        "Enter a positive upload speed in Mbps"
    );
    Ok(match upload_mbps {
        speed if speed < 5.0 => 1,
        speed if speed < 20.0 => 2,
        speed if speed < 50.0 => 3,
        speed if speed < 100.0 => 4,
        speed if speed < 250.0 => 6,
        _ => 8,
    })
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Account {
    credentials: Option<Vec<String>>,
    selected: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    account: Account,
    preferences: BTreeMap<String, Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Serialize)]
pub struct AccountSummary {
    pub email: String,
    pub token_binding: bool,
}

pub fn fields(raw: &str) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(raw.trim().as_bytes())
        .into_owned()
        .collect()
}

pub fn token_binding(params: &BTreeMap<String, String>) -> bool {
    [
        "token_binding_alias",
        "assertion_jwt",
        "check_tb_upgrade_eligible",
    ]
    .iter()
    .any(|key| params.get(*key).is_some_and(|value| !value.is_empty()))
}

pub fn path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let file = "gotohp.config";
    let executable = std::env::current_exe()?;
    let next_to_exe = executable.with_file_name(file);
    if next_to_exe.is_file() {
        return Ok(next_to_exe);
    }
    let local = std::env::current_dir()?.join(file);
    if local.is_file() {
        return Ok(local);
    }
    let root = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    };
    Ok(root
        .context("Cannot find the config directory; pass --config")?
        .join("gotohp")
        .join(file))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).with_context(|| format!("Read {}", path.display())),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        let mut values: BTreeMap<String, Value> = serde_yaml::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid YAML in {}", path.display()))?;
        if !values.contains_key("account") && !values.contains_key("preferences") {
            let account: BTreeMap<_, _> = ["credentials", "selected"]
                .into_iter()
                .filter_map(|key| values.remove(key).map(|value| (key, value)))
                .collect();
            let preferences = serde_yaml::to_value(&values)?;
            values.clear();
            values.insert("account".into(), serde_yaml::to_value(account)?);
            values.insert("preferences".into(), preferences);
        }
        serde_yaml::from_value(serde_yaml::to_value(values)?)
            .map_err(|_| anyhow::anyhow!("Invalid account or preferences in {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_yaml::to_writer(&mut file, self)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    pub fn preferences(&self) -> Result<Options> {
        let mut options: Options = serde_yaml::from_value(serde_yaml::to_value(&self.preferences)?)
            .map_err(|_| anyhow::anyhow!("Invalid upload preferences"))?;
        options.threads = options.threads.clamp(1, 32);
        options.account = None;
        Ok(options)
    }

    pub fn set_preferences(&mut self, options: &Options) -> Result<()> {
        options.validate()?;
        let mut values: BTreeMap<String, Value> =
            serde_yaml::from_value(serde_yaml::to_value(options)?)?;
        values.remove("account");
        self.preferences.extend(values);
        Ok(())
    }

    pub fn selected(&self) -> &str {
        &self.account.selected
    }

    pub fn accounts(&self) -> Vec<AccountSummary> {
        self.credentials()
            .iter()
            .filter_map(|raw| {
                let params = fields(raw);
                let email = params.get("Email")?.clone();
                (!email.is_empty()).then(|| AccountSummary {
                    email,
                    token_binding: token_binding(&params),
                })
            })
            .collect()
    }

    fn credentials(&self) -> &[String] {
        self.account.credentials.as_deref().unwrap_or_default()
    }

    pub fn credential(&self, email: Option<&str>) -> Result<String> {
        let email = email.unwrap_or(self.selected());
        ensure!(!email.is_empty(), "Select a Google Photos account first");
        self.credentials()
            .iter()
            .rev()
            .find(|raw| email_matches(raw, email))
            .cloned()
            .with_context(|| format!("No credentials for {email}"))
    }

    pub fn add(&mut self, raw: String) -> Result<String> {
        let params = fields(&raw);
        for key in [
            "androidId",
            "app",
            "client_sig",
            "Email",
            "Token",
            "lang",
            "service",
        ] {
            ensure!(
                params.get(key).is_some_and(|value| !value.is_empty()),
                "Credential is missing {key}"
            );
        }
        let email = params["Email"].clone();
        ensure!(
            email
                .split_once('@')
                .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
                && !email.chars().any(char::is_whitespace),
            "Credential has an invalid email"
        );
        let credentials = self.account.credentials.get_or_insert_with(Vec::new);
        credentials.retain(|raw| !email_matches(raw, &email));
        credentials.push(raw);
        self.account.selected.clone_from(&email);
        Ok(email)
    }

    pub fn select(&mut self, query: &str) -> Result<String> {
        ensure!(!query.trim().is_empty(), "Enter an account email");
        let accounts = self.accounts();
        let exact = accounts
            .iter()
            .find(|account| account.email.eq_ignore_ascii_case(query));
        let email = if let Some(account) = exact {
            account.email.clone()
        } else {
            let needle = query.to_lowercase();
            let mut matches = accounts
                .into_iter()
                .filter(|account| account.email.to_lowercase().contains(&needle));
            let first = matches.next().context("No matching account")?;
            ensure!(
                matches.next().is_none(),
                "Multiple accounts match; enter the full email"
            );
            first.email
        };
        self.account.selected.clone_from(&email);
        Ok(email)
    }

    pub fn remove(&mut self, email: &str) -> Result<()> {
        let credentials = self.account.credentials.get_or_insert_with(Vec::new);
        let before = credentials.len();
        credentials.retain(|raw| !email_matches(raw, email));
        if before == credentials.len() {
            bail!("No matching account");
        }
        if self.account.selected.eq_ignore_ascii_case(email) {
            self.account.selected.clear();
        }
        Ok(())
    }
}

fn email_matches(raw: &str, email: &str) -> bool {
    fields(raw)
        .get("Email")
        .is_some_and(|stored| stored.eq_ignore_ascii_case(email))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_recommendation_uses_upload_speed_tiers() {
        for (mbps, workers) in [
            (0.1, 1),
            (5.0, 2),
            (20.0, 3),
            (50.0, 4),
            (100.0, 6),
            (250.0, 8),
        ] {
            assert_eq!(recommend_threads(mbps).unwrap(), workers);
        }
        for invalid in [0.0, -5.0, f64::INFINITY, f64::NAN] {
            assert!(recommend_threads(invalid).is_err());
        }
    }

    #[test]
    fn updates_legacy_config_without_losing_other_preferences() {
        let temporary = tempfile::tempdir().unwrap();
        let path = &temporary.path().join("gotohp.config");
        fs::write(path, "credentials:\n- Email=a%40example.org&Token=demo\nselected: a@example.org\nupload_threads: 7\npair_live_photos: true\n").unwrap();
        let mut config = Config::load(path).unwrap();
        assert_eq!(config.selected(), "a@example.org");
        assert_eq!(config.preferences().unwrap().threads, 7);
        let options = Options {
            threads: 5,
            ..Options::default()
        };
        config.set_preferences(&options).unwrap();
        config.save(path).unwrap();
        let saved = Config::load(path).unwrap();
        assert_eq!(saved.preferences().unwrap().threads, 5);
        assert_eq!(
            saved.credential(None).unwrap(),
            "Email=a%40example.org&Token=demo"
        );
        assert_eq!(saved.preferences["pair_live_photos"], Value::Bool(true));
    }
}
