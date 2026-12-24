use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::Local;

const MAX_SESSIONS: usize = 30;

/// `logs/<base>-YYYYMMDD-HHMMSS-mmm.log` next to the configured log file, with 2 MiB rollovers.
/// 30 sessions are kept.
pub struct SessionFile {
    root: PathBuf,
    base: String,
    path: PathBuf,
    file: Option<File>,
    written: usize,
    rollovers: VecDeque<PathBuf>,
    counter: u64,
}

impl SessionFile {
    pub fn create(configured: &Path) -> SessionFile {
        let root = resolve_root(configured);
        let base = if configured.extension().is_some() {
            configured.file_stem()
        } else {
            configured.file_name()
        }
        .map_or_else(
            || "vibeshine".into(),
            |name| name.to_string_lossy().into_owned(),
        );
        let _ = fs::create_dir_all(&root);
        let mut sessions = scan_sessions(&root, &base);
        while sessions.len() >= MAX_SESSIONS {
            for path in sessions
                .pop_first()
                .into_iter()
                .flat_map(|(_, paths)| paths)
            {
                let _ = fs::remove_file(path);
            }
        }
        let path = root.join(format!(
            "{base}-{}.log",
            Local::now().format("%Y%m%d-%H%M%S-%3f")
        ));
        let mut session = SessionFile {
            root,
            base,
            path,
            file: None,
            written: 0,
            rollovers: VecDeque::new(),
            counter: 0,
        };
        let _ = session.open();
        session
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    fn open(&mut self) -> io::Result<()> {
        let mut file = File::create(&self.path)?;
        file.write_all("\u{feff}".as_bytes())?;
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        self.written = 0;
        self.counter += 1;
        let mut rollover = self.path.clone().into_os_string();
        rollover.push(format!(".{}", self.counter));
        let rollover = PathBuf::from(rollover);
        let _ = fs::remove_file(&rollover);
        if fs::rename(&self.path, &rollover).is_err() {
            let _ = fs::copy(&self.path, &rollover);
            let _ = fs::remove_file(&self.path);
        }
        self.rollovers.push_back(rollover);
        if self.rollovers.len() > 4
            && let Some(oldest) = self.rollovers.pop_front()
        {
            let _ = fs::remove_file(oldest);
        }
        self.open()
    }
}

impl Write for SessionFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        const ROLLOVER_BYTES: usize = 2 << 20;
        if self.written >= ROLLOVER_BYTES {
            self.rotate()?;
        } else if self.file.is_none() {
            self.open()?;
        }
        let chunk = bytes.len().min(ROLLOVER_BYTES - self.written);
        let written = match &mut self.file {
            Some(file) => file.write(&bytes[..chunk])?,
            None => 0,
        };
        self.written += written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), File::flush)
    }
}

fn resolve_root(configured: &Path) -> PathBuf {
    let get_default = || std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    if configured.as_os_str().is_empty() {
        return get_default().join("logs");
    }
    if configured.is_dir() || configured.extension().is_none() {
        return configured.to_owned();
    }
    configured
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(get_default, Path::to_owned)
        .join("logs")
}

fn scan_sessions(root: &Path, base: &str) -> BTreeMap<String, Vec<PathBuf>> {
    let prefix = format!("{base}-");
    let mut sessions: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        // Follows links, unlike DirEntry::file_type
        if !entry.path().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(end) = name
            .find(".log")
            .filter(|&end| name.starts_with(&prefix) && end > prefix.len())
        {
            sessions
                .entry(name[..end].to_owned())
                .or_default()
                .push(entry.path());
        }
    }
    sessions
}

/// The kept sessions' files, oldest first
pub(crate) fn list_files(root: &Path, base: &str) -> Vec<PathBuf> {
    let sessions = scan_sessions(root, base);
    let skipped = sessions.len().saturating_sub(MAX_SESSIONS);
    sessions
        .into_values()
        .skip(skipped)
        .flat_map(|mut paths| {
            paths.sort();
            paths
        })
        .collect()
}
