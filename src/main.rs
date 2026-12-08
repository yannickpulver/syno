//! `syno` — search files on a Synology NAS through the FileStation API.
//!
//! The NAS runs the search itself (`SYNO.FileStation.Search`), so nothing is
//! walked over SMB. `syno setup` stores the connection; the password goes to
//! the macOS keychain.

mod config;

use std::process::ExitCode;
use std::thread::sleep;
use std::time::Duration;

use clap::{Parser, Subcommand};
use config::Config;
use reqwest::blocking::Client;
use serde_json::Value;

const PAGE: u64 = 1000;

#[derive(Parser)]
#[command(version, about = "Search files on a Synology NAS")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Find files by name. Without * or ?, the pattern matches anywhere in the name.
    Find {
        /// Case-insensitive glob, e.g. "*bern*" or "DSC_0042"
        pattern: String,
        /// Folder to search in (repeatable). Default: the folders from `syno setup`
        #[arg(long = "in", value_name = "PATH")]
        folders: Vec<String>,
        /// Search every shared folder (slow on a big NAS)
        #[arg(long, conflicts_with = "folders")]
        all: bool,
        /// Only this extension, e.g. mp4
        #[arg(long)]
        ext: Option<String>,
        /// Only folders
        #[arg(long, conflicts_with = "files")]
        dirs: bool,
        /// Only files
        #[arg(long)]
        files: bool,
        /// Print one JSON object per hit
        #[arg(long)]
        json: bool,
    },
    /// List the shared folders
    Shares,
    /// Download thumbnails of NAS files into a local folder
    Thumb {
        /// NAS paths, e.g. /photo/2026/DSC_0042.JPG
        #[arg(required = true)]
        paths: Vec<String>,
        /// Local folder to write the JPGs to
        #[arg(long, short, default_value = ".")]
        out: std::path::PathBuf,
        /// small, medium or large
        #[arg(long, default_value = "medium")]
        size: String,
    },
    /// Copy files or folders to another folder on the NAS (the NAS copies, nothing passes through this machine)
    Cp(Transfer),
    /// Move files or folders to another folder on the NAS
    Mv(Transfer),
    /// Set up (or change) the NAS connection and default folders
    Setup,
}

#[derive(clap::Args)]
struct Transfer {
    /// NAS paths, then the destination folder, e.g. /photo/a.jpg /photo/b.jpg /backup/2026
    #[arg(required = true, num_args = 2.., value_name = "PATH")]
    paths: Vec<String>,
    /// Replace files that already exist at the destination
    #[arg(long, conflicts_with = "skip")]
    overwrite: bool,
    /// Keep files that already exist at the destination
    #[arg(long)]
    skip: bool,
}

struct Nas {
    http: Client,
    base: String,
    sid: String,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("syno: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    if let Cmd::Setup = cli.command {
        return setup();
    }
    let config = Config::load()?;
    let nas = Nas::login(&config, &config.password()?)?;
    let result = match cli.command {
        Cmd::Setup => unreachable!(),
        Cmd::Shares => nas.shares().map(|shares| shares.iter().for_each(|s| println!("{s}"))),
        Cmd::Thumb { paths, out, size } => nas.thumbs(&paths, &out, &size),
        Cmd::Cp(t) => nas.transfer(&t, false),
        Cmd::Mv(t) => nas.transfer(&t, true),
        Cmd::Find { pattern, folders, all, ext, dirs, files, json } => {
            let folders = if all {
                nas.shares()?
            } else if !folders.is_empty() {
                folders
            } else if !config.folders.is_empty() {
                config.folders.clone()
            } else {
                return Err("no folders: pass --in PATH or --all, or add defaults with `syno setup`".into());
            };
            eprintln!("searching {}", folders.join(", "));
            let filetype = if dirs { "dir" } else if files { "file" } else { "all" };
            nas.find(&pattern, &folders, ext.as_deref(), filetype, json)
        }
    };
    nas.logout();
    result
}

/// Ask for the connection, check the login, then ask for default folders.
fn setup() -> Result<(), String> {
    let current = Config::load().ok();
    let (mut config, new_password) = config::ask(current.as_ref())?;
    let password = match &new_password {
        Some(p) => p.clone(),
        None => config.password()?,
    };

    println!("Checking login…");
    let shares = match Nas::login(&config, &password) {
        Ok(nas) => {
            let shares = nas.shares().unwrap_or_default();
            nas.logout();
            println!("Login ok.");
            shares
        }
        Err(e) => {
            println!("Login failed: {e}");
            if !config::confirm("Save anyway?")? {
                return Err("nothing saved".into());
            }
            vec![]
        }
    };

    config.folders = config::ask_folders(&config.folders, &shares)?;
    if let Some(p) = new_password {
        config.set_password(&p)?;
    }
    config.save()?;
    println!("Saved {} (password in the keychain).", config::path().display());
    Ok(())
}

// MARK: - API

impl Nas {
    fn login(config: &Config, password: &str) -> Result<Self, String> {
        let http = Client::builder()
            // Synology boxes ship with a self-signed certificate.
            .tls_danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let scheme = if config.https { "https" } else { "http" };
        let base = format!("{scheme}://{}:{}/webapi", config.host, config.port);

        // POST, so the password stays out of access logs.
        let response: Value = http
            .post(format!("{base}/auth.cgi"))
            .form(&[
                ("api", "SYNO.API.Auth"),
                ("version", "6"),
                ("method", "login"),
                ("account", &config.user),
                ("passwd", password),
                ("session", "FileStation"),
                ("format", "sid"),
            ])
            .send()
            .and_then(|r| r.json())
            .map_err(|e| format!("cannot reach {}: {e}", config.host))?;
        let sid = response["data"]["sid"]
            .as_str()
            .ok_or_else(|| format!("login failed (Synology error {})", response["error"]["code"]))?
            .to_string();
        Ok(Self { http, base, sid })
    }

    fn logout(&self) {
        let _ = self
            .http
            .get(format!("{}/auth.cgi", self.base))
            .query(&[("api", "SYNO.API.Auth"), ("version", "6"), ("method", "logout"), ("session", "FileStation")])
            .query(&[("_sid", &self.sid)])
            .send();
    }

    /// One `entry.cgi` call; returns `data` or the Synology error.
    fn call(&self, api: &str, method: &str, params: &[(&str, String)]) -> Result<Value, String> {
        let response: Value = self
            .http
            .get(format!("{}/entry.cgi", self.base))
            .query(&[("api", api), ("version", "2"), ("method", method), ("_sid", &self.sid)])
            .query(params)
            .send()
            .and_then(|r| r.json())
            .map_err(|e| e.to_string())?;
        if std::env::var_os("SYNO_DEBUG").is_some() {
            eprintln!("{method} {params:?} -> {}", truncate(&response.to_string()));
        }
        if response["success"].as_bool() == Some(true) {
            Ok(response["data"].clone())
        } else {
            let error = &response["error"];
            let mut message = format!("{api} {method} failed ({})", reason(&error["code"]));
            if error["errors"].is_array() {
                message += &format!(": {}", file_errors(&error["errors"]));
            }
            Err(message)
        }
    }

    /// Save each file's thumbnail as `<out>/<name>.jpg` and print the local path.
    /// A file that fails is reported and skipped.
    fn thumbs(&self, paths: &[String], out: &std::path::Path, size: &str) -> Result<(), String> {
        std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
        let mut failed = 0;
        let mut used = std::collections::HashSet::new();
        for path in paths {
            let name = path.rsplit('/').next().unwrap_or(path);
            let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            // Same name from different folders gets a numbered suffix instead of overwriting.
            let file = (1..)
                .map(|n| if n == 1 { format!("{stem}.jpg") } else { format!("{stem} ({n}).jpg") })
                .find(|f| used.insert(f.clone()))
                .unwrap();
            let target = out.join(file);
            match self.thumb(path, size).and_then(|bytes| std::fs::write(&target, bytes).map_err(|e| e.to_string())) {
                Ok(()) => println!("{}", target.display()),
                Err(e) => {
                    eprintln!("{path}: {e}");
                    failed += 1;
                }
            }
        }
        if failed == 0 { Ok(()) } else { Err(format!("{failed} of {} thumbnails failed", paths.len())) }
    }

    fn thumb(&self, path: &str, size: &str) -> Result<Vec<u8>, String> {
        let response = self
            .http
            .get(format!("{}/entry.cgi", self.base))
            .query(&[
                ("api", "SYNO.FileStation.Thumb"),
                ("version", "2"),
                ("method", "get"),
                ("path", path),
                ("size", size),
                ("_sid", &self.sid),
            ])
            .send()
            .map_err(|e| e.to_string())?;
        let is_image = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("image/"));
        let bytes = response.bytes().map_err(|e| e.to_string())?;
        if is_image {
            Ok(bytes.to_vec())
        } else {
            // Errors come back as JSON instead of an image.
            Err(format!("no thumbnail ({})", truncate(&String::from_utf8_lossy(&bytes))))
        }
    }

    /// Copy (or move) on the NAS and wait until it is done, showing progress on stderr.
    /// Without --overwrite or --skip, an existing file at the destination is an error.
    fn transfer(&self, t: &Transfer, remove_src: bool) -> Result<(), String> {
        let (sources, dest) = t.paths.split_at(t.paths.len() - 1);
        let mut params = vec![
            ("path", serde_json::to_string(sources).unwrap()),
            // Quoted, so a folder name like "2026" isn't parsed as a number.
            ("dest_folder_path", serde_json::to_string(&dest[0]).unwrap()),
            ("remove_src", remove_src.to_string()),
        ];
        if t.overwrite || t.skip {
            params.push(("overwrite", t.overwrite.to_string()));
        }
        let task = self.call("SYNO.FileStation.CopyMove", "start", &params)?;
        let taskid = task["taskid"].as_str().ok_or("copy did not return a task id")?;
        let taskid = [("taskid", format!("\"{taskid}\""))];

        let verb = if remove_src { "moving" } else { "copying" };
        // Progress only on a terminal, so logs and pipes stay clean.
        let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
        loop {
            let status = self.call("SYNO.FileStation.CopyMove", "status", &taskid)?;
            if status["finished"].as_bool() == Some(true) {
                if tty {
                    eprint!("\r\x1b[K");
                }
                return if status["status"] == "FAIL" {
                    Err(format!("{verb} failed: {}", file_errors(&status["errors"])))
                } else {
                    Ok(())
                };
            }
            let progress = status["progress"].as_f64().unwrap_or(0.0);
            if tty {
                eprint!("\r{verb} {:.0}%   ", progress * 100.0);
            }
            sleep(Duration::from_millis(500));
        }
    }

    fn shares(&self) -> Result<Vec<String>, String> {
        let data = self.call("SYNO.FileStation.List", "list_share", &[("limit", "0".into())])?;
        Ok(data["shares"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["path"].as_str().map(String::from))
            .collect())
    }

    /// Start a search on the NAS and print hits as the pages arrive.
    fn find(&self, pattern: &str, folders: &[String], ext: Option<&str>, filetype: &str, json: bool) -> Result<(), String> {
        let mut params = vec![
            ("folder_path", serde_json::to_string(folders).unwrap()),
            ("recursive", "true".into()),
            ("pattern", glob(pattern)),
            ("filetype", filetype.into()),
        ];
        if let Some(ext) = ext {
            params.push(("extension", ext.trim_start_matches('.').into()));
        }
        let task = self.call("SYNO.FileStation.Search", "start", &params)?;
        let taskid = task["taskid"].as_str().ok_or("search did not return a task id")?;
        // Quoted, or the NAS parses ids like "1796…60E1047708" as a number.
        let taskid = format!("\"{taskid}\"");

        let result = self.collect(&taskid, json);
        let done = [("taskid", taskid)];
        let _ = self.call("SYNO.FileStation.Search", "stop", &done);
        let _ = self.call("SYNO.FileStation.Search", "clean", &done);
        result
    }

    fn collect(&self, taskid: &str, json: bool) -> Result<(), String> {
        let mut offset = 0;
        loop {
            let data = self.call(
                "SYNO.FileStation.Search",
                "list",
                &[
                    ("taskid", taskid.into()),
                    ("offset", offset.to_string()),
                    ("limit", PAGE.to_string()),
                    ("additional", r#"["size","time"]"#.into()),
                ],
            )?;
            // A bare `{"finished":true}` means the NAS doesn't know the task.
            if data.get("total").is_none() {
                return Err("search task not found on the NAS".into());
            }
            let hits = data["files"].as_array().cloned().unwrap_or_default();
            for hit in &hits {
                print_hit(hit, json);
            }
            offset += hits.len() as u64;
            let finished = data["finished"].as_bool() == Some(true);
            let total = data["total"].as_u64().unwrap_or(0);
            if finished && offset >= total {
                return Ok(());
            }
            if hits.is_empty() {
                sleep(Duration::from_millis(250));
            }
        }
    }
}

/// Wrap plain text in `*…*`. The NAS does the same, but a bare number like `4358`
/// is parsed as JSON and kills the task (error 600).
fn glob(pattern: &str) -> String {
    if pattern.contains(['*', '?']) { pattern.into() } else { format!("*{pattern}*") }
}

/// `[{"code":1003,"path":"/a.jpg"}]` → `/a.jpg: already exists (use --overwrite or --skip)`
fn file_errors(errors: &Value) -> String {
    let lines: Vec<String> = errors
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| format!("{}: {}", e["path"].as_str().unwrap_or("?"), reason(&e["code"])))
        .collect();
    if lines.is_empty() { "unknown error".into() } else { lines.join(", ") }
}

fn reason(code: &Value) -> String {
    match code.as_i64() {
        Some(408) => "not found".into(),
        Some(1002) => "destination folder not found".into(),
        Some(1003) => "already exists (use --overwrite or --skip)".into(),
        Some(1004) => "a folder with that name is in the way".into(),
        _ => format!("Synology error {code}"),
    }
}

// MARK: - Output

fn print_hit(hit: &Value, json: bool) {
    let path = hit["path"].as_str().unwrap_or_default();
    let is_dir = hit["isdir"].as_bool() == Some(true);
    let size = hit["additional"]["size"].as_u64().unwrap_or(0);
    let mtime = hit["additional"]["time"]["mtime"].as_i64().unwrap_or(0);
    if json {
        let line = serde_json::json!({ "path": path, "dir": is_dir, "size": size, "mtime": mtime });
        println!("{line}");
    } else {
        let size = if is_dir { "dir".into() } else { human_size(size) };
        println!("{}  {size:>8}  {path}", date(mtime));
    }
}

fn truncate(text: &str) -> &str {
    text.char_indices().nth(400).map_or(text, |(i, _)| &text[..i])
}

fn human_size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < units.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", units[unit]) }
}

/// Unix seconds → `YYYY-MM-DD` (UTC), without pulling in a date crate.
fn date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_709_251_200), "2024-03-01");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1_500_000), "1.5 MB");
    }
}
