//! Syncthing, SaveHub and Tailscale for slot.
//!
//! [`Net`] runs a background thread that owns Syncthing and Tailscale. slot's own Wi-Fi owns
//! the radio and reports it through [`set_link`]; the thread starts the services while it is
//! connected. slot's UI sends commands and reads a [`NetStatus`] snapshot, so a slow service
//! never stalls a frame. Link play takes the radio through [`hold_for_link`] and
//! [`release_after_link`].

pub mod config;
pub mod http;
pub mod json;
pub mod savehub;
pub mod service;
pub mod sha256;
pub mod syncthing;
pub mod tailscale;
pub mod time;
pub mod wifi;
pub mod wpa;

#[cfg(test)]
mod testdir;

use std::path::{Path, PathBuf};

pub use config::{NetConfig, Network};
pub use service::{
    hold_for_link, online, release_after_link, Backends, HubState, HubView, Net, NetStatus,
    SyncState, TailState, WifiState,
};
pub use wifi::set_link;
pub use wpa::{valid_passphrase, ScanResult};

/// Runtime files: the supplicant config and control socket, DHCP pid, a runnable Syncthing.
pub fn run_dir() -> PathBuf {
    std::env::var_os("SLOT_RUN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run"))
        .join("slotnet")
}

/// Starts the network thread for the card at `root`: the real radio and Syncthing on a
/// device build, simulated ones on the host.
pub fn start(root: &Path, country: Option<String>) -> Net {
    #[cfg(feature = "device")]
    {
        let run = run_dir();
        let wifi = wifi::ExternalWifi;
        let cfg = owned_by_slot(root);
        let mut cfg_keys = (cfg.syncthing_api_key, cfg.syncthing_password);
        if cfg_keys.0.is_empty() || cfg_keys.1.is_empty() {
            // Net::start fills these in; make sure Syncthing gets the same ones.
            let mut c = NetConfig::load(root);
            if c.syncthing_api_key.is_empty() {
                c.syncthing_api_key = service::token(32);
            }
            if c.syncthing_password.is_empty() {
                c.syncthing_password = service::token(10);
            }
            let _ = c.save(root);
            cfg_keys = (c.syncthing_api_key, c.syncthing_password);
        }
        let sync = syncthing::Syncthing::new(
            syncthing::Paths::on_card(root, Path::new("/tmp/slotnet")),
            &cfg_keys.0,
            &cfg_keys.1,
        );
        let tail = tailscale::Tailscale::new(tailscale::TailPaths::on_card(
            root,
            &run,
            Path::new("/tmp/slotnet"),
        ));
        Net::start(
            root,
            Backends {
                wifi: Box::new(wifi),
                sync: Box::new(sync),
                // slot's own Date & Time owns the clock and the zone.
                clock: Box::new(time::SimClock::default()),
                tail: Box::new(tail),
                hub: std::sync::Arc::new(savehub::HttpHub::new()),
                probe: Box::new(service::tcp_probe),
                hostname: hostname(),
            },
            country,
        )
    }
    #[cfg(not(feature = "device"))]
    {
        owned_by_slot(root);
        Net::start(
            root,
            Backends {
                wifi: Box::new(wifi::ExternalWifi),
                ..sim_backends()
            },
            country,
        )
    }
}

/// The settings slot itself now owns: the radio is always this thread's to follow, and the
/// clock and zone are never its to set.
fn owned_by_slot(root: &Path) -> NetConfig {
    let mut cfg = NetConfig::load(root);
    if !cfg.wifi || cfg.network_time || cfg.auto_timezone {
        cfg.wifi = true;
        cfg.network_time = false;
        cfg.auto_timezone = false;
        if let Err(e) = cfg.save(root) {
            eprintln!("slot-net: net.txt: {e}");
        }
    }
    cfg
}

/// Stand-ins for everything, for the host build and tests.
pub fn sim_backends() -> Backends {
    Backends {
        wifi: Box::new(wifi::SimWifi::new()),
        sync: Box::new(syncthing::SimSync::new()),
        clock: Box::new(time::SimClock::default()),
        tail: Box::new(tailscale::SimTail::new()),
        hub: std::sync::Arc::new(savehub::SimHub),
        probe: Box::new(|| true),
        hostname: "slot".into(),
    }
}

/// "slot-rg35xxh": the model BaseOS names, as Tailscale shows this device.
pub fn hostname() -> String {
    let model: String = model()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    match model.is_empty() {
        true => "slot".into(),
        false => format!("slot-{model}"),
    }
}

/// The model as BaseOS names it, or empty if it does not.
pub fn model() -> String {
    let model = std::env::var("BASEOS_MODEL").ok().or_else(|| {
        std::fs::read_to_string("/etc/baseos-release")
            .ok()?
            .lines()
            .find_map(|l| l.trim().strip_prefix("BASEOS_MODEL=").map(str::to_string))
    });
    model
        .unwrap_or_default()
        .replace('"', "")
        .trim()
        .to_string()
}
