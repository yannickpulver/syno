//! Connection settings: `~/.config/syno/config.json`, password in the macOS keychain.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use security_framework::passwords::{get_generic_password, set_generic_password};
use serde::{Deserialize, Serialize};

const KEYCHAIN_SERVICE: &str = "syno";

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub https: bool,
    pub user: String,
    /// Searched when `find` gets no `--in`.
    #[serde(default)]
    pub folders: Vec<String>,
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let path = path();
        let text = std::fs::read_to_string(&path).map_err(|_| "not set up yet: run `syno setup`".to_string())?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn save(&self) -> Result<(), String> {
        let path = path();
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(self).unwrap();
        std::fs::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn password(&self) -> Result<String, String> {
        let bytes = get_generic_password(KEYCHAIN_SERVICE, &self.account())
            .map_err(|_| "no password in the keychain: run `syno setup`".to_string())?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    }

    pub fn set_password(&self, password: &str) -> Result<(), String> {
        set_generic_password(KEYCHAIN_SERVICE, &self.account(), password.as_bytes())
            .map_err(|e| format!("keychain: {e}"))
    }

    fn account(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("syno").join("config.json")
}

/// Ask for everything, prefilled with the current settings.
/// Returns the config and the new password (`None` = keep the stored one).
pub fn ask(current: Option<&Config>) -> Result<(Config, Option<String>), String> {
    let host = ask_line("NAS address (IP or hostname)", current.map(|c| c.host.clone()))?;
    let port = ask_line("Port", Some(current.map_or(5001, |c| c.port).to_string()))?
        .parse()
        .map_err(|_| "port must be a number")?;
    let https = ask_line("HTTPS (y/n)", Some(if current.is_none_or(|c| c.https) { "y" } else { "n" }.into()))?
        .starts_with(['y', 'Y']);
    let user = ask_line("User", current.map(|c| c.user.clone()))?;
    let config = Config {
        host,
        port,
        https,
        user,
        folders: current.map(|c| c.folders.clone()).unwrap_or_default(),
    };

    // The stored password belongs to user@host; it can only be kept if those stay.
    let can_keep = current.is_some_and(|c| c.account() == config.account()) && config.password().is_ok();
    let label = if can_keep { "Password (empty = keep)" } else { "Password" };
    let password = ask_password(label)?;
    let password = match (password.is_empty(), can_keep) {
        (true, true) => None,
        (true, false) => return Err("a password is required".into()),
        (false, _) => Some(password),
    };
    Ok((config, password))
}

/// Default search folders, comma-separated. Empty = none.
pub fn ask_folders(current: &[String], shares: &[String]) -> Result<Vec<String>, String> {
    if !shares.is_empty() {
        println!("Shared folders: {}", shares.join(", "));
    }
    println!("Default folders for `find` (comma-separated, e.g. /photo/2026). Without any, `find` needs --in or --all.");
    let default = (!current.is_empty()).then(|| current.join(", "));
    let answer = ask_line("Folders", default.or(Some(String::new())))?;
    Ok(answer
        .split(',')
        .map(|f| f.trim().trim_end_matches('/').to_string())
        .filter(|f| !f.is_empty())
        .map(|f| if f.starts_with('/') { f } else { format!("/{f}") })
        .collect())
}

pub fn confirm(question: &str) -> Result<bool, String> {
    Ok(ask_line(&format!("{question} (y/n)"), Some("n".into()))?.starts_with(['y', 'Y']))
}

fn ask_line(label: &str, default: Option<String>) -> Result<String, String> {
    match default.as_deref() {
        Some(d) if !d.is_empty() => print!("{label} [{d}]: "),
        _ => print!("{label}: "),
    }
    std::io::stdout().flush().ok();
    let answer = read_line()?;
    match (answer.is_empty(), default) {
        (true, Some(d)) => Ok(d),
        (true, None) => Err(format!("{label} is required")),
        (false, _) => Ok(answer),
    }
}

/// Hidden input on a terminal; a plain line when piped (scripted setup).
fn ask_password(label: &str) -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{label}: ")).map_err(|e| e.to_string())
    } else {
        print!("{label}: ");
        std::io::stdout().flush().ok();
        read_line()
    }
}

fn read_line() -> Result<String, String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}
