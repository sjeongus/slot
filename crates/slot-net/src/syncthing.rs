//! Running Syncthing next to slot and steering it through its REST API.
//!
//! Its keys and config live on the card in `Config/syncthing`, so the handheld keeps its
//! device ID when the card moves or BaseOS is reflashed. The database is only an index and
//! is rebuilt if lost, so it goes on BaseOS's ext4 `/data` partition when there is one,
//! where SQLite is happier than on FAT32.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::http;
use crate::json::{quote, Json};

pub const GUI_PORT: u16 = 8384;
pub const GUI_USER: &str = "slot";

/// The folders slot offers to Syncthing: (folder ID, label, directory under the card).
pub const FOLDERS: [(&str, &str, &str); 2] = [
    ("slot-saves", "slot Saves", "Saves"),
    ("slot-states", "slot States", "States"),
];

/// slot writes through `.<name>.<pid>.<seq>.tmp` and renames; Syncthing should never send those.
pub const STIGNORE: &str =
    "// Written by slot. Temporary files from atomic writes, and slot's own\n\
// bookkeeping for RetroArch-layout states, which only this device needs.\n\
(?d).*.tmp\n(?d)*.tmp\n/.slot\n";

/// What slot wrote before; replaced with [`STIGNORE`]. Anything else is the person's own.
const OLD_STIGNORE: &str =
    "// Written by slot. Temporary files from atomic writes.\n(?d).*.tmp\n(?d)*.tmp\n";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncPoll {
    /// Other devices currently connected.
    pub devices: usize,
    /// Any of slot's folders scanning or pulling.
    pub busy: bool,
    pub error: Option<String>,
    /// The IDs of the connected devices.
    pub connected: Vec<String>,
}

/// SaveHub's side of a Syncthing connection, from its plan for this device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HubPeer {
    pub id: String,
    pub name: String,
    /// Where SaveHub answers; its Syncthing is most likely there too.
    pub host: String,
    pub folders: Vec<HubFolder>,
    /// Folders SaveHub has replaced with its own. The files stay.
    pub leave: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubFolder {
    pub id: String,
    pub label: String,
    /// `Saves` or `States`.
    pub dir: &'static str,
}

pub trait SyncEngine: Send {
    /// The binary is on the card.
    fn available(&self) -> bool;
    fn start(&mut self) -> Result<(), String>;
    /// The process is still alive.
    fn alive(&mut self) -> bool;
    /// The REST API answers.
    fn ready(&mut self) -> bool;
    fn device_id(&mut self) -> Option<String>;
    fn ensure_folders(&mut self) -> Result<(), String>;
    fn set_paused(&mut self, paused: bool) -> Result<(), String>;
    fn scan(&mut self);
    fn poll(&mut self) -> Option<SyncPoll>;
    /// Local network addresses of the other devices, where SaveHub might be answering.
    fn peers(&mut self) -> Vec<String>;
    /// Shares Saves and States with SaveHub under the folder IDs it expects. True if anything
    /// had to change.
    fn link_hub(&mut self, hub: &HubPeer, paused: bool) -> Result<bool, String>;
    fn stop(&mut self);
}

pub struct Paths {
    pub binary: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub card: PathBuf,
    pub log: PathBuf,
    /// Where the binary is copied if the card will not let it run in place. BaseOS's /run is
    /// a 32 MB tmpfs, too small for Syncthing, so this is under /tmp (256 MB).
    pub run: PathBuf,
}

impl Paths {
    pub fn on_card(card: &Path, scratch: &Path) -> Paths {
        let config = card.join("Config").join("syncthing");
        let data = data_dir().unwrap_or_else(|| config.clone());
        Paths {
            binary: card.join("System").join("bin").join("syncthing"),
            config,
            data,
            card: card.to_path_buf(),
            log: card.join("Logs").join("syncthing.log"),
            run: scratch.to_path_buf(),
        }
    }
}

/// BaseOS mounts its ext4 p6 at /data, or a tmpfs there if that fails. The index only goes
/// there when it is the real partition, so it survives a restart.
fn data_dir() -> Option<PathBuf> {
    let base = Path::new("/data");
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    if !mounts
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some("/data") && l.contains(" ext4 "))
    {
        return None;
    }
    let dir = base.join("slot").join("syncthing");
    std::fs::create_dir_all(&dir).ok()?;
    let probe = dir.join(".probe");
    std::fs::write(&probe, b"").ok()?;
    let _ = std::fs::remove_file(probe);
    Some(dir)
}

pub struct Syncthing {
    paths: Paths,
    api_key: String,
    password: String,
    child: Option<Child>,
    addr: SocketAddr,
    device_id: Option<String>,
    folders_ready: bool,
    /// Every folder kept in Saves or States: slot's own, and any SaveHub asked for.
    ids: Vec<String>,
}

impl Syncthing {
    pub fn new(paths: Paths, api_key: &str, password: &str) -> Syncthing {
        Syncthing {
            paths,
            api_key: api_key.to_string(),
            password: password.to_string(),
            child: None,
            addr: SocketAddr::from(([127, 0, 0, 1], GUI_PORT)),
            device_id: None,
            folders_ready: false,
            ids: FOLDERS.iter().map(|(id, ..)| id.to_string()).collect(),
        }
    }

    fn list(&self, what: &str) -> Result<Vec<Json>, String> {
        self.rest("GET", &format!("/rest/config/{what}"), None)
            .and_then(|r| r.json())
            .and_then(|j| j.as_array().map(<[Json]>::to_vec))
            .ok_or_else(|| format!("Syncthing did not list its {what}"))
    }

    /// Sends a config change, naming `what` if it is refused.
    fn change(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        what: &str,
    ) -> Result<(), String> {
        match self.rest(method, path, body) {
            Some(r) if r.ok() => Ok(()),
            Some(r) => Err(format!("{what}: {} {}", r.status, r.body.trim())),
            None => Err(format!("{what}: no answer")),
        }
    }

    /// Whether a folder from Syncthing's config is the card's `dir`.
    fn is_dir(&self, folder: &Json, dir: &str) -> bool {
        let clean = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_string();
        folder.get("path").as_str().map(clean)
            == Some(clean(&self.paths.card.join(dir).to_string_lossy()))
    }

    fn note_ids(&mut self, folders: &[Json]) {
        self.ids = folders
            .iter()
            .filter(|f| FOLDERS.iter().any(|(_, _, dir)| self.is_dir(f, dir)))
            .filter_map(|f| f.get("id").as_str().map(str::to_string))
            .collect();
    }

    fn rest(&self, method: &str, path: &str, body: Option<&str>) -> Option<http::Response> {
        http::request(
            self.addr,
            method,
            path,
            &self.api_key,
            body,
            Duration::from_secs(3),
        )
        .ok()
    }

    fn command(&self, binary: &Path) -> Command {
        let mut c = Command::new(binary);
        c.env("HOME", &self.paths.card)
            .env("STNODEFAULTFOLDER", "1")
            .env("STNOUPGRADE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    /// Writes keys and a config the first time, with the web UI behind a password.
    fn generate(&self, binary: &Path) -> Result<(), String> {
        if self.paths.config.join("config.xml").exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.paths.config).map_err(|e| e.to_string())?;
        let mut child = self
            .command(binary)
            .arg("generate")
            .arg(format!("--config={}", self.paths.config.display()))
            .arg(format!("--data={}", self.paths.data.display()))
            .arg(format!("--gui-user={GUI_USER}"))
            .arg("--gui-password=-")
            .arg("--no-port-probing")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("syncthing generate: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(self.password.as_bytes());
        }
        match wait_for(&mut child, Duration::from_secs(60)) {
            Some(s) if s.success() => Ok(()),
            Some(s) => Err(format!("syncthing generate exited {s}")),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                Err("syncthing generate took too long".into())
            }
        }
    }

    fn runnable(&self) -> Result<PathBuf, String> {
        runnable(&self.paths.binary, &self.paths.run)
    }
}

/// The card may be mounted without exec permission; a copy under `run` always runs.
pub fn runnable(bin: &Path, run: &Path) -> Result<PathBuf, String> {
    if probe(bin) {
        return Ok(bin.to_path_buf());
    }
    let name = bin.file_name().ok_or("no binary name")?;
    let copy = run.join(name);
    let fresh = match (std::fs::metadata(bin), std::fs::metadata(&copy)) {
        (Ok(a), Ok(b)) => a.len() == b.len(),
        _ => false,
    };
    if !fresh {
        std::fs::create_dir_all(run).map_err(|e| e.to_string())?;
        std::fs::copy(bin, &copy).map_err(|e| format!("copy {}: {e}", name.to_string_lossy()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755));
    }
    Ok(copy)
}

fn probe(bin: &Path) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn wait_for(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let until = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => return None,
        }
    }
}

pub fn folder_json(id: &str, label: &str, path: &Path, versioned: bool, paused: bool) -> String {
    let versioning = if versioned {
        r#","versioning":{"type":"simple","params":{"keep":"5","cleanoutDays":"60"}}"#
    } else {
        ""
    };
    format!(
        r#"{{"id":{},"label":{},"path":{},"type":"sendreceive","fsWatcherEnabled":true,"fsWatcherDelayS":5,"rescanIntervalS":3600,"paused":{paused}{versioning}}}"#,
        quote(id),
        quote(label),
        quote(&path.to_string_lossy()),
    )
}

#[cfg(target_os = "linux")]
extern "C" {
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
}

impl SyncEngine for Syncthing {
    fn available(&self) -> bool {
        self.paths.binary.is_file()
    }

    fn start(&mut self) -> Result<(), String> {
        if self.alive() {
            return Ok(());
        }
        let bin = self.runnable()?;
        self.generate(&bin)?;
        if let Some(dir) = self.paths.log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let child = self
            .command(&bin)
            .arg("serve")
            .arg(format!("--config={}", self.paths.config.display()))
            .arg(format!("--data={}", self.paths.data.display()))
            .arg(format!("--gui-address=http://0.0.0.0:{GUI_PORT}"))
            .arg(format!("--gui-apikey={}", self.api_key))
            .arg("--no-browser")
            .arg("--no-restart")
            .arg("--no-upgrade")
            .arg(format!("--log-file={}", self.paths.log.display()))
            .arg("--log-max-size=1048576")
            .arg("--log-max-old-files=1")
            .spawn()
            .map_err(|e| format!("syncthing: {e}"))?;
        #[cfg(target_os = "linux")]
        // SAFETY: PRIO_PROCESS (0) on a pid we just spawned; failure only leaves it at nice 0.
        // Games come first; Syncthing gets what is left over.
        unsafe {
            setpriority(0, child.id(), 10);
        }
        self.child = Some(child);
        self.folders_ready = false;
        Ok(())
    }

    fn alive(&mut self) -> bool {
        match self.child.as_mut().map(|c| c.try_wait()) {
            Some(Ok(None)) => true,
            Some(_) => {
                self.child = None;
                false
            }
            None => false,
        }
    }

    fn ready(&mut self) -> bool {
        self.rest("GET", "/rest/system/ping", None)
            .is_some_and(|r| r.ok())
    }

    fn device_id(&mut self) -> Option<String> {
        if self.device_id.is_none() {
            self.device_id = self
                .rest("GET", "/rest/system/status", None)
                .and_then(|r| r.json())
                .and_then(|j| j.get("myID").as_str().map(str::to_string));
        }
        self.device_id.clone()
    }

    fn ensure_folders(&mut self) -> Result<(), String> {
        if self.folders_ready {
            return Ok(());
        }
        let have = self.list("folders")?;
        for (id, label, dir) in FOLDERS {
            let path = self.paths.card.join(dir);
            let _ = std::fs::create_dir_all(&path);
            let ignore = path.join(".stignore");
            let current = std::fs::read_to_string(&ignore).ok();
            if current.is_none() || current.as_deref() == Some(OLD_STIGNORE) {
                let _ = std::fs::write(&ignore, STIGNORE);
            }
            // A folder SaveHub asked for may already look after this directory.
            if have
                .iter()
                .any(|f| f.get("id").as_str() == Some(id) || self.is_dir(f, dir))
            {
                continue;
            }
            let body = folder_json(id, label, &path, id == "slot-saves", false);
            self.change(
                "POST",
                "/rest/config/folders",
                Some(&body),
                &format!("adding {label}"),
            )?;
        }
        let now = self.list("folders")?;
        self.note_ids(&now);
        self.folders_ready = true;
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        let body = format!("{{\"paused\":{paused}}}");
        for id in &self.ids {
            let path = format!("/rest/config/folders/{}", http::escape(id));
            self.change("PATCH", &path, Some(&body), id)?;
        }
        Ok(())
    }

    fn scan(&mut self) {
        for id in &self.ids {
            let id = http::escape(id);
            let _ = self.rest("POST", &format!("/rest/db/scan?folder={id}"), None);
        }
    }

    fn poll(&mut self) -> Option<SyncPoll> {
        let conns = self.rest("GET", "/rest/system/connections", None)?.json()?;
        let connected: Vec<String> = conns
            .get("connections")
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(_, c)| c.get("connected").as_bool() == Some(true))
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut poll = SyncPoll {
            devices: connected.len(),
            connected,
            ..SyncPoll::default()
        };
        for id in &self.ids {
            let id = http::escape(id);
            let Some(s) = self
                .rest("GET", &format!("/rest/db/status?folder={id}"), None)
                .and_then(|r| r.json())
            else {
                continue;
            };
            match s.get("state").as_str().unwrap_or("") {
                "scanning" | "syncing" | "sync-preparing" | "scan-waiting" | "sync-waiting" => {
                    poll.busy = true
                }
                "error" => {
                    poll.error = Some(s.get("error").as_str().unwrap_or("error").to_string())
                }
                _ => {}
            }
        }
        Some(poll)
    }

    fn peers(&mut self) -> Vec<String> {
        let ask = |path: &str| self.rest("GET", path, None).and_then(|r| r.json());
        let mut found: Vec<String> = Vec::new();
        // The addresses in use come first, then the others the same devices announce.
        let conns = ask("/rest/system/connections").unwrap_or(Json::Null);
        let live: Vec<(&String, &Json)> = conns
            .get("connections")
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(_, c)| c.get("connected").as_bool() == Some(true))
                    .collect()
            })
            .unwrap_or_default();
        for (_, c) in &live {
            let relayed = c.get("type").as_str().is_some_and(|t| t.contains("relay"));
            if !relayed {
                found.extend(c.get("address").as_str().and_then(local_host));
            }
        }
        if let Some(seen) = ask("/rest/system/discovery") {
            for (id, _) in &live {
                for a in seen.get(id).get("addresses").as_array().unwrap_or(&[]) {
                    found.extend(a.as_str().and_then(local_host));
                }
            }
        }
        let mut out: Vec<String> = Vec::new();
        for h in found {
            if !out.contains(&h) {
                out.push(h);
            }
        }
        out.truncate(8);
        out
    }

    fn link_hub(&mut self, hub: &HubPeer, paused: bool) -> Result<bool, String> {
        let me = self.device_id().ok_or("Syncthing did not give its ID")?;
        let mut changed = false;
        let known = self.list("devices")?;
        if !known
            .iter()
            .any(|d| d.get("deviceID").as_str() == Some(&hub.id))
        {
            let body = format!(
                r#"{{"deviceID":{},"name":{},"addresses":["dynamic",{}]}}"#,
                quote(&hub.id),
                quote(&hub.name),
                quote(&format!("tcp://{}:22000", hub.host)),
            );
            self.change(
                "POST",
                "/rest/config/devices",
                Some(&body),
                "adding SaveHub",
            )?;
            changed = true;
        }
        let drop = |id: &str| {
            let path = format!("/rest/config/folders/{}", http::escape(id));
            self.change("DELETE", &path, None, id)
        };
        let have = self.list("folders")?;
        let id_of = |f: &Json| f.get("id").as_str().unwrap_or("").to_string();
        for id in &hub.leave {
            if have.iter().any(|f| &id_of(f) == id) {
                drop(id)?;
                changed = true;
            }
        }
        for want in &hub.folders {
            if let Some(f) = have.iter().find(|f| id_of(f) == want.id) {
                let mut devices = f.get("devices").as_array().unwrap_or(&[]).to_vec();
                if !devices
                    .iter()
                    .any(|d| d.get("deviceID").as_str() == Some(&hub.id))
                {
                    devices.push(device_json(&hub.id));
                    let body = format!("{{\"devices\":{}}}", Json::Arr(devices));
                    let path = format!("/rest/config/folders/{}", http::escape(&want.id));
                    self.change("PATCH", &path, Some(&body), &want.label)?;
                    changed = true;
                }
                continue;
            }
            // slot's own folder makes way for SaveHub's, unless other devices use it.
            for f in &have {
                let mine = FOLDERS.iter().any(|(id, ..)| *id == id_of(f));
                let shared = f.get("devices").as_array().is_some_and(|d| {
                    d.iter().any(|d| {
                        let id = d.get("deviceID").as_str();
                        id != Some(&me) && id != Some(&hub.id)
                    })
                });
                if mine && !shared && self.is_dir(f, want.dir) && !hub.leave.contains(&id_of(f)) {
                    drop(&id_of(f))?;
                }
            }
            let path = self.paths.card.join(want.dir);
            let plain = folder_json(&want.id, &want.label, &path, want.dir == "Saves", paused);
            let body = format!(
                "{},\"devices\":[{}]}}",
                plain.trim_end_matches('}').to_string()
                    + if want.dir == "Saves" { "}}" } else { "" },
                device_json(&hub.id)
            );
            self.change("POST", "/rest/config/folders", Some(&body), &want.label)?;
            changed = true;
        }
        let now = self.list("folders")?;
        self.note_ids(&now);
        Ok(changed)
    }

    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = self.rest("POST", "/rest/system/shutdown", None);
        if wait_for(&mut child, Duration::from_secs(5)).is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.folders_ready = false;
    }
}

impl Drop for Syncthing {
    fn drop(&mut self) {
        self.stop();
    }
}

fn device_json(id: &str) -> Json {
    Json::Obj([("deviceID".to_string(), Json::Str(id.to_string()))].into())
}

/// The IPv4 host in a Syncthing address such as `tcp://192.168.1.10:22000`, if it is on the
/// local network or a tailnet.
fn local_host(address: &str) -> Option<String> {
    let rest = address.split_once("://").map_or(address, |(_, r)| r);
    let host = rest.rsplit_once(':').map_or(rest, |(h, _)| h);
    let ip: std::net::Ipv4Addr = host.parse().ok()?;
    let [a, b, ..] = ip.octets();
    let tailnet = a == 100 && (64..128).contains(&b);
    (ip.is_private() || tailnet).then(|| ip.to_string())
}

/// Stands in for Syncthing on the host build.
pub struct SimSync {
    started: Option<Instant>,
    pub paused: bool,
    pub scans: usize,
}

impl SimSync {
    pub fn new() -> SimSync {
        SimSync {
            started: None,
            paused: false,
            scans: 0,
        }
    }
}

impl Default for SimSync {
    fn default() -> Self {
        Self::new()
    }
}

pub const SIM_DEVICE_ID: &str = "MFZWI3D-BONSGYC-YLTMRWG-C43ENR5-QXGZDMM-FZWI3DP-BONSGYY-LTMRWAD";

impl SyncEngine for SimSync {
    fn available(&self) -> bool {
        true
    }

    fn start(&mut self) -> Result<(), String> {
        self.started.get_or_insert_with(Instant::now);
        Ok(())
    }

    fn alive(&mut self) -> bool {
        self.started.is_some()
    }

    fn ready(&mut self) -> bool {
        self.started
            .is_some_and(|t| t.elapsed() > Duration::from_millis(1500))
    }

    fn device_id(&mut self) -> Option<String> {
        self.ready().then(|| SIM_DEVICE_ID.to_string())
    }

    fn ensure_folders(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        self.paused = paused;
        Ok(())
    }

    fn scan(&mut self) {
        self.scans += 1;
    }

    fn poll(&mut self) -> Option<SyncPoll> {
        self.ready().then_some(SyncPoll {
            devices: 1,
            busy: false,
            error: None,
            connected: vec![crate::savehub::SIM_HUB_ID.into()],
        })
    }

    fn peers(&mut self) -> Vec<String> {
        vec!["192.168.1.10".into()]
    }

    fn link_hub(&mut self, _hub: &HubPeer, _paused: bool) -> Result<bool, String> {
        Ok(false)
    }

    fn stop(&mut self) {
        self.started = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Json;

    #[test]
    fn saves_are_versioned_and_states_are_not() {
        let s = Json::parse(&folder_json(
            "slot-saves",
            "x",
            Path::new("/c/Saves"),
            true,
            true,
        ))
        .unwrap();
        assert_eq!(s.get("path").as_str(), Some("/c/Saves"));
        assert_eq!(s.get("paused").as_bool(), Some(true));
        assert_eq!(s.get("versioning").get("type").as_str(), Some("simple"));
        let t = Json::parse(&folder_json(
            "slot-states",
            "x",
            Path::new("/c"),
            false,
            false,
        ))
        .unwrap();
        assert_eq!(t.get("versioning"), &Json::Null);
    }

    #[test]
    fn only_local_addresses_are_worth_asking() {
        for (address, host) in [
            ("192.168.1.10:22000", Some("192.168.1.10")),
            ("quic://10.0.0.2:22000", Some("10.0.0.2")),
            ("tcp://100.101.102.103:22000", Some("100.101.102.103")),
            ("tcp://203.0.113.9:22000", None),
            ("[fe80::1%wlan0]:22000", None),
            ("dynamic", None),
        ] {
            assert_eq!(local_host(address).as_deref(), host, "{address}");
        }
    }

    #[test]
    fn the_card_keeps_keys_and_the_binary() {
        let p = Paths::on_card(Path::new("/mnt/sdcard"), Path::new("/run/slotnet"));
        assert_eq!(p.binary, Path::new("/mnt/sdcard/System/bin/syncthing"));
        assert_eq!(p.config, Path::new("/mnt/sdcard/Config/syncthing"));
        assert_eq!(p.log, Path::new("/mnt/sdcard/Logs/syncthing.log"));
    }

    /// A well-formed ID, as the real Syncthing checks its check digits.
    const SIM_REAL_ID: &str = "P56IOI7-MZJNU2Y-IQGDREY-DM2MGTI-MGL3BXN-PQ6W5BM-TBBZ4TJ-XZWICQ2";

    /// Runs the real thing when `SLOT_TEST_SYNCTHING` names a syncthing binary for this host.
    #[test]
    fn drives_a_real_syncthing_when_one_is_given() {
        let Some(bin) = std::env::var_os("SLOT_TEST_SYNCTHING") else {
            return;
        };
        let card = crate::testdir::TestDir::new("st-card");
        let run = crate::testdir::TestDir::new("st-run");
        let paths = Paths {
            binary: PathBuf::from(bin),
            config: card.path().join("Config/syncthing"),
            data: card.path().join("Config/syncthing"),
            card: card.path().to_path_buf(),
            log: card.path().join("Logs/syncthing.log"),
            run: run.path().to_path_buf(),
        };
        let mut st = Syncthing::new(paths, "slot-test-key", "slot-test-password");
        st.addr = SocketAddr::from(([127, 0, 0, 1], GUI_PORT));
        st.start().unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while !st.ready() {
            assert!(Instant::now() < until, "syncthing never answered");
            std::thread::sleep(Duration::from_millis(200));
        }
        let id = st.device_id().unwrap();
        assert_eq!(id.len(), 63);
        st.ensure_folders().unwrap();
        assert!(card.path().join("Saves/.stignore").exists());
        st.set_paused(true).unwrap();
        st.set_paused(false).unwrap();
        st.scan();
        let poll = st.poll().unwrap();
        assert_eq!(poll.devices, 0);
        assert!(st.peers().is_empty());
        // SaveHub's folders take over from slot's own, which nothing else shares.
        let folder = |id: &str, dir| HubFolder {
            id: id.into(),
            label: id.into(),
            dir,
        };
        let hub = HubPeer {
            id: SIM_REAL_ID.into(),
            name: "SaveHub".into(),
            host: "192.168.1.10".into(),
            folders: vec![
                folder("hub-saves", "Saves"),
                folder("slot-states", "States"),
            ],
            leave: vec![],
        };
        assert!(st.link_hub(&hub, false).unwrap());
        assert_eq!(st.ids.len(), 2);
        assert!(st.ids.contains(&"hub-saves".into()) && st.ids.contains(&"slot-states".into()));
        assert!(!st.link_hub(&hub, false).unwrap(), "once is enough");
        for f in st.list("folders").unwrap() {
            assert!(f.to_string().contains(SIM_REAL_ID), "{f}");
        }
        st.folders_ready = false;
        st.ensure_folders().unwrap();
        assert_eq!(st.ids.len(), 2, "slot-saves does not come back");
        st.set_paused(true).unwrap();
        st.stop();
        assert!(!st.alive());
        let config =
            std::fs::read_to_string(card.path().join("Config/syncthing/config.xml")).unwrap();
        assert!(config.contains("hub-saves"));
        assert!(!config.contains("slot-saves"));
        assert!(config.contains("<user>slot</user>"));
    }
}
