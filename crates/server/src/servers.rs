//! Starts the web UI and GameStream servers with the host's identity, and makes them reachable

use std::ffi::{c_char, c_void};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use igd_next::PortMappingProtocol::{TCP, UDP};
use log::{error, info};

use crate::network::{
    self, AUDIO_PORT, CONTROL_PORT, HTTP_PORT, HTTPS_PORT, RTSP_PORT, Scope, VIDEO_PORT,
    WEB_UI_PORT, map_port,
};
use crate::port_mapping::{Mapping, PortMapper};
use crate::{
    Service, WriteBytes, auth, clients, discovery, http, into_handle, nvhttp, settings,
    state, to_str, topology, webui,
};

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
#[unsafe(no_mangle)]
extern "C" fn rust_servers_init() -> bool {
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
#[unsafe(no_mangle)]
extern "C" fn rust_servers_load_state() -> bool {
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

/// Serves the web UI until the service is stopped, null if it can't
#[unsafe(no_mangle)]
extern "C" fn rust_webui_start() -> *mut Service {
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
            into_handle(service)
        }
        Err(e) => {
            error!("Couldn't start Configuration HTTPS server on port [{port}]: {e}");
            std::ptr::null_mut()
        }
    }
}

/// The GameStream HTTP and HTTPS servers, null if either can't start
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvhttp_start(platform: *const nvhttp::Platform) -> *mut Service {
    nvhttp::init(unsafe { std::ptr::read(platform) });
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
        Ok(servers) => into_handle(servers),
        Err(e) => {
            error!("Couldn't start http server on ports [{http_port}, {https_port}]: {e}");
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_webui_get_url(path: *const c_char, context: *mut c_void, write: WriteBytes) {
    let url = network::get_web_ui_url(&to_str(path));
    unsafe { write(context, url.as_ptr(), url.len()) };
}

#[unsafe(no_mangle)]
extern "C" fn rust_webui_get_port() -> u16 {
    map_port(network::WEB_UI_PORT)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_net_get_encryption_mode(address: *const c_char) -> i32 {
    network::get_encryption_mode(&to_str(address))
}

/// Announces the host over mDNS
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_publish_service(host_name: *const c_char) -> *mut Service {
    let host_name = to_str(host_name);
    // At most 63 characters per RFC 6763 section 7.2
    let name: String = host_name
        .bytes()
        .take(63)
        .map(|c| if c == b' ' { b'-' } else { c })
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'-')
        .map(char::from)
        .collect();
    let name = if name.is_empty() { "Vibeshine" } else { &name };
    into_handle(discovery::publish(name, &host_name, map_port(HTTP_PORT)))
}

/// Maps the ports on the router until the service is stopped, null unless UPnP is on
#[unsafe(no_mangle)]
extern "C" fn rust_map_ports() -> *mut Service {
    let settings = settings::get();
    if settings.sunshine.flags & UPNP == 0 {
        return std::ptr::null_mut();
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
    into_handle(PortMapper::start(mappings, !network::is_ipv4_only()))
}

/// Whether the semantic version has prerelease identifiers, other than of the stable channel
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_is_prerelease(version: *const c_char) -> bool {
    let version = to_str(version);
    let version = version.strip_prefix(['v', 'V']).unwrap_or(&version);
    let version = version.split('+').next().unwrap_or_default();
    let Some((core, prerelease)) = version.split_once('-') else {
        return false;
    };
    core.split('.').take(3).all(|part| part.parse::<u32>().is_ok())
        && prerelease
            .split('.')
            .find(|identifier| !identifier.is_empty())
            .is_some_and(|channel| !channel.eq_ignore_ascii_case("stable"))
}
