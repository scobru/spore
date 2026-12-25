//! `spore --daemon`: Spore without a window, for a server. It shares the folders a TOML file names around the clock
//! (directory entry, catalog, uploads over WebRTC and libp2p) and, given a `web_password`, serves Spore's own UI to a
//! browser (web.rs). The idea and the shape come from freeseek's daemon.
//!
//! In the app the peer logic lives in the webview (src/lib/freenetP2p.ts); a server has none, so p2p.rs speaks the
//! same protocol from Rust. A change to the directory, the signalling or the transfer messages has to reach both.

mod freenet;
mod node;
mod p2p;
mod web;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::scanner::{TrackMetadata, UpdateTagPayload, scan_folder, update_track_tags};

const APP_ID: &str = "dev.scobru.spore";
const EXAMPLE: &str = include_str!("daemon.example.toml");
const USAGE: &str = "usage: spore --daemon [--config <file.toml>]";
const MIN_PASSWORD: usize = 8;
/// How soon to try again after publishing the catalog failed.
const PUBLISH_RETRY: Duration = Duration::from_secs(30);

macro_rules! log {
    ($($arg:tt)*) => { eprintln!("[spore daemon] {}", format_args!($($arg)*)) };
}
pub(self) use log;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn random_hex() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(err)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    username: String,
    #[serde(default)]
    folders: Vec<PathBuf>,
    #[serde(default = "default_rescan")]
    rescan_minutes: u64,
    download_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    #[serde(default = "default_freenet_url")]
    freenet_url: String,
    #[serde(default)]
    libp2p: bool,
    #[serde(default)]
    relays: Vec<String>,
    web_password: Option<String>,
    #[serde(default = "default_web_listen")]
    web_listen: String,
}

fn default_rescan() -> u64 {
    60
}
fn default_freenet_url() -> String {
    "ws://127.0.0.1:7509/v1/contract/command".into()
}
fn default_web_listen() -> String {
    "127.0.0.1:7720".into()
}

impl Config {
    /// Parses and checks a config; relative paths are resolved against `base`.
    fn parse(text: &str, base: &Path) -> Result<Config, String> {
        let mut config: Config = toml_edit::de::from_str(text).map_err(err)?;
        config.username = config.username.trim().to_owned();
        if config.username.is_empty() || config.username.len() > 64 {
            return Err("username must be 1 to 64 bytes long".into());
        }
        if config.web_password.as_ref().is_some_and(|p| p.len() < MIN_PASSWORD) {
            return Err(format!("web_password must have at least {MIN_PASSWORD} characters (leave it out to serve no web UI)"));
        }
        for folder in &mut config.folders {
            *folder = base.join(&folder);
        }
        config.download_dir = config.download_dir.map(|d| base.join(d));
        config.data_dir = config.data_dir.map(|d| base.join(d));
        Ok(config)
    }

    fn load(file: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(file).map_err(|e| format!("reading {}: {e}", file.display()))?;
        Config::parse(&text, file.parent().unwrap_or(Path::new("."))).map_err(|e| format!("{}: {e}", file.display()))
    }
}

/// `text` (a config) with `folder` added to or removed from its `folders`; comments and layout stay.
fn edit_folders(text: &str, base: &Path, folder: &Path, add: bool) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(err)?;
    let folders = doc.entry("folders").or_insert(toml_edit::value(toml_edit::Array::new()));
    let folders = folders.as_array_mut().ok_or("folders is not a list")?;
    folders.retain(|f| f.as_str().is_none_or(|f| base.join(f) != folder));
    if add {
        folders.push(folder.to_str().ok_or("the folder's path is not valid UTF-8")?);
    }
    Ok(doc.to_string())
}

/// Replaces `file` in one step, so a crash can't leave half of it.
fn write_atomically(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = file.with_extension("tmp");
    let write = || {
        std::fs::write(&tmp, bytes)?;
        if let Ok(old) = file.metadata() {
            std::fs::set_permissions(&tmp, old.permissions())?; // the config holds a password
        }
        std::fs::rename(&tmp, file)
    };
    write().map_err(|e: std::io::Error| format!("writing {}: {e}", file.display()))
}

/// A scanned file, kept across restarts: unless its size or time changed it isn't read and hashed again.
#[derive(Serialize, Deserialize, Clone)]
struct Scanned {
    modified_ms: u64,
    track: TrackMetadata,
}

fn modified_ms(m: &std::fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64)
}

/// Scans `folders`, taking unchanged files from `before`. A file in two of them is listed once.
fn scan(folders: &[PathBuf], before: Vec<Scanned>, mut on_progress: impl FnMut(usize, usize)) -> Vec<Scanned> {
    let before: HashMap<String, Scanned> = before.into_iter().map(|s| (s.track.path.clone(), s)).collect();
    let mut found: Vec<Scanned> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for folder in folders {
        if !folder.is_dir() {
            log!("{} is not a folder: nothing shared from it", folder.display());
            continue;
        }
        // The time is read before the file is hashed: a file that changes meanwhile is read again next time.
        let mut times = HashMap::new();
        let known = |path: &Path, m: &std::fs::Metadata| {
            let path = path.to_string_lossy();
            times.insert(path.to_string(), modified_ms(m));
            let old = before.get(path.as_ref())?;
            (old.modified_ms == modified_ms(m) && old.track.size_bytes == m.len()).then(|| old.track.clone())
        };
        match scan_folder(folder, known, &mut on_progress) {
            Ok(tracks) => found.extend(tracks.into_iter().filter(|t| !t.blake3_hash.is_empty() && seen.insert(t.path.clone())).map(|track| {
                let modified_ms = times.get(&track.path).copied().unwrap_or(0);
                Scanned { modified_ms, track }
            })),
            Err(e) => log!("scanning {}: {e}", folder.display()),
        }
    }
    found
}

pub(self) struct Daemon {
    config_file: PathBuf,
    config: Mutex<Config>,
    data_dir: PathBuf,
    download_dir: PathBuf,
    peer_id: String,
    library: Mutex<Arc<Vec<Scanned>>>,
    /// One scan or config edit at a time.
    scanning: tokio::sync::Mutex<()>,
    /// The catalog changed: publish it.
    publish: Notify,
    /// For the catalog and the contract pointer; the directory has a connection of its own, so a slow answer here
    /// never holds up a peer that wants to connect.
    freenet: freenet::Freenet,
    p2p: p2p::P2p,
}

impl Daemon {
    fn open(config_file: PathBuf) -> Result<Arc<Daemon>, String> {
        let config = Config::load(&config_file)?;
        let data_dir = match &config.data_dir {
            Some(dir) => dir.clone(),
            // Apart from the app's: they are two peers, each with its own id and library.
            None => dirs::data_dir().ok_or("no data folder: set data_dir")?.join(APP_ID).join("daemon"),
        };
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("creating {}: {e}", data_dir.display()))?;
        let id_file = data_dir.join("peer-id");
        let peer_id = match std::fs::read_to_string(&id_file) {
            Ok(id) => id.trim().to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let id = format!("peer-{}", &random_hex()?[..16]);
                std::fs::write(&id_file, &id).map_err(|e| format!("writing {}: {e}", id_file.display()))?;
                id
            }
            Err(e) => return Err(format!("reading {}: {e}", id_file.display())),
        };
        // What was scanned last time is shared at once, but never from a folder no longer in the config.
        let mut library: Vec<Scanned> =
            std::fs::read(data_dir.join("library.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        library.retain(|s| config.folders.iter().any(|f| Path::new(&s.track.path).starts_with(f)));
        let code = freenet::Code::load(data_dir.join("contract-pointer.json"));
        Ok(Arc::new(Daemon {
            download_dir: config.download_dir.clone().unwrap_or_else(|| data_dir.join("downloads")),
            library: Mutex::new(Arc::new(library)),
            scanning: Default::default(),
            publish: Notify::new(),
            freenet: freenet::Freenet::new(&config.freenet_url, code.clone()),
            p2p: p2p::P2p::new(freenet::Freenet::new(&config.freenet_url, code)),
            config_file,
            config: Mutex::new(config),
            data_dir,
            peer_id,
        }))
    }

    fn config(&self) -> Config {
        self.config.lock().expect("config lock").clone()
    }

    fn library(&self) -> Arc<Vec<Scanned>> {
        self.library.lock().expect("library lock").clone()
    }

    fn tracks(&self) -> Vec<TrackMetadata> {
        self.library().iter().map(|s| s.track.clone()).collect()
    }

    fn set_library(&self, library: Vec<Scanned>) -> Result<(), String> {
        let bytes = serde_json::to_vec(&library).map_err(err)?;
        *self.library.lock().expect("library lock") = Arc::new(library);
        self.publish.notify_one();
        write_atomically(&self.data_dir.join("library.json"), &bytes)
    }

    async fn rescan(self: &Arc<Self>, on_progress: impl FnMut(usize, usize) + Send + 'static) -> Result<(), String> {
        let _one = self.scanning.lock().await;
        self.scan_locked(on_progress).await
    }

    async fn scan_locked(self: &Arc<Self>, on_progress: impl FnMut(usize, usize) + Send + 'static) -> Result<(), String> {
        let daemon = self.clone();
        crate::blocking(move || {
            let found = scan(&daemon.config().folders, daemon.library().to_vec(), on_progress);
            log!("sharing {} files", found.len());
            daemon.set_library(found)
        })
        .await
    }

    /// Adds or removes a shared folder, in the config file too, and scans.
    async fn change_folders(self: &Arc<Self>, folder: &str, add: bool, on_progress: impl FnMut(usize, usize) + Send + 'static) -> Result<(), String> {
        let mut folder = PathBuf::from(folder.trim());
        if add {
            folder = folder.canonicalize().ok().filter(|f| f.is_dir()).ok_or_else(|| format!("{} is not a folder on the server", folder.display()))?;
        }
        let _one = self.scanning.lock().await;
        let have = self.config().folders;
        // By its real path: the config may name it through a link.
        let listed = have.iter().any(|f| *f == folder || (add && f.canonicalize().is_ok_and(|f| f == folder)));
        if listed != add {
            let base = self.config_file.parent().unwrap_or(Path::new("."));
            let text = std::fs::read_to_string(&self.config_file).map_err(|e| format!("reading {}: {e}", self.config_file.display()))?;
            write_atomically(&self.config_file, edit_folders(&text, base, &folder, add)?.as_bytes())?;
            let mut config = self.config.lock().expect("config lock");
            config.folders.retain(|f| *f != folder);
            if add {
                config.folders.push(folder);
            }
        }
        self.scan_locked(on_progress).await
    }

    /// Writes a shared file's tags. Only shared files: the web UI can't edit others.
    async fn save_tags(self: &Arc<Self>, payload: UpdateTagPayload) -> Result<TrackMetadata, String> {
        self.shared_path(&payload.path)?;
        let _one = self.scanning.lock().await;
        let daemon = self.clone();
        crate::blocking(move || {
            let updated = update_track_tags(payload)?;
            let modified_ms = std::fs::metadata(&updated.path).map(|m| modified_ms(&m)).unwrap_or(0);
            let mut library = daemon.library().to_vec();
            if let Some(s) = library.iter_mut().find(|s| s.track.path == updated.path) {
                let folder = std::mem::take(&mut s.track.folder);
                *s = Scanned { modified_ms, track: TrackMetadata { folder, ..updated.clone() } };
            }
            daemon.set_library(library)?;
            Ok(updated)
        })
        .await
    }

    fn shared_path(&self, path: &str) -> Result<PathBuf, String> {
        if self.library().iter().any(|s| s.track.path == path) { Ok(path.into()) } else { Err(format!("{path} is not a shared file")) }
    }

    async fn publish_catalog(&self) -> Result<usize, String> {
        self.freenet.resolve_pointer().await?;
        let (username, library) = (self.config().username, self.library());
        for (room, page) in p2p::catalog(&self.peer_id, &username, &library) {
            self.freenet.put_or_update(&room, &page).await?;
        }
        self.p2p.announce.notify_one(); // the directory's track count follows
        Ok(p2p::published(&library).len())
    }

    async fn keep_published(self: Arc<Self>) {
        loop {
            self.publish.notified().await;
            while let Err(e) = self.publish_catalog().await {
                log!("publishing the catalog failed, trying again in {} s: {e}", PUBLISH_RETRY.as_secs());
                tokio::time::sleep(PUBLISH_RETRY).await;
            }
            log!("catalog published on Freenet");
        }
    }

    async fn keep_scanned(self: Arc<Self>) {
        loop {
            if let Err(e) = self.rescan(|_, _| {}).await {
                log!("scanning failed: {e}");
            }
            match self.config().rescan_minutes {
                0 => return,
                minutes => tokio::time::sleep(Duration::from_secs(minutes * 60)).await,
            }
        }
    }
}

/// The config named by the arguments, or the default one, created from the example on first use.
fn config_file(mut args: impl Iterator<Item = String>) -> Result<PathBuf, String> {
    match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--config"), Some(file), None) => std::path::absolute(&file).map_err(|e| format!("{file}: {e}")),
        (None, ..) => {
            let file = dirs::config_dir().ok_or("no config folder: pass --config")?.join(APP_ID).join("daemon.toml");
            if !file.exists() {
                std::fs::create_dir_all(file.parent().expect("joined above")).map_err(err)?;
                std::fs::write(&file, EXAMPLE).map_err(|e| format!("writing {}: {e}", file.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).map_err(err)?;
                }
                return Err(format!("wrote {}: name your folders there, then start again", file.display()));
            }
            Ok(file)
        }
        _ => Err(USAGE.into()),
    }
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Runs until SIGTERM or Ctrl-C. `args` are those after `--daemon`.
pub fn run(args: impl Iterator<Item = String>) -> Result<(), String> {
    let daemon = Daemon::open(config_file(args)?)?;
    let config = daemon.config();
    log!("{} ({}), config {}", config.username, daemon.peer_id, daemon.config_file.display());
    tauri::async_runtime::block_on(async {
        let web = match &config.web_password {
            Some(password) => Some(web::bind(&config.web_listen, password).await?),
            None => {
                log!("no web_password in the config: no web UI");
                None
            }
        };
        tokio::spawn(daemon.clone().keep_scanned());
        tokio::spawn(daemon.clone().keep_published());
        p2p::start(&daemon, &config);
        tokio::select! {
            _ = stop_signal() => log!("stopping"),
            e = async { match web {
                Some(web) => web.serve(daemon.clone()).await,
                None => std::future::pending().await,
            } } => log!("the web UI stopped: {e:?}"),
        }
        daemon.p2p.stop().await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_parses() {
        let config = Config::parse(EXAMPLE, Path::new("/etc/spore")).unwrap();
        assert!(config.folders.is_empty() && config.web_password.is_none() && !config.libp2p);
        // Every option the example only mentions exists and is spelled right.
        let all: String = EXAMPLE
            .lines()
            .map(|l| l.strip_prefix("# ").filter(|l| l.contains(" = ")).unwrap_or(l).to_owned() + "\n")
            .collect();
        let config = Config::parse(&all, Path::new("/etc/spore")).unwrap();
        assert!(config.libp2p && config.web_password.is_some());
    }

    #[test]
    fn config_checks_and_relative_paths() {
        let base = Path::new("/etc/spore");
        let config = Config::parse("username = ' box '\nfolders = ['music', '/srv/m']", base).unwrap();
        assert_eq!(config.username, "box");
        assert_eq!(config.folders, [PathBuf::from("/etc/spore/music"), PathBuf::from("/srv/m")]);
        for bad in ["username = ''", "username = 'a'\nweb_password = 'short'", "username = 'a'\nfolder = []"] {
            assert!(Config::parse(bad, base).is_err(), "{bad}");
        }
    }

    #[test]
    fn folder_edits_keep_the_rest_of_the_file() {
        let text = "username = \"a\" # me\nfolders = [\n  \"music\", # mine\n]\n";
        let base = Path::new("/etc/spore");
        let added = edit_folders(text, base, Path::new("/srv/new"), true).unwrap();
        assert!(added.contains("# me") && added.contains("# mine"), "{added}");
        assert_eq!(Config::parse(&added, base).unwrap().folders, [PathBuf::from("/etc/spore/music"), PathBuf::from("/srv/new")]);
        let removed = edit_folders(&added, base, Path::new("/etc/spore/music"), false).unwrap();
        assert_eq!(Config::parse(&removed, base).unwrap().folders, [PathBuf::from("/srv/new")]);
    }

    #[test]
    fn a_rescan_reads_only_what_changed() {
        let dir = std::env::temp_dir().join(format!("spore-rescan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["same.txt", "changed.txt", "gone.txt"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let folders = [dir.clone(), dir.clone()]; // twice: still listed once
        let mut first = scan(&folders, vec![], |_, _| {});
        assert_eq!(first.len(), 3);
        // A marker in what we remember shows which files were taken from there.
        first.iter_mut().for_each(|s| s.track.title = "remembered".into());
        std::fs::write(dir.join("changed.txt"), "other content").unwrap();
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        let mut second: Vec<_> = scan(&folders, first, |_, _| {}).into_iter().map(|s| (s.track.filename, s.track.title)).collect();
        second.sort();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(second, [("changed.txt".into(), "changed.txt".into()), ("same.txt".into(), "remembered".to_string())]);
    }
}
