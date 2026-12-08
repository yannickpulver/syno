//! `syno` — search files on a Synology NAS through the FileStation API.
//!
//! The NAS runs the search itself (`SYNO.FileStation.Search`), so nothing is
//! walked over SMB. `syno setup` stores the connection; the password goes to
//! the macOS keychain.

mod config;
mod index;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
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
    /// Find files by name. Uses the index from `syno index` when it covers the folders.
    Find {
        /// Case-insensitive glob on the name, e.g. "*bern*" or "DSC_0042".
        /// Without * or ?, it matches anywhere in the name. Default: everything
        pattern: Option<String>,
        /// Folder to search in (repeatable). Default: the folders from `syno setup`
        #[arg(long = "in", value_name = "PATH")]
        folders: Vec<String>,
        /// Search every shared folder
        #[arg(long, conflicts_with = "folders")]
        all: bool,
        /// Only hits whose full path contains this text (repeatable, case-insensitive)
        #[arg(long = "path", value_name = "TEXT")]
        path_terms: Vec<String>,
        /// Only this extension, e.g. mp4
        #[arg(long)]
        ext: Option<String>,
        /// Only folders
        #[arg(long, conflicts_with = "files")]
        dirs: bool,
        /// Only files
        #[arg(long)]
        files: bool,
        /// Ask the NAS even if the index covers the folders
        #[arg(long)]
        live: bool,
        /// Print one JSON object per hit
        #[arg(long)]
        json: bool,
    },
    /// Build the local index that makes `syno find` instant. Run it again to refresh
    Index {
        /// Folder to index (repeatable). Default: the folders from `syno setup`
        #[arg(long = "in", value_name = "PATH")]
        folders: Vec<String>,
        /// Index every shared folder
        #[arg(long, conflicts_with = "folders")]
        all: bool,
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
        out: PathBuf,
        /// small, medium or large
        #[arg(long, default_value = "medium")]
        size: String,
    },
    /// Copy files or folders to another folder on the NAS (the NAS copies, nothing passes through this machine)
    Cp(Transfer),
    /// Move files or folders to another folder on the NAS
    Mv(Transfer),
    /// Download NAS files at full size into a local folder
    Get {
        /// NAS paths, e.g. /photo/2026/DSC_0042.JPG
        #[arg(required = true)]
        paths: Vec<String>,
        /// Local folder to write the files to
        #[arg(long, short, default_value = ".")]
        out: PathBuf,
    },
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

/// One file or folder, from a NAS search or from the index.
pub struct Hit {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
}

/// What `find` looks for. A live search lets the NAS check name, extension and
/// type; the index checks everything here.
struct Query {
    pattern: String,
    ext: Option<String>,
    filetype: &'static str,
    path_terms: Vec<String>,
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
    if !matches!(cli.command, Cmd::Index { .. }) {
        warn_if_stale();
    }
    match cli.command {
        Cmd::Setup => unreachable!(),
        Cmd::Cp(t) => with_nas(&config, |nas| nas.transfer(&t, false)),
        Cmd::Mv(t) => with_nas(&config, |nas| nas.transfer(&t, true)),
        Cmd::Shares => with_nas(&config, |nas| nas.shares().map(|shares| shares.iter().for_each(|s| println!("{s}")))),
        Cmd::Thumb { paths, out, size } => with_nas(&config, |nas| nas.thumbs(&paths, &out, &size)),
        Cmd::Get { paths, out } => with_nas(&config, |nas| nas.get(&paths, &out)),
        Cmd::Index { folders, all } => build_index(&config, folders, all),
        Cmd::Find { pattern, folders, all, path_terms, ext, dirs, files, live, json } => {
            let query = Query {
                pattern: pattern.unwrap_or_else(|| "*".into()),
                ext: ext.map(|e| e.trim_start_matches('.').to_lowercase()),
                filetype: if dirs { "dir" } else if files { "file" } else { "all" },
                path_terms: path_terms.iter().map(|t| t.to_lowercase()).collect(),
            };
            find(&config, &query, folders, all, live, json)
        }
    }
}

/// A reminder on every command while the index is older than two weeks.
fn warn_if_stale() {
    if let Some(age) = index::age().filter(|age| age.as_secs() > 14 * 86_400) {
        eprintln!("note: the index is {} old, run `syno index` to refresh it", ago(age));
    }
}

fn with_nas<T>(config: &Config, f: impl FnOnce(&Nas) -> Result<T, String>) -> Result<T, String> {
    let nas = Nas::login(config, &config.password()?)?;
    let result = f(&nas);
    nas.logout();
    result
}

/// `--in` folders, else the defaults from `syno setup`. `None` means `--all`.
fn pick_folders(config: &Config, folders: Vec<String>, all: bool) -> Result<Option<Vec<String>>, String> {
    if all {
        Ok(None)
    } else if !folders.is_empty() {
        Ok(Some(folders))
    } else if !config.folders.is_empty() {
        Ok(Some(config.folders.clone()))
    } else {
        Err("no folders: pass --in PATH or --all, or add defaults with `syno setup`".into())
    }
}

fn find(config: &Config, query: &Query, folders: Vec<String>, all: bool, live: bool, json: bool) -> Result<(), String> {
    let folders = pick_folders(config, folders, all)?;
    if let Some(index) = if live { None } else { index::open()? } {
        let covered = match &folders {
            Some(folders) => index.covers(folders),
            None => index.header.all,
        };
        if covered {
            let folders = folders.unwrap_or_else(|| index.header.roots.clone());
            eprintln!("searching the index ({} old, `syno index` refreshes it, --live asks the NAS)", ago(index.age));
            let pattern: Vec<char> = glob(&query.pattern).to_lowercase().chars().collect();
            return index.each(|hit| {
                if folders.iter().any(|f| index::inside(&hit.path, f)) && query.matches(&hit, &pattern) {
                    print_hit(&hit, json);
                }
            });
        }
        eprintln!("the index does not cover these folders, asking the NAS");
    }
    with_nas(config, |nas| {
        let folders = match folders {
            Some(folders) => folders,
            None => nas.shares()?,
        };
        eprintln!("searching {}", folders.join(", "));
        nas.search(&query.pattern, &folders, query.ext.as_deref(), query.filetype, |hit| {
            if query.matches_path(&hit) {
                print_hit(&hit, json);
            }
            Ok(())
        })
    })
}

fn build_index(config: &Config, folders: Vec<String>, all: bool) -> Result<(), String> {
    let folders = pick_folders(config, folders, all)?;
    with_nas(config, |nas| {
        let roots = match folders {
            Some(folders) => folders,
            None => nas.shares()?,
        };
        eprintln!("indexing {}", roots.join(", "));
        let mut writer = index::Writer::create(&index::Header { all, roots: roots.clone() })?;
        nas.search("*", &roots, None, "all", |hit| {
            writer.add(&hit)?;
            if writer.count % 10_000 == 0 {
                eprint!("\r{} entries", writer.count);
            }
            Ok(())
        })?;
        let count = writer.finish()?;
        eprintln!("\r{count} entries in {}", index::path().display());
        Ok(())
    })
}

impl Query {
    fn matches_path(&self, hit: &Hit) -> bool {
        let path = hit.path.to_lowercase();
        self.path_terms.iter().all(|term| path.contains(term.as_str()))
    }

    /// `pattern` is the lowercased glob, prepared once per search.
    fn matches(&self, hit: &Hit, pattern: &[char]) -> bool {
        let name = file_name(&hit.path).to_lowercase();
        let kind_ok = match self.filetype {
            "dir" => hit.dir,
            "file" => !hit.dir,
            _ => true,
        };
        let ext_ok = self.ext.as_ref().is_none_or(|ext| name.rsplit_once('.').is_some_and(|(_, e)| e == ext));
        kind_ok && ext_ok && wildcard(pattern, &name.chars().collect::<Vec<_>>()) && self.matches_path(hit)
    }
}

/// `*` and `?` glob over the whole name.
fn wildcard(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((sp, sn)) = star {
            // Let the last * swallow one more character and retry.
            star = Some((sp, sn + 1));
            p = sp + 1;
            n = sn + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

fn ago(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    match minutes {
        0..60 => format!("{minutes} min"),
        60..2880 => format!("{} h", minutes / 60),
        _ => format!("{} days", minutes / 1440),
    }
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
    fn thumbs(&self, paths: &[String], out: &Path, size: &str) -> Result<(), String> {
        each_file(paths, out, "thumbnails", |path, used| {
            let name = file_name(path);
            let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            let target = out.join(unique(used, &format!("{stem}.jpg")));
            let bytes = self.thumb(path, size)?;
            std::fs::write(&target, bytes).map_err(|e| e.to_string())?;
            Ok(target)
        })
    }

    /// Download each file at full size as `<out>/<name>` and print the local path.
    /// A file that fails is reported and skipped.
    fn get(&self, paths: &[String], out: &Path) -> Result<(), String> {
        each_file(paths, out, "downloads", |path, used| {
            let target = out.join(unique(used, file_name(path)));
            self.download(path, &target)?;
            Ok(target)
        })
    }

    /// Stream one file to `target`. It goes to `<target>.part` first, so a broken
    /// download never leaves a truncated file under the real name.
    fn download(&self, path: &str, target: &Path) -> Result<(), String> {
        let mut response = self
            .http
            .get(format!("{}/entry.cgi", self.base))
            .query(&[
                ("api", "SYNO.FileStation.Download"),
                ("version", "2"),
                ("method", "download"),
                ("path", &serde_json::to_string(&[path]).unwrap()),
                ("mode", "\"download\""),
                ("_sid", &self.sid),
            ])
            // The 30 s client timeout covers the whole body; a big video needs longer.
            .timeout(Duration::from_secs(6 * 3600))
            .send()
            .map_err(|e| e.to_string())?;
        let is_json = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json"));
        if !response.status().is_success() {
            // A missing file is a 404 with an HTML error page.
            return Err(format!("download failed ({})", response.status()));
        }
        if is_json {
            // Other errors come back as JSON instead of the file.
            let error: Value = response.json().unwrap_or_default();
            return Err(format!("download failed (Synology error {})", error["error"]["code"]));
        }
        let mut part = target.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let result = std::fs::File::create(&part)
            .and_then(|mut file| std::io::copy(&mut response, &mut file))
            .and_then(|_| std::fs::rename(&part, target));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&part);
            return Err(e.to_string());
        }
        Ok(())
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

    /// Start a search on the NAS and hand over hits as the pages arrive.
    fn search(
        &self,
        pattern: &str,
        folders: &[String],
        ext: Option<&str>,
        filetype: &str,
        mut on_hit: impl FnMut(Hit) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut params = vec![
            ("folder_path", serde_json::to_string(folders).unwrap()),
            ("recursive", "true".into()),
            ("pattern", glob(pattern)),
            ("filetype", filetype.into()),
        ];
        if let Some(ext) = ext {
            params.push(("extension", ext.into()));
        }
        let task = self.call("SYNO.FileStation.Search", "start", &params)?;
        let taskid = task["taskid"].as_str().ok_or("search did not return a task id")?;
        // Quoted, or the NAS parses ids like "1796…60E1047708" as a number.
        let taskid = format!("\"{taskid}\"");

        let result = self.collect(&taskid, &mut on_hit);
        let done = [("taskid", taskid)];
        let _ = self.call("SYNO.FileStation.Search", "stop", &done);
        let _ = self.call("SYNO.FileStation.Search", "clean", &done);
        result
    }

    fn collect(&self, taskid: &str, on_hit: &mut impl FnMut(Hit) -> Result<(), String>) -> Result<(), String> {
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
                on_hit(Hit {
                    path: hit["path"].as_str().unwrap_or_default().to_string(),
                    dir: hit["isdir"].as_bool() == Some(true),
                    size: hit["additional"]["size"].as_u64().unwrap_or(0),
                    mtime: hit["additional"]["time"]["mtime"].as_i64().unwrap_or(0),
                })?;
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

/// Run `fetch` for each NAS path, print the local file it wrote, and report
/// failures without stopping. `fetch` gets the names already used in this run.
fn each_file(
    paths: &[String],
    out: &Path,
    what: &str,
    mut fetch: impl FnMut(&str, &mut HashSet<String>) -> Result<PathBuf, String>,
) -> Result<(), String> {
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let mut used = HashSet::new();
    let mut failed = 0;
    for path in paths {
        match fetch(path, &mut used) {
            Ok(target) => println!("{}", target.display()),
            Err(e) => {
                eprintln!("{path}: {e}");
                failed += 1;
            }
        }
    }
    if failed == 0 { Ok(()) } else { Err(format!("{failed} of {} {what} failed", paths.len())) }
}

fn file_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

/// `name`, or `stem (2).ext`, `stem (3).ext`, … if this run already wrote `name`.
/// Same name from different folders gets a suffix instead of overwriting.
fn unique(used: &mut HashSet<String>, name: &str) -> String {
    let (stem, ext) = name.rsplit_once('.').map_or((name, String::new()), |(s, e)| (s, format!(".{e}")));
    (1..)
        .map(|n| if n == 1 { name.to_string() } else { format!("{stem} ({n}){ext}") })
        .find(|f| used.insert(f.clone()))
        .unwrap()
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

fn print_hit(hit: &Hit, json: bool) {
    if json {
        let line = serde_json::json!({ "path": hit.path, "dir": hit.dir, "size": hit.size, "mtime": hit.mtime });
        println!("{line}");
    } else {
        let size = if hit.dir { "dir".into() } else { human_size(hit.size) };
        println!("{}  {size:>8}  {}", date(hit.mtime), hit.path);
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
    fn numbers_duplicate_names() {
        let mut used = HashSet::new();
        assert_eq!(unique(&mut used, "a b.jpg"), "a b.jpg");
        assert_eq!(unique(&mut used, "a b.jpg"), "a b (2).jpg");
        assert_eq!(unique(&mut used, "README"), "README");
        assert_eq!(unique(&mut used, "README"), "README (2)");
        assert_eq!(file_name("/photo/Bärn/x y.jpg"), "x y.jpg");
    }

    #[test]
    fn matches_globs() {
        let m = |p: &str, n: &str| wildcard(&p.chars().collect::<Vec<_>>(), &n.chars().collect::<Vec<_>>());
        assert!(m("*bern*", "2024.10.11 - rosengarten bern herbst"));
        assert!(m("dscf????.raf", "dscf4358.raf"));
        assert!(m("*", ""));
        assert!(m("a*b*c", "axxbyyc"));
        assert!(!m("*bern*", "basel"));
        assert!(!m("dscf????.raf", "dscf435.raf"));
    }

    #[test]
    fn checks_folders() {
        assert!(index::inside("/photo/a/b.jpg", "/photo/a"));
        assert!(index::inside("/photo/a/b.jpg", "/photo/a/"));
        assert!(!index::inside("/photo/ab/c.jpg", "/photo/a"));
        assert!(!index::inside("/photo/a", "/photo/a"));
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1_500_000), "1.5 MB");
    }
}
