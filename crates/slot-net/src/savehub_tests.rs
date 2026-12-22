use super::*;
use crate::testdir::TestDir;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

#[test]
fn addresses_are_forgiving_but_only_plain_http() {
    let ok = |t: &str| parse_address(t).unwrap();
    assert_eq!(ok("192.168.1.10"), ("192.168.1.10".into(), 8080));
    assert_eq!(ok(" http://nas:9000/ "), ("nas".into(), 9000));
    assert_eq!(ok("HTTP://NAS"), ("NAS".into(), 8080));
    for bad in ["", "https://nas", "nas:", "nas:0", "a b", "http://"] {
        assert_eq!(parse_address(bad), None, "{bad:?}");
    }
}

fn plan(text: &str) -> Plan {
    plan_of(&Json::parse(text).unwrap(), "nas")
}

#[test]
fn the_plan_says_where_saves_and_states_go() {
    let p = plan(
        r#"{"hub_syncthing_id":"HUB","sync_mode":"syncthing","open_conflicts":2,
        "folders":[{"folder_id":"a","label":"A","sub_path":"ra/saves","role":"saves"},
                   {"folder_id":"b","label":"B","sub_path":"ra/states","role":"states"},
                   {"folder_id":"c","label":"C","sub_path":"","role":"data"}],
        "remove_folders":[{"folder_id":"old"}]}"#,
    );
    assert_eq!(p.conflicts, 2);
    assert_eq!(p.peer.leave, ["old"]);
    let ids: Vec<_> = p
        .peer
        .folders
        .iter()
        .map(|f| (f.id.as_str(), f.dir))
        .collect();
    assert_eq!(ids, [("a", "Saves"), ("b", "States")], "never the card");
    assert_eq!(
        to_remote(&p.dirs, "Saves/mGBA/x.srm").as_deref(),
        Some("ra/saves/mGBA/x.srm")
    );
    assert_eq!(
        to_local(&p.dirs, "ra/states/mGBA/x.state").as_deref(),
        Some("States/mGBA/x.state")
    );
    let muos = plan(r#"{"direct_roots":[{"app":"muos","sub_path":""}]}"#);
    assert_eq!(
        to_remote(&muos.dirs, "Saves/mGBA/x.srm").as_deref(),
        Some("MUOS/save/file/mGBA/x.srm")
    );
    let new = plan("{}");
    assert_eq!(to_remote(&new.dirs, "Saves/a").as_deref(), Some("saves/a"));
}

#[test]
fn nothing_savehub_names_lands_outside_saves_and_states() {
    let d = plan("{}").dirs;
    for bad in [
        "saves/../Config/net.txt",
        "saves/a/../../x",
        "saves//x",
        "saves/.stignore",
        "saves/.slot/x",
        "saves/C:x",
        "saves/a\\..\\x",
        "saves/x.sync-conflict-20260101-000000-ABCDEFG.srm",
        "savesx/a",
        "roms/a.gba",
        "saves",
    ] {
        assert_eq!(to_local(&d, bad), None, "{bad}");
    }
}

#[test]
fn each_side_changing_is_told_apart() {
    let e = |sha: &str, held: &str| Entry {
        sha: sha.into(),
        held: held.into(),
        ..Entry::default()
    };
    let (mine, held) = (e("a", ""), e("a", "a"));
    assert_eq!(step(Some(&mine), "a", Some("a"), false), Step::Same);
    assert_eq!(step(Some(&mine), "a", Some("b"), false), Step::Receive);
    assert_eq!(step(Some(&mine), "b", Some("b"), false), Step::Send);
    assert_eq!(step(Some(&mine), "x", Some("b"), false), Step::Send);
    assert_eq!(step(Some(&mine), "", None, false), Step::Send);
    assert_eq!(step(None, "", Some("b"), false), Step::Receive);
    assert_eq!(step(None, "b", Some("b"), false), Step::Leave);
    assert_eq!(step(Some(&held), "x", Some("b"), true), Step::Leave);
    assert_eq!(step(Some(&held), "x", Some("b"), false), Step::Receive);
}

// ----------------------------------------------------------------------------
// A SaveHub small enough to read, answering on a real socket.

#[derive(Default)]
struct Fake {
    files: BTreeMap<String, Vec<u8>>,
    copies: Vec<Vec<u8>>,
    /// The conflict copies still waiting for a choice.
    waiting: Vec<String>,
    /// Behaves like a SaveHub from before it listed them.
    old: bool,
    log: Vec<String>,
}

struct Server {
    fake: Arc<Mutex<Fake>>,
    address: String,
}

impl Server {
    fn start() -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = l.local_addr().unwrap().to_string();
        let fake = Arc::new(Mutex::new(Fake::default()));
        let shared = fake.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                answer(c, &shared);
            }
        });
        Server { fake, address }
    }

    fn fake(&self) -> std::sync::MutexGuard<'_, Fake> {
        self.fake.lock().unwrap()
    }

    fn has(&self, path: &str, data: &[u8]) {
        self.fake().files.insert(path.into(), data.to_vec());
    }

    fn link(&self) -> Link {
        Link {
            address: self.address.clone(),
            token: "tok".into(),
            device: "rg".into(),
        }
    }
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn request(c: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = c.read(&mut buf).unwrap_or(0);
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).into_owned();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .map_or(0, |v| v.parse().unwrap());
            if raw.len() >= at + 4 + len {
                return Some((head, raw[at + 4..at + 4 + len].to_vec()));
            }
        }
        if n == 0 {
            return None;
        }
    }
}

fn answer(mut c: TcpStream, fake: &Mutex<Fake>) {
    let Some((head, body)) = request(&mut c) else {
        return;
    };
    let mut words = head.split(' ');
    let (method, url) = (words.next().unwrap(), words.next().unwrap().to_string());
    let q = |k: &str| {
        url.split_once('?')?
            .1
            .split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .map(unescape)
    };
    let mut f = fake.lock().unwrap();
    let mut extra = String::new();
    let (status, out) = match (method, url.split('?').next().unwrap()) {
        _ if !head.contains("Authorization: Bearer tok") => (401, b"{}".to_vec()),
        ("GET", "/api/companion/plan") => (
            200,
            format!(
                r#"{{"sync_mode":"direct","open_conflicts":{}}}"#,
                f.waiting.len()
            )
            .into_bytes(),
        ),
        ("GET", "/api/companion/files") => {
            let list: Vec<String> = f
                .files
                .iter()
                .map(|(p, d)| {
                    let waiting = match f.old {
                        true => String::new(),
                        false if f.waiting.is_empty() => r#","conflicts":[]"#.into(),
                        false => format!(r#","conflicts":["{}"]"#, f.waiting.join("\",\"")),
                    };
                    format!(
                        r#"{{"rel_path":{},"sha256":"{}","size":{}{waiting}}}"#,
                        quote(p),
                        sha256::hex(d),
                        d.len()
                    )
                })
                .collect();
            let body = format!(r#"{{"files":[{}]}}"#, list.join(","));
            let tag = format!("\"{}\"", &sha256::hex(body.as_bytes())[..8]);
            extra = format!("ETag: {tag}\r\n");
            match head.contains(&format!("If-None-Match: {tag}")) {
                true => (304, Vec::new()),
                false => (200, body.into_bytes()),
            }
        }
        ("GET", "/api/companion/file") => {
            let d = f.files[&q("path").unwrap()].clone();
            extra = format!(
                "X-SaveHub-SHA256: {}\r\nX-SaveHub-Mtime: 1000000000\r\n",
                sha256::hex(&d)
            );
            (200, d)
        }
        ("PUT", "/api/companion/file") => {
            let path = q("path").unwrap();
            let have = f.files.get(&path).map(|d| sha256::hex(d));
            if have.is_some() && have != q("base_sha256") && have != Some(sha256::hex(&body)) {
                f.waiting.push(sha256::hex(&body));
                f.copies.push(body);
                (409, b"{}".to_vec())
            } else {
                f.files.insert(path, body);
                (200, b"{}".to_vec())
            }
        }
        _ => (404, b"{}".to_vec()),
    };
    f.log.push(format!("{method} {} {status}", unescape(&url)));
    let length = out.len();
    let head = format!("HTTP/1.1 {status} X\r\n{extra}Content-Length: {length}\r\n\r\n");
    let _ = c.write_all(head.as_bytes());
    let _ = c.write_all(&out);
}

fn run_in(root: &Path) -> Run {
    let gate = Gate::new();
    gate.set_open(true);
    Run {
        root: root.to_path_buf(),
        who: Who {
            direct: true,
            ..Who::default()
        },
        gate: Arc::new(gate),
        stop: Arc::default(),
        send_only: false,
    }
}

fn put(root: &Path, path: &str, data: &[u8]) {
    let p = root.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

#[test]
fn saves_go_both_ways_and_settle() {
    let (d, s, hub) = (TestDir::new("hub"), Server::start(), HttpHub::new());
    let (root, run) = (d.path(), run_in(d.path()));
    let (local, remote) = ("Saves/mGBA/Pokémon & Co.srm", "saves/mGBA/Pokémon & Co.srm");
    put(root, local, b"mine");
    put(root, "Saves/.stignore", b"no");
    put(root, "States/.slot/index", b"no");
    s.has("states/mGBA/Fusion.state", b"theirs");
    let r = hub.sync(&s.link(), &run).unwrap();
    assert_eq!((r.sent, r.received, r.refused), (1, 1, 0));
    assert_eq!(s.fake().files.len(), 2);
    assert_eq!(s.fake().files[remote], b"mine");
    let got = root.join("States/mGBA/Fusion.state");
    assert_eq!(std::fs::read(&got).unwrap(), b"theirs");
    let t = std::fs::metadata(&got).unwrap().modified().unwrap();
    assert_eq!(since_epoch(t).as_secs(), 1_000_000_000, "its own time");
    // Nothing changed: no transfers, and no listing worth sending.
    hub.sync(&s.link(), &run).unwrap();
    s.fake().log.clear();
    assert_eq!(hub.sync(&s.link(), &run).unwrap(), Synced::default());
    assert_eq!(
        s.fake().log,
        [
            "GET /api/companion/plan 200",
            "GET /api/companion/files 304"
        ]
    );
    // Then each side changes in turn, and a deleted state stays deleted.
    put(root, local, b"newer");
    std::fs::remove_file(&got).unwrap();
    let r = hub.sync(&s.link(), &run).unwrap();
    assert_eq!((r.sent, r.received), (1, 0));
    assert!(!got.exists());
    s.has(remote, b"from the phone");
    // A fresh boot remembers all of it.
    let r = HttpHub::new().sync(&s.link(), &run).unwrap();
    assert_eq!((r.sent, r.received), (0, 1));
    assert_eq!(std::fs::read(root.join(local)).unwrap(), b"from the phone");
    assert!(!got.exists());
}

#[test]
fn a_conflict_is_sent_once_and_the_choice_comes_back() {
    let (d, s, hub) = (TestDir::new("hub"), Server::start(), HttpHub::new());
    let run = run_in(d.path());
    put(d.path(), "Saves/mGBA/A.srm", b"mine");
    s.has("saves/mGBA/A.srm", b"theirs");
    assert_eq!(hub.sync(&s.link(), &run).unwrap().conflicts, 1);
    for _ in 0..2 {
        hub.sync(&s.link(), &run).unwrap();
    }
    assert_eq!(s.fake().copies, [b"mine".to_vec()], "one copy, not many");
    let here = || std::fs::read(d.path().join("Saves/mGBA/A.srm")).unwrap();
    assert_eq!(here(), b"mine", "untouched until settled");
    // A SaveHub that cannot say it is settled never gets to replace it.
    s.fake().old = true;
    hub.sync(&s.link(), &run).unwrap();
    assert_eq!((here(), s.fake().copies.len()), (b"mine".to_vec(), 1));
    s.fake().old = false;
    s.fake().waiting.clear();
    hub.sync(&s.link(), &run).unwrap();
    assert_eq!(here(), b"theirs");
}

#[test]
fn a_download_never_lands_under_a_game() {
    let (d, s, hub) = (TestDir::new("hub"), Server::start(), HttpHub::new());
    let run = run_in(d.path());
    s.has("saves/mGBA/A.srm", b"theirs");
    run.gate.set_open(false);
    assert_eq!(hub.sync(&s.link(), &run), Err(HubError::Stopped));
    let left = std::fs::read_dir(d.path().join("Saves/mGBA")).unwrap();
    assert_eq!(left.count(), 0);
    run.gate.set_open(true);
    assert_eq!(hub.sync(&s.link(), &run).unwrap().received, 1);
}

#[test]
fn turning_off_sends_what_changed_and_fetches_nothing() {
    let (d, s, hub) = (TestDir::new("hub"), Server::start(), HttpHub::new());
    let mut run = run_in(d.path());
    put(d.path(), "Saves/mGBA/A.srm", b"one");
    hub.sync(&s.link(), &run).unwrap();
    put(d.path(), "Saves/mGBA/A.srm", b"two");
    s.has("saves/mGBA/B.srm", b"other");
    s.fake().log.clear();
    run.send_only = true;
    run.gate.set_open(false);
    assert_eq!(hub.sync(&s.link(), &run).unwrap().sent, 1);
    assert_eq!(s.fake().files["saves/mGBA/A.srm"], b"two");
    assert_eq!(s.fake().log.len(), 1, "{:?}", s.fake().log);
}

#[test]
fn a_forgotten_token_and_a_silent_host_are_told_apart() {
    let (d, s, hub) = (TestDir::new("hub"), Server::start(), HttpHub::new());
    let run = run_in(d.path());
    let mut link = s.link();
    link.token = "old".into();
    assert_eq!(hub.sync(&link, &run), Err(HubError::NotPaired));
    link.address = "127.0.0.1:1".into();
    assert_eq!(hub.sync(&link, &run), Err(HubError::Unreachable));
}

#[test]
fn another_devices_history_is_not_believed() {
    let d = TestDir::new("hub");
    let mut e = Entries::new();
    e.insert(
        "Saves/a b.srm".into(),
        Entry {
            size: 3,
            time: 9,
            sha: "s".into(),
            base: "b".into(),
            held: String::new(),
        },
    );
    save(d.path(), "rg", &e).unwrap();
    assert_eq!(load(d.path(), "rg"), e);
    assert!(load(d.path(), "other").is_empty());
}

/// Pairs and syncs with a real SaveHub when `SLOT_TEST_SAVEHUB` is its `host:port` and
/// `SLOT_TEST_SAVEHUB_CODE` a pairing code.
#[test]
fn drives_a_real_savehub_when_one_is_given() {
    let (Ok(address), Ok(code)) = (
        std::env::var("SLOT_TEST_SAVEHUB"),
        std::env::var("SLOT_TEST_SAVEHUB_CODE"),
    ) else {
        return;
    };
    let (a, b) = (TestDir::new("hub-a"), TestDir::new("hub-b"));
    let hub = HttpHub::new();
    let who = Who {
        model: "RG35XXH".into(),
        syncthing_id: None,
        direct: true,
    };
    assert!(matches!(
        hub.pair(&address, "nope", &who),
        Err(HubError::Said(_))
    ));
    let p = hub.pair(&address, &code, &who).unwrap();
    let link = Link {
        address,
        token: p.token,
        device: p.device,
    };
    let path = "Saves/mGBA/Pokémon Unbound (v2.1) & more.srm";
    put(a.path(), path, &[7u8; 131_072]);
    let r = hub.sync(&link, &run_in(a.path())).unwrap();
    assert_eq!((r.sent, r.refused), (1, 0), "{r:?}");
    // A second, empty card on the same pairing receives it.
    let r = hub.sync(&link, &run_in(b.path())).unwrap();
    assert_eq!((r.received, r.refused), (1, 0), "{r:?}");
    assert_eq!(std::fs::read(b.path().join(path)).unwrap(), [7u8; 131_072]);
    // Both move on: the first is taken, the second is set aside.
    put(a.path(), path, &[8u8; 131_072]);
    put(b.path(), path, &[9u8; 131_072]);
    assert_eq!(hub.sync(&link, &run_in(a.path())).unwrap().sent, 1);
    let r = hub.sync(&link, &run_in(b.path())).unwrap();
    assert_eq!((r.sent, r.conflicts), (0, 1), "{r:?}");
    let mut last = run_in(a.path());
    last.send_only = true;
    put(a.path(), path, &[10u8; 131_072]);
    assert_eq!(hub.sync(&link, &last).unwrap().sent, 1);
    hub.unpair(&link);
    assert_eq!(hub.sync(&link, &run_in(a.path())), Err(HubError::NotPaired));
}
