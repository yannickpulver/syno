//! Local list of every path in the indexed folders, so `syno find` answers
//! without asking the NAS.
//!
//! One text file: a JSON header line, then one `d|f <TAB> size <TAB> mtime <TAB> path`
//! line per entry.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::Hit;

#[derive(Serialize, Deserialize)]
pub struct Header {
    /// Built with `--all`: `roots` are all shared folders at that time.
    pub all: bool,
    pub roots: Vec<String>,
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
    base.join("syno").join("index.tsv")
}

/// Writes to `index.tsv.part` and swaps it in on `finish`, so a cancelled run
/// keeps the old index.
pub struct Writer {
    file: BufWriter<File>,
    part: PathBuf,
    pub count: u64,
}

impl Writer {
    pub fn create(header: &Header) -> Result<Self, String> {
        let target = path();
        std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
        let part = target.with_extension("tsv.part");
        let mut file = BufWriter::new(File::create(&part).map_err(|e| e.to_string())?);
        writeln!(file, "{}", serde_json::to_string(header).unwrap()).map_err(|e| e.to_string())?;
        Ok(Self { file, part, count: 0 })
    }

    pub fn add(&mut self, hit: &Hit) -> Result<(), String> {
        if hit.path.contains('\n') {
            return Ok(());
        }
        let kind = if hit.dir { 'd' } else { 'f' };
        writeln!(self.file, "{kind}\t{}\t{}\t{}", hit.size, hit.mtime, hit.path).map_err(|e| e.to_string())?;
        self.count += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<u64, String> {
        self.file.flush().map_err(|e| e.to_string())?;
        std::fs::rename(&self.part, path()).map_err(|e| e.to_string())?;
        Ok(self.count)
    }
}

/// Time since the last `syno index`, or `None` if it never ran.
pub fn age() -> Option<Duration> {
    let modified = std::fs::metadata(path()).and_then(|m| m.modified()).ok()?;
    SystemTime::now().duration_since(modified).ok()
}

pub struct Index {
    pub header: Header,
    pub age: Duration,
    lines: std::io::Lines<BufReader<File>>,
}

/// The index, or `None` if `syno index` never ran.
pub fn open() -> Result<Option<Index>, String> {
    let path = path();
    let Ok(file) = File::open(&path) else { return Ok(None) };
    let age = age().unwrap_or_default();
    let mut lines = BufReader::new(file).lines();
    let header = lines
        .next()
        .and_then(Result::ok)
        .and_then(|line| serde_json::from_str(&line).ok())
        .ok_or_else(|| format!("{} is broken, run `syno index` again", path.display()))?;
    Ok(Some(Index { header, age, lines }))
}

impl Index {
    /// True if every folder lies inside an indexed root.
    pub fn covers(&self, folders: &[String]) -> bool {
        folders.iter().all(|f| self.header.roots.iter().any(|root| f == root || inside(f, root)))
    }

    pub fn each(self, mut f: impl FnMut(Hit)) -> Result<(), String> {
        for line in self.lines {
            let line = line.map_err(|e| e.to_string())?;
            let mut fields = line.splitn(4, '\t');
            let (Some(kind), Some(size), Some(mtime), Some(path)) = (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            f(Hit {
                path: path.to_string(),
                dir: kind == "d",
                size: size.parse().unwrap_or(0),
                mtime: mtime.parse().unwrap_or(0),
            });
        }
        Ok(())
    }
}

/// `path` lies below `folder` (not the folder itself).
pub fn inside(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder.trim_end_matches('/')).is_some_and(|rest| rest.starts_with('/'))
}
