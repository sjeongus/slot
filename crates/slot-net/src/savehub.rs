//! SaveHub: pairing with a code, and keeping Saves and States in step with it.
//!
//! There are two ways to sync. Through Syncthing, SaveHub's plan says which folders to share
//! and [`crate::syncthing`] shares them. Directly, [`HttpHub::sync`] compares the card with
//! SaveHub's copy over HTTP and sends whichever side changed since they last matched. When
//! both changed, SaveHub keeps the handheld's version beside its own for the person to choose
//! between, and nothing here is overwritten until they have.
//!
//! What last matched is kept in `Config/savehub/synced.txt`, along with each file's hash so an
//! unchanged save is never read twice.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::http;
use crate::json::{quote, Json};
use crate::sha256;
use crate::syncthing::{HubFolder, HubPeer};

pub const PORT: u16 = 8080;
pub const CODE_LEN: usize = 6;
/// The most SaveHub takes in one upload.
const MAX_FILE: u64 = 64 << 20;
const LIMIT: Duration = Duration::from_secs(20);

/// Splits what someone typed, such as `192.168.1.10` or `http://nas:8080/`, into a host and
/// port. None if it cannot be an address slot can use.
pub fn parse_address(text: &str) -> Option<(String, u16)> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return None;
    }
    let rest = if lower.starts_with("http://") {
        &t[7..]
    } else {
        t
    };
    let rest = rest.split('/').next()?;
    let (host, port) = match rest.split_once(':') {
        Some((h, p)) => (h, p.parse().ok().filter(|p| *p > 0)?),
        None => (rest, PORT),
    };
    let fine = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    fine.then(|| (host.to_string(), port))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubError {
    Unreachable,
    /// SaveHub no longer knows this device's token.
    NotPaired,
    /// Something else came first: a game started, or slot is turning off.
    Stopped,
    Said(String),
}

impl std::fmt::Display for HubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            HubError::Unreachable => "Can't reach SaveHub",
            HubError::NotPaired => "Pair again",
            HubError::Stopped => "Stopped",
            HubError::Said(s) => s,
        })
    }
}

impl From<std::io::Error> for HubError {
    fn from(_: std::io::Error) -> Self {
        HubError::Unreachable
    }
}

/// How this device introduces itself.
#[derive(Clone, Debug, Default)]
pub struct Who {
    pub model: String,
    pub syncthing_id: Option<String>,
    pub direct: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub token: String,
    pub device: String,
}

#[derive(Clone, Debug)]
pub struct Link {
    pub address: String,
    pub token: String,
    pub device: String,
}

/// Keeps a download from landing under a running game. slot closes it before a cart goes in.
pub struct Gate(Mutex<bool>);

impl Gate {
    /// Starts closed: slot opens it once it knows no game is running.
    pub fn new() -> Gate {
        Gate(Mutex::new(false))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, bool> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Returns only once no download is being put in place.
    pub fn set_open(&self, open: bool) {
        *self.lock() = open;
    }

    pub fn is_open(&self) -> bool {
        *self.lock()
    }

    /// Runs `f` if the gate is open, and keeps it open meanwhile.
    fn pass<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let open = self.lock();
        open.then(f)
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

/// What one sync may do.
#[derive(Clone)]
pub struct Run {
    pub root: PathBuf,
    pub who: Who,
    pub gate: Arc<Gate>,
    pub stop: Arc<AtomicBool>,
    /// Only send what changed here, for the moment before slot turns off.
    pub send_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Synced {
    pub sent: usize,
    pub received: usize,
    /// Saves SaveHub is waiting for the person to choose a version of.
    pub conflicts: usize,
    /// Files SaveHub or the card refused, and why the first one was.
    pub refused: usize,
    pub reason: Option<String>,
    /// The folders to share when syncing through Syncthing.
    pub peer: Option<HubPeer>,
}

pub trait Hub: Send + Sync {
    /// The first of `hosts` that SaveHub answers on, as `host:port`.
    fn find(&self, hosts: &[String]) -> Option<String>;
    fn pair(&self, address: &str, code: &str, who: &Who) -> Result<Paired, HubError>;
    fn sync(&self, link: &Link, run: &Run) -> Result<Synced, HubError>;
    /// Lets SaveHub show how this device's folders are set up.
    fn report(&self, link: &Link, who: &Who, peer: &HubPeer);
    fn unpair(&self, link: &Link);
}

// ------------------------------------------------------------------------------------------
// The plan

/// Where SaveHub keeps each app's saves and states, relative to the app's own folder.
fn layout(app: &str) -> (&'static str, &'static str) {
    match app {
        "muos" => ("MUOS/save/file", "MUOS/save/state"),
        "onion" => ("Saves/CurrentProfile/saves", "Saves/CurrentProfile/states"),
        _ => ("saves", "states"),
    }
}

/// Pairs of SaveHub's folder for this device and the card's.
type Dirs = Vec<(String, &'static str)>;

#[derive(Clone, Debug, Default)]
struct Plan {
    mode: String,
    conflicts: usize,
    dirs: Dirs,
    peer: HubPeer,
}

fn plan_of(j: &Json, host: &str) -> Plan {
    let text = |j: &Json, k: &str| j.get(k).as_str().unwrap_or("").to_string();
    let list = |k: &str| j.get(k).as_array().unwrap_or(&[]).to_vec();
    let mut dirs: Dirs = Vec::new();
    let mut add = |remote: String, dir: &'static str| {
        let remote = remote.trim_matches('/').to_string();
        if !remote.is_empty() && !dirs.iter().any(|(_, d)| *d == dir) {
            dirs.push((remote, dir));
        }
    };
    let mut folders = Vec::new();
    for f in list("folders") {
        let dir = match (f.get("role").as_str(), f.get("folder_id").as_str()) {
            (Some("saves"), _) => "Saves",
            (Some("states"), _) => "States",
            // slot's own folders, before the person has said what the device runs.
            (_, Some("slot-saves")) => "Saves",
            (_, Some("slot-states")) => "States",
            _ => continue,
        };
        add(text(&f, "sub_path"), dir);
        if folders.iter().all(|h: &HubFolder| h.dir != dir) {
            folders.push(HubFolder {
                id: text(&f, "folder_id"),
                label: text(&f, "label"),
                dir,
            });
        }
    }
    let mut roots = list("direct_roots");
    roots.push(Json::Null);
    for r in roots {
        let base = text(&r, "sub_path");
        let (saves, states) = layout(&text(&r, "app"));
        add(format!("{base}/{saves}"), "Saves");
        add(format!("{base}/{states}"), "States");
    }
    let name = text(j, "hub_name");
    Plan {
        mode: text(j, "sync_mode"),
        conflicts: j.get("open_conflicts").as_num().unwrap_or(0.0) as usize,
        dirs,
        peer: HubPeer {
            id: text(j, "hub_syncthing_id"),
            name: if name.is_empty() {
                "SaveHub".into()
            } else {
                name
            },
            host: host.to_string(),
            folders,
            leave: list("remove_folders")
                .iter()
                .map(|f| text(f, "folder_id"))
                .filter(|id| !id.is_empty())
                .collect(),
        },
    }
}

/// `Saves/mGBA/x.srm` on the card as SaveHub's `saves/mGBA/x.srm`.
fn to_remote(dirs: &Dirs, local: &str) -> Option<String> {
    dirs.iter()
        .find_map(|(r, l)| Some(format!("{r}/{}", local.strip_prefix(l)?.strip_prefix('/')?)))
}

/// The other way round. None for anything outside Saves and States, or that slot would not
/// send itself, so nothing SaveHub names can land elsewhere on the card.
fn to_local(dirs: &Dirs, remote: &str) -> Option<String> {
    let (rest, dir) = dirs
        .iter()
        .find_map(|(r, l)| Some((remote.strip_prefix(r.as_str())?.strip_prefix('/')?, l)))?;
    let parts: Vec<&str> = rest.split('/').collect();
    let (file, folders) = parts.split_last()?;
    (syncs_file(file) && folders.iter().all(|f| plain_name(f))).then(|| format!("{dir}/{rest}"))
}

/// A name slot's card can hold and slot does not keep to itself.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

fn syncs_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    plain_name(name)
        && !lower.contains(".sync-conflict-")
        && ![".tmp", ".cfg", ".opt", ".log", ".bak", ".lpl"]
            .iter()
            .any(|e| lower.ends_with(e))
}

// ------------------------------------------------------------------------------------------
// What last matched

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Entry {
    size: u64,
    /// The file's modified time in FAT's two-second steps. Zero when it was written too
    /// recently for an equal time to prove it has not changed since.
    time: u64,
    sha: String,
    /// The version both sides last had.
    base: String,
    /// The version here that SaveHub has set aside as a conflict.
    held: String,
}

/// Keyed by path on the card.
type Entries = BTreeMap<String, Entry>;

fn state_path(root: &Path) -> PathBuf {
    root.join("Config").join("savehub").join("synced.txt")
}

/// Empty if the file is for another device, whose history says nothing about this one.
fn load(root: &Path, device: &str) -> Entries {
    let text = std::fs::read_to_string(state_path(root)).unwrap_or_default();
    let mut lines = text.lines();
    if lines.next().and_then(|l| l.strip_prefix("device=")) != Some(device) {
        return Entries::new();
    }
    lines
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((
                Entry {
                    size: f.next()?.parse().ok()?,
                    time: f.next()?.parse().ok()?,
                    sha: f.next()?.into(),
                    base: f.next()?.into(),
                    held: f.next()?.into(),
                },
                f.next()?.to_string(),
            ))
        })
        .map(|(e, path)| (path, e))
        .collect()
}

fn save(root: &Path, device: &str, entries: &Entries) -> std::io::Result<()> {
    let mut text = format!("device={device}\n");
    for (path, e) in entries {
        text += &format!(
            "{}\t{}\t{}\t{}\t{}\t{path}\n",
            e.size, e.time, e.sha, e.base, e.held
        );
    }
    let path = state_path(root);
    if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_file_name(".synced.txt.tmp");
    write_through(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, &path)
}

fn write_through(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    std::io::Write::write_all(&mut f, data)?;
    f.sync_all()
}

fn since_epoch(t: SystemTime) -> Duration {
    t.duration_since(UNIX_EPOCH).unwrap_or_default()
}

fn stamp(meta: &std::fs::Metadata) -> u64 {
    since_epoch(meta.modified().unwrap_or(UNIX_EPOCH)).as_secs() / 2
}

/// Lists the files under `dir` that sync, as paths on the card.
fn walk(root: &Path, dir: &str, out: &mut Vec<(String, std::fs::Metadata)>) {
    let Ok(list) = std::fs::read_dir(root.join(dir)) else {
        return;
    };
    for item in list.flatten() {
        let (Ok(name), Ok(meta)) = (item.file_name().into_string(), item.metadata()) else {
            continue;
        };
        let path = format!("{dir}/{name}");
        if meta.is_dir() && plain_name(&name) {
            walk(root, &path, out);
        } else if meta.is_file() && syncs_file(&name) && (1..=MAX_FILE).contains(&meta.len()) {
            out.push((path, meta));
        }
    }
}

/// Brings `entries` up to date with the card and returns the paths present. Only files whose
/// size or time changed are read.
fn scan(root: &Path, entries: &mut Entries, stop: &AtomicBool) -> Result<Vec<String>, HubError> {
    let mut files = Vec::new();
    for dir in ["Saves", "States"] {
        walk(root, dir, &mut files);
    }
    let mut present = Vec::new();
    for (path, meta) in files {
        if stop.load(Ordering::Relaxed) {
            return Err(HubError::Stopped);
        }
        let e = entries.entry(path.clone()).or_default();
        let time = stamp(&meta);
        if e.sha.is_empty() || time == 0 || e.time != time || e.size != meta.len() {
            // Left alone altogether rather than taken for deleted.
            let data = std::fs::read(root.join(&path))
                .map_err(|_| HubError::Said("Could not read a save".into()))?;
            note(e, &data, time);
        }
        present.push(path);
    }
    Ok(present)
}

fn note(e: &mut Entry, data: &[u8], time: u64) {
    let now = since_epoch(SystemTime::now()).as_secs() / 2;
    e.size = data.len() as u64;
    e.sha = sha256::hex(data);
    e.time = if time + 1 < now { time } else { 0 };
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Same,
    Send,
    Receive,
    /// Leave both alone: a conflict to be settled, or a file deleted here.
    Leave,
}

/// `here` is None for a file that is not on the card. `open` is whether the version here may
/// still be waiting in SaveHub for a choice.
fn step(here: Option<&Entry>, base: &str, there: Option<&str>, open: bool) -> Step {
    match (here, there) {
        (None, None) => Step::Leave,
        // Deleted here since the two matched. Bringing it back would be a surprise.
        (None, Some(r)) if r == base => Step::Leave,
        (None, Some(_)) => Step::Receive,
        (Some(_), None) => Step::Send,
        (Some(e), Some(r)) if e.sha == r => Step::Same,
        // SaveHub has this version already. Once it is settled, whatever SaveHub then has
        // is what the person chose.
        (Some(e), Some(_)) if e.held == e.sha => match open {
            true => Step::Leave,
            false => Step::Receive,
        },
        (Some(e), Some(_)) if e.sha == base => Step::Receive,
        // Only this side changed, or both did, which SaveHub tells from the base it is sent.
        (Some(_), Some(_)) => Step::Send,
    }
}

// ------------------------------------------------------------------------------------------
// The real thing

/// One of SaveHub's files.
struct Remote {
    path: String,
    sha: String,
    /// Versions of it set aside until the person chooses. None from a SaveHub too old to say.
    waiting: Option<Vec<String>>,
}

/// The last answer to a GET, sent again only when it has changed.
#[derive(Default)]
struct Cached {
    path: String,
    token: String,
    etag: String,
    json: Json,
}

#[derive(Default)]
pub struct HttpHub {
    plan: Mutex<Cached>,
    files: Mutex<Cached>,
}

fn said(r: &http::Raw) -> HubError {
    if r.status == 401 {
        return HubError::NotPaired;
    }
    let text = r
        .json()
        .and_then(|j| j.get("error").as_str().map(str::to_string));
    HubError::Said(text.unwrap_or_else(|| format!("SaveHub answered {}", r.status)))
}

impl HttpHub {
    pub fn new() -> HttpHub {
        HttpHub::default()
    }

    fn call(
        &self,
        (address, token): (&str, &str),
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Result<http::Raw, HubError> {
        let (host, port) = parse_address(address).ok_or(HubError::Unreachable)?;
        let bearer = format!("Bearer {token}");
        let mut headers = extra.to_vec();
        if !token.is_empty() {
            headers.push(("Authorization", &bearer));
        }
        Ok(http::exchange(
            (&host, port),
            method,
            path,
            &headers,
            body,
            LIMIT,
        )?)
    }

    fn send_json(
        &self,
        to: (&str, &str),
        method: &str,
        path: &str,
        body: &str,
    ) -> Result<http::Raw, HubError> {
        let kind = [("Content-Type", "application/json")];
        self.call(to, method, path, &kind, body.as_bytes())
    }

    fn get_cached(&self, slot: &Mutex<Cached>, link: &Link, path: &str) -> Result<Json, HubError> {
        let mut c = slot.lock().unwrap_or_else(|p| p.into_inner());
        let whole = format!("{}{path}", link.address);
        if c.path != whole || c.token != link.token {
            *c = Cached {
                path: whole,
                token: link.token.clone(),
                ..Cached::default()
            };
        }
        let etag = c.etag.clone();
        let tagged = [("If-None-Match", etag.as_str())];
        let known = &tagged[..usize::from(!etag.is_empty())];
        let r = self.call(link.to(), "GET", path, known, b"")?;
        if r.status != 304 {
            if !r.ok() {
                return Err(said(&r));
            }
            c.json = r.json().ok_or(HubError::Unreachable)?;
            c.etag = r.header("etag").unwrap_or_default().to_string();
        }
        Ok(c.json.clone())
    }

    /// Sends one file. True if SaveHub set it aside as a conflict.
    fn send(
        &self,
        link: &Link,
        run: &Run,
        e: &mut Entry,
        path: &str,
        remote: &str,
    ) -> Result<bool, HubError> {
        let file = run.root.join(path);
        let gone = |_| HubError::Said("Could not read a save".into());
        let time = std::fs::metadata(&file)
            .and_then(|m| m.modified())
            .map_err(gone)?;
        let data = std::fs::read(&file).map_err(gone)?;
        note(e, &data, since_epoch(time).as_secs() / 2);
        let mut url = format!(
            "/api/companion/file?path={}&mtime={}",
            http::escape(remote),
            since_epoch(time).as_secs()
        );
        if !e.base.is_empty() {
            url += &format!("&base_sha256={}", e.base);
        }
        let kind = [("Content-Type", "application/octet-stream")];
        let r = self.call(link.to(), "PUT", &url, &kind, &data)?;
        match r.status {
            409 => e.held = e.sha.clone(),
            _ if r.ok() => {
                e.base = e.sha.clone();
                e.held.clear();
            }
            _ => return Err(said(&r)),
        }
        Ok(r.status == 409)
    }

    fn receive(
        &self,
        link: &Link,
        run: &Run,
        e: &mut Entry,
        path: &str,
        remote: &str,
    ) -> Result<(), HubError> {
        let url = format!("/api/companion/file?path={}", http::escape(remote));
        let r = self.call(link.to(), "GET", &url, &[], b"")?;
        if !r.ok() {
            return Err(said(&r));
        }
        let sha = sha256::hex(&r.body);
        if r.body.is_empty() || r.header("x-savehub-sha256").is_some_and(|s| s != sha) {
            return Err(HubError::Said("A save arrived damaged".into()));
        }
        let mtime = r
            .header("x-savehub-mtime")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0u64);
        let file = run.root.join(path);
        let put = |_: std::io::Error| HubError::Said("Could not write a save".into());
        let dir = file.parent().ok_or(HubError::Stopped)?;
        std::fs::create_dir_all(dir).map_err(put)?;
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        // slot and Syncthing both know to leave `.*.tmp` alone.
        let tmp = dir.join(format!(".{name}.hub.tmp"));
        let written = write_through(&tmp, &r.body).and_then(|()| {
            if mtime == 0 {
                return Ok(());
            }
            // slot loads the newest state, so the time it was really made matters.
            std::fs::File::options()
                .write(true)
                .open(&tmp)?
                .set_modified(UNIX_EPOCH + Duration::from_secs(mtime))
        });
        if let Err(err) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(put(err));
        }
        let placed = run.gate.pass(|| {
            // Still the version that was compared, or still absent.
            let same = match std::fs::read(&file) {
                Ok(now) => sha256::hex(&now) == e.sha,
                Err(err) => err.kind() == std::io::ErrorKind::NotFound,
            };
            match same && !run.stop.load(Ordering::Relaxed) {
                true => std::fs::rename(&tmp, &file).map(|()| true),
                false => Ok(false),
            }
        });
        if !matches!(placed, Some(Ok(true))) {
            let _ = std::fs::remove_file(&tmp);
        }
        match placed {
            Some(Ok(true)) => {}
            Some(Err(err)) => return Err(put(err)),
            _ => return Err(HubError::Stopped),
        }
        let time = std::fs::metadata(&file).map(|m| stamp(&m)).unwrap_or(0);
        note(e, &r.body, time);
        e.base = sha;
        e.held.clear();
        Ok(())
    }

    /// SaveHub's files that belong on the card, by the card's path.
    fn listing(&self, link: &Link, dirs: &Dirs) -> Result<BTreeMap<String, Remote>, HubError> {
        let list = self.get_cached(&self.files, link, "/api/companion/files")?;
        let mut out = BTreeMap::new();
        for f in list.get("files").as_array().unwrap_or(&[]) {
            let (Some(rel), Some(sha)) = (f.get("rel_path").as_str(), f.get("sha256").as_str())
            else {
                continue;
            };
            let size = f.get("size").as_num().unwrap_or(0.0);
            if let (Some(local), true) = (to_local(dirs, rel), size > 0.0) {
                let waiting = f.get("conflicts").as_array().map(|list| {
                    let hashes = list.iter().filter_map(Json::as_str);
                    hashes.map(str::to_ascii_lowercase).collect()
                });
                out.insert(
                    local,
                    Remote {
                        path: rel.to_string(),
                        sha: sha.to_ascii_lowercase(),
                        waiting,
                    },
                );
            }
        }
        Ok(out)
    }

    fn transfer(
        &self,
        link: &Link,
        run: &Run,
        plan: &Plan,
        entries: &mut Entries,
        out: &mut Synced,
    ) -> Result<(), HubError> {
        let here = scan(&run.root, entries, &run.stop)?;
        let there = match run.send_only {
            true => BTreeMap::new(),
            false => self.listing(link, &plan.dirs)?,
        };
        let present: HashSet<&String> = here.iter().collect();
        if !run.send_only {
            // Forget files that are on neither side.
            entries.retain(|p, _| present.contains(p) || there.contains_key(p));
        }
        // The card does not tell `X.srm` from `x.srm`, so SaveHub's other spelling of a file
        // that is already here must not replace it.
        let spelled: HashSet<String> = here.iter().map(|p| p.to_lowercase()).collect();
        let mut paths: Vec<&String> = here.iter().chain(there.keys()).collect();
        paths.sort();
        paths.dedup();
        for path in paths {
            if run.stop.load(Ordering::Relaxed) {
                return Err(HubError::Stopped);
            }
            let is_here = present.contains(path);
            if !is_here && spelled.contains(&path.to_lowercase()) {
                continue;
            }
            let e = entries.entry(path.clone()).or_default();
            if !is_here {
                e.sha.clear();
            }
            let remote = there.get(path);
            let waiting = remote.and_then(|r| r.waiting.as_ref());
            if is_here && waiting.is_some_and(|w| w.contains(&e.sha)) {
                e.held = e.sha.clone();
            }
            let what = match run.send_only {
                true if e.sha == e.base || e.sha == e.held => Step::Leave,
                true => Step::Send,
                false => step(
                    is_here.then_some(&*e),
                    &e.base,
                    remote.map(|r| r.sha.as_str()),
                    // Not knowing, keep what is here.
                    waiting.is_none_or(|w| w.contains(&e.sha)),
                ),
            };
            let done = match (what, remote) {
                (Step::Same, _) => {
                    e.base = e.sha.clone();
                    e.held.clear();
                    continue;
                }
                (Step::Send, _) => {
                    let Some(rel) = to_remote(&plan.dirs, path) else {
                        continue;
                    };
                    self.send(link, run, e, path, &rel).map(|conflict| {
                        out.sent += usize::from(!conflict);
                        out.conflicts += usize::from(conflict);
                    })
                }
                (Step::Receive, Some(r)) => self
                    .receive(link, run, e, path, &r.path)
                    .map(|()| out.received += 1),
                _ => continue,
            };
            match done {
                Ok(()) => {}
                // One file SaveHub will not take should not hold up the rest.
                Err(HubError::Said(why)) => {
                    eprintln!("slot-net: savehub: {path}: {why}");
                    out.refused += 1;
                    out.reason.get_or_insert(why);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

impl Link {
    fn to(&self) -> (&str, &str) {
        (&self.address, &self.token)
    }
}

impl Hub for HttpHub {
    fn find(&self, hosts: &[String]) -> Option<String> {
        hosts.iter().find_map(|h| {
            let r = http::exchange(
                (h, PORT),
                "GET",
                "/api/health",
                &[],
                b"",
                Duration::from_millis(1500),
            );
            // Without Syncthing SaveHub calls itself degraded, but it is still SaveHub.
            r.ok()?.json()?.get("sqlite").as_str()?;
            Some(format!("{h}:{PORT}"))
        })
    }

    fn pair(&self, address: &str, code: &str, who: &Who) -> Result<Paired, HubError> {
        let body = format!(
            r#"{{"code":{},"model":{},"os":"linux","os_version":"BaseOS","syncthing_device_id":{},"sync_mode":{}}}"#,
            quote(code),
            quote(&who.model),
            quote(who.syncthing_id.as_deref().unwrap_or("")),
            quote(mode(who.direct)),
        );
        let r = self.send_json((address, ""), "POST", "/api/companion/pair", &body)?;
        if r.status == 401 {
            return Err(HubError::Said("Wrong or expired code".into()));
        }
        if !r.ok() {
            return Err(match said(&r) {
                HubError::Said(s) if s.contains("is not the device") => {
                    HubError::Said("Code is for another device".into())
                }
                e => e,
            });
        }
        let odd = || HubError::Said("Not a SaveHub address".into());
        let j = r.json().ok_or_else(odd)?;
        match (j.get("token").as_str(), j.get("device_id").as_str()) {
            (Some(t), Some(d)) if !t.is_empty() => Ok(Paired {
                token: t.into(),
                device: d.into(),
            }),
            _ => Err(odd()),
        }
    }

    fn sync(&self, link: &Link, run: &Run) -> Result<Synced, HubError> {
        let j = match run.send_only {
            // Turning off: there is time for the saves, not for asking again.
            true => {
                let known = self.plan.lock().unwrap_or_else(|p| p.into_inner());
                if known.token != link.token {
                    return Ok(Synced::default());
                }
                known.json.clone()
            }
            false => self.get_cached(&self.plan, link, "/api/companion/plan")?,
        };
        let host = parse_address(&link.address)
            .map(|(h, _)| h)
            .unwrap_or_default();
        let plan = plan_of(&j, &host);
        let want = mode(run.who.direct);
        if plan.mode != want && !run.send_only {
            let body = format!("{{\"sync_mode\":\"{want}\"}}");
            let r = self.send_json(link.to(), "PUT", "/api/companion/mode", &body)?;
            if !r.ok() {
                return Err(said(&r));
            }
        }
        let mut out = Synced {
            conflicts: plan.conflicts,
            ..Synced::default()
        };
        if !run.who.direct {
            out.peer = Some(plan.peer);
            return Ok(out);
        }
        let mut entries = load(&run.root, &link.device);
        let done = self.transfer(link, run, &plan, &mut entries, &mut out);
        // Whatever did get through is worth remembering, however the rest went.
        if let Err(e) = save(&run.root, &link.device, &entries) {
            eprintln!("slot-net: savehub: synced.txt: {e}");
        }
        done.map(|()| out)
    }

    fn report(&self, link: &Link, who: &Who, peer: &HubPeer) {
        let folders: Vec<String> = peer
            .folders
            .iter()
            .map(|f| {
                format!(
                    r#"{{"id":{},"label":{},"path":{}}}"#,
                    quote(&f.id),
                    quote(&f.label),
                    quote(f.dir)
                )
            })
            .collect();
        let body = format!(
            r#"{{"installed_packages":[],"local_folders":[{}],"log":[],"model":{},"os_version":"BaseOS","sync_mode":{}}}"#,
            folders.join(","),
            quote(&who.model),
            quote(mode(who.direct)),
        );
        let _ = self.send_json(link.to(), "POST", "/api/companion/report", &body);
    }

    fn unpair(&self, link: &Link) {
        let path = format!("/api/devices/{}/companion", http::escape(&link.device));
        let _ = self.call(link.to(), "DELETE", &path, &[], b"");
    }
}

fn mode(direct: bool) -> &'static str {
    if direct {
        "direct"
    } else {
        "syncthing"
    }
}

// ------------------------------------------------------------------------------------------
// The pretend one

pub const SIM_HUB_ID: &str = "HUBHUB1-BONSGYC-YLTMRWG-C43ENR5-QXGZDMM-FZWI3DP-BONSGYY-LTMRWAD";
pub const SIM_CODE: &str = "123456";

/// Stands in for SaveHub on the host build. It pairs with the code 123456.
pub struct SimHub;

impl Hub for SimHub {
    fn find(&self, hosts: &[String]) -> Option<String> {
        hosts.first().map(|h| format!("{h}:{PORT}"))
    }

    fn pair(&self, _address: &str, code: &str, _who: &Who) -> Result<Paired, HubError> {
        std::thread::sleep(Duration::from_millis(300));
        match code {
            SIM_CODE => Ok(Paired {
                token: "sim-token".into(),
                device: "rg35xxh".into(),
            }),
            _ => Err(HubError::Said("Wrong or expired code".into())),
        }
    }

    fn sync(&self, _link: &Link, run: &Run) -> Result<Synced, HubError> {
        std::thread::sleep(Duration::from_millis(300));
        Ok(Synced {
            peer: (!run.who.direct).then(|| HubPeer {
                id: SIM_HUB_ID.into(),
                name: "SaveHub".into(),
                host: "192.168.1.10".into(),
                folders: vec![HubFolder {
                    id: "slot-saves".into(),
                    label: "slot Saves".into(),
                    dir: "Saves",
                }],
                leave: Vec::new(),
            }),
            ..Synced::default()
        })
    }

    fn report(&self, _link: &Link, _who: &Who, _peer: &HubPeer) {}

    fn unpair(&self, _link: &Link) {}
}

#[cfg(test)]
#[path = "savehub_tests.rs"]
mod tests;
