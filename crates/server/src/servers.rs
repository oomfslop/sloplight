//! Starts the web UI and GameStream servers with the host's identity, and makes them reachable

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use igd_next::PortMappingProtocol::{TCP, UDP};
use log::{error, info};

use crate::network::{
    self, AUDIO_PORT, CONTROL_PORT, HTTP_PORT, HTTPS_PORT, RTSP_PORT, Scope, VIDEO_PORT,
    WEB_UI_PORT, map_port,
};
use crate::discovery::{self, Publication};
#[cfg(target_os = "linux")]
use crate::linux_display;
#[cfg(unix)]
use crate::platform as system;
use crate::port_mapping::{Mapping, PortMapper};
use crate::session::runtime;
use crate::{
    auth, clients, host_stats, http, nvhttp, settings, shutdown, state, streams, topology, webui,
};
#[cfg(windows)]
use crate::{hotkeys, win as system};

const FRESH_STATE: u32 = 1 << 1;
const UPNP: u32 = 1 << 3;

struct Identity {
    certificate: PathBuf,
    key: PathBuf,
    /// Set only when this process had to create both credential files. It lets state startup
    /// distinguish first-run initialization from an existing profile whose pairing snapshots
    /// have disappeared.
    created: bool,
}

static IDENTITY: OnceLock<Identity> = OnceLock::new();

fn create_credentials(certificate: &Path, key: &Path) -> bool {
    let (certificate_pem, key_pem) =
        match gamestream::identity::create_self_signed_certificate("Sunshine Gamestream Host") {
            Ok(credentials) => credentials,
            Err(e) => {
                error!("Couldn't create credentials: {e:#}");
                return false;
            }
        };
    let directories = [key, certificate].map(|path| path.parent().unwrap_or(Path::new("")));
    for directory in directories {
        if let Err(e) = fs::create_dir_all(directory) {
            error!("Couldn't create directory [{}] :{e}", directory.display());
            return false;
        }
    }
    // Lock down the credentials directory (LocalSystem + Administrators only) BEFORE
    // writing the private key, so the key is created under a restrictive ACL even if
    // the installer's hardening step was skipped/failed.
    state::secure_private_directory(directories[0]);
    if directories[1] != directories[0] {
        state::secure_private_directory(directories[1]);
    }
    // Keep the certificate owner-only. Only this process reads it (clients
    // receive it during pairing), and the Linux machine host refuses to start
    // when anything under its state directory is readable by other accounts.
    for (path, contents) in [(key, &key_pem), (certificate, &certificate_pem)] {
        if state::write_file(path, contents.as_bytes()).is_err() {
            error!("Couldn't open [{}]", path.display());
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                error!("Couldn't change permissions of [{}] :{e}", path.display());
                return false;
            }
        }
    }
    true
}

fn read_credentials() -> io::Result<(String, String)> {
    let identity = IDENTITY
        .get()
        .ok_or_else(|| io::Error::other("the credentials weren't loaded"))?;
    let read = |path| fs::read(path).map(|text| String::from_utf8_lossy(&text).into_owned());
    Ok((read(&identity.certificate)?, read(&identity.key)?))
}

/// Loads the host's certificate, or creates one, and the web UI credentials
pub fn init() -> bool {
    let settings = settings::get();
    let fresh = settings.sunshine.flags & FRESH_STATE != 0;
    let (certificate, key) = if fresh {
        let id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let directory = std::env::temp_dir().join("Sunshine");
        let paths = ["cert", "pkey"].map(|name| directory.join(format!("{name}-{id}")));
        clients::set_unique_id(id);
        let [certificate, key] = paths;
        (certificate, key)
    } else {
        (
            PathBuf::from(settings.nvhttp.cert.to_str()),
            PathBuf::from(settings.nvhttp.pkey.to_str()),
        )
    };
    let missing = !key.exists() || !certificate.exists();
    let created = !key.exists() && !certificate.exists();
    if missing && !create_credentials(&certificate, &key) {
        return false;
    }
    let _ = IDENTITY.set(Identity {
        certificate,
        key,
        created,
    });
    let _lock = state::lock();
    // Credential inspection precedes pairing-state startup. Restore its
    // snapshot here, before malformed state could abort startup or enable setup.
    if !fresh && !state::recover_credentials(&state::get_paths()) {
        error!(
            "Credential state and its recovery copy are unavailable; refusing credential setup."
        );
        return false;
    }
    auth::load_credentials()
}

/// Loads the paired clients and the host's identity; true without doing anything under FRESH_STATE
fn load_state() -> bool {
    if settings::get().sunshine.flags & FRESH_STATE != 0 {
        return true;
    }
    state::migrate_recent_keys_once();
    let paths = state::get_paths();
    let _layout = topology::lock_layout();
    let _lock = state::lock();
    let credentials_created = IDENTITY.get().is_some_and(|identity| identity.created);
    let Some((layout, created)) = clients::load(&paths, credentials_created) else {
        return false;
    };
    topology::set_layout(&serde_json::from_str(&layout).unwrap_or_default());
    #[cfg(windows)]
    {
        let guid = if created {
            String::new()
        } else if let (state::Load::Loaded, tree) = state::load(&paths, &paths.vibeshine, false) {
            let saved = tree
                .get("root")
                .and_then(|root| root.get("shared_virtual_display_guid"));
            saved.map(state::text).unwrap_or_default()
        } else {
            log::warn!("Couldn't read {}: state is unavailable", paths.vibeshine);
            String::new()
        };
        crate::launch::set_shared_guid(guid);
    }
    #[cfg(not(windows))]
    let _ = created;
    true
}

fn start_web_ui() -> Option<webui::Service> {
    let port = map_port(WEB_UI_PORT);
    let service = read_credentials()
        .map_err(Into::into)
        .and_then(|(certificate, key)| http::create_tls_acceptor(&certificate, &key, false))
        .and_then(|tls| Ok(webui::start(&network::get_bind_address(), port, tls)?));
    match service {
        Ok(service) => {
            info!(
                "Configuration UI available at [{}]",
                network::get_web_ui_url("")
            );
            Some(service)
        }
        Err(e) => {
            error!("Couldn't start Configuration HTTPS server on port [{port}]: {e}");
            None
        }
    }
}

/// The HTTPS and HTTP servers, none if either can't start
fn start_gamestream() -> Option<(http::Server, http::Server)> {
    let (http_port, https_port) = (map_port(HTTP_PORT), map_port(HTTPS_PORT));
    let address = network::get_bind_address();
    let servers = read_credentials()
        .map_err(Into::into)
        .and_then(|(certificate, key)| {
            let tls = http::create_tls_acceptor(&certificate, &key, true);
            nvhttp::set_credentials(certificate, key);
            tls
        })
        .and_then(|tls| {
            // The body limit fits the clipboard formats
            let https = http::serve(
                &address,
                https_port,
                Some(tls),
                33 << 20,
                nvhttp::route_https,
            )?;
            let http = http::serve(&address, http_port, None, 256 << 10, nvhttp::route_http)?;
            Ok((https, http))
        });
    match servers {
        Ok(servers) => Some(servers),
        Err(e) => {
            error!("Couldn't start http server on ports [{http_port}, {https_port}]: {e}");
            None
        }
    }
}

pub fn run_web_ui() {
    let service = start_web_ui();
    if service.is_none() {
        shutdown::request();
    }
    shutdown::wait();
}

pub fn run_gamestream(is_machine_host: bool) {
    // Do not expose a newly generated uniqueid when durable pairing state is
    // unavailable, but do not exit either: that put the host in a service
    // restart loop and took the Web UI down with it. Keep the rest of the
    // host up and retry until the filesystem or profile issue is repaired.
    let mut delay = Duration::from_secs(15);
    while !load_state() {
        error!(
            "Pairing and streaming are unavailable because durable pairing state could not be loaded; retrying in {} seconds.",
            delay.as_secs()
        );
        if shutdown::wait_for(delay) {
            return;
        }
        delay = (delay * 2).min(Duration::from_secs(300));
    }

    let servers = start_gamestream();
    if servers.is_none() {
        shutdown::request();
    }
    #[cfg(windows)]
    hotkeys::start_end_stream();
    shutdown::wait();

    #[cfg(target_os = "linux")]
    {
        streams::stop_admission();
        if is_machine_host {
            // Publish the handoff fence before any session destructor can recompose,
            // restore, or disconnect a compositor-owned output.
            linux_display::request_shutdown_preserve();
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = is_machine_host;
    #[cfg(windows)]
    hotkeys::stop_end_stream();
    drop(servers);
    streams::join();
    host_stats::stop_client_sampler();
    runtime::shut_down();
}

/// Announces the host over mDNS
pub fn publish() -> Option<Publication> {
    let host_name = system::get_host_name();
    // At most 63 characters per RFC 6763 section 7.2
    let name: String = host_name
        .bytes()
        .take(63)
        .map(|c| if c == b' ' { b'-' } else { c })
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'-')
        .map(char::from)
        .collect();
    let name = if name.is_empty() { "Vibeshine" } else { &name };
    discovery::publish(name, &host_name, map_port(HTTP_PORT))
}

/// Maps the ports on the router if UPnP is on
pub fn map_ports() -> Option<PortMapper> {
    let settings = settings::get();
    if settings.sunshine.flags & UPNP == 0 {
        return None;
    }
    let mut mappings = vec![
        Mapping::new("Sunshine - RTSP", map_port(RTSP_PORT), TCP),
        Mapping::new("Sunshine - Video", map_port(VIDEO_PORT), UDP),
        Mapping::new("Sunshine - Audio", map_port(AUDIO_PORT), UDP),
        Mapping::new("Sunshine - Control", map_port(CONTROL_PORT), UDP),
        Mapping::new("Sunshine - Client HTTP", map_port(HTTP_PORT), TCP),
        Mapping::new("Sunshine - Client HTTPS", map_port(HTTPS_PORT), TCP),
    ];
    // Only map port for the Web Manager if it is configured to accept connection from WAN
    if Scope::parse(&settings.nvhttp.origin_web_ui_allowed.to_str()) > Scope::Lan {
        mappings.push(Mapping::new(
            "Sunshine - Configuration API",
            map_port(WEB_UI_PORT),
            TCP,
        ));
    }
    Some(PortMapper::start(mappings, !network::is_ipv4_only()))
}
