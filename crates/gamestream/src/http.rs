//! A small blocking HTTP/1.1 client for GameStream-style hosts.
//!
//! Hosts use a self-signed certificate that we pin after pairing, and expect
//! our client certificate on HTTPS requests. Neither fits a general-purpose
//! HTTP library well, so this does HTTP/1.1 with `Connection: close` over a
//! `TcpStream` (or one kept-alive connection, see `set_keep_alive`), with rustls for TLS.

use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

use super::host::Address;
use super::identity::Identity;
use super::xml;

pub const DEFAULT_HTTP_PORT: u16 = 47989;
pub const DEFAULT_HTTPS_PORT: u16 = 47984;

pub const FAST_FAIL_TIMEOUT: Duration = Duration::from_millis(2000);
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(5000);
pub const LAUNCH_TIMEOUT: Duration = Duration::from_millis(120_000);
pub const QUIT_TIMEOUT: Duration = Duration::from_millis(30_000);
pub const CLIPBOARD_FORMATS_TIMEOUT: Duration = Duration::from_millis(30_000);

#[derive(Debug, Clone)]
pub enum HttpError {
    /// The host answered with a non-200 `status_code` (GFE-style error) or an
    /// HTTP error status.
    Status { code: i32, message: String },
    /// The pinned certificate didn't match the one the host presented.
    CertMismatch,
    /// Connect or request timeout.
    Timeout { connecting: bool },
    /// The OS refused to route to the host (EHOSTUNREACH / ENETUNREACH). On
    /// macOS this is what a denied Local Network permission looks like.
    HostUnreachable,
    /// Any other transport error.
    Network(String),
    /// Aborted through a `CancelToken`.
    Cancelled,
}

impl HttpError {
    pub fn is_service_unavailable(&self) -> bool {
        matches!(self, HttpError::Status { code: 503, .. })
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Status { code, message } if message.is_empty() => write!(f, "Error {code}"),
            HttpError::Status { code, message } => write!(f, "{message} (Error {code})"),
            HttpError::CertMismatch => write!(f, "Server certificate mismatch"),
            HttpError::Timeout { connecting: true } => write!(f, "Connection timed out"),
            HttpError::Timeout { connecting: false } => write!(f, "Request timed out"),
            HttpError::HostUnreachable => write!(f, "No route to host"),
            HttpError::Network(e) => write!(f, "{e}"),
            HttpError::Cancelled => write!(f, "Cancelled"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Verifier that accepts exactly one pinned certificate.
#[derive(Debug)]
struct PinnedCertVerifier {
    pinned: CertificateDer<'static>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.pinned.as_ref() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Lets another thread abort an in-flight request by shutting down its socket.
#[derive(Default)]
pub struct CancelToken {
    inner: std::sync::Mutex<(bool, Option<TcpStream>)>,
}

impl CancelToken {
    pub fn cancel(&self) {
        let mut g = self.inner.lock().unwrap();
        g.0 = true;
        if let Some(s) = g.1.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.lock().unwrap().0
    }

    fn register(&self, stream: &TcpStream) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.0 {
            return false;
        }
        g.1 = stream.try_clone().ok();
        true
    }
}

/// Client for one host. Cheap to clone.
#[derive(Clone)]
pub struct NvHttp {
    address: Address,
    https_port: u16,
    server_cert: Option<CertificateDer<'static>>,
    identity: Arc<Identity>,
    /// GFE expects a fixed placeholder unique ID so clients can quit each
    /// other's games. Sunshine/Apollo want the real one.
    use_true_uid: bool,
    tls: Option<Arc<ClientConfig>>,
    cancel: Option<Arc<CancelToken>>,
    keep_alive: Option<Arc<Mutex<Option<TlsStream>>>>,
}

type TlsStream = StreamOwned<ClientConnection, TcpStream>;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn get_header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

impl NvHttp {
    pub fn new(address: Address, https_port: u16, server_cert: Option<CertificateDer<'static>>, use_true_uid: bool, identity: Arc<Identity>) -> Self {
        let mut http = NvHttp { address, https_port, server_cert: None, identity, use_true_uid, tls: None, cancel: None, keep_alive: None };
        http.set_server_cert(server_cert);
        http
    }

    pub fn address(&self) -> &Address {
        &self.address
    }

    pub fn https_port(&self) -> u16 {
        self.https_port
    }

    pub fn server_cert(&self) -> Option<&CertificateDer<'static>> {
        self.server_cert.as_ref()
    }

    pub fn set_address(&mut self, address: Address) {
        self.address = address;
    }

    pub fn set_https_port(&mut self, port: u16) {
        self.https_port = port;
    }

    pub fn set_true_uid(&mut self, use_true_uid: bool) {
        self.use_true_uid = use_true_uid;
    }

    pub fn set_cancel_token(&mut self, token: Arc<CancelToken>) {
        self.cancel = Some(token);
    }

    pub fn set_server_cert(&mut self, cert: Option<CertificateDer<'static>>) {
        self.tls = cert.as_ref().map(|c| Arc::new(build_tls_config(c.clone(), &self.identity)));
        self.server_cert = cert;
    }

    /// HTTPS requests share one connection, kept open between them (clones
    /// made afterwards too): a request is one round trip, not a TCP and TLS
    /// handshake first. Sloplight hosts only, GFE breaks on persistent connections.
    pub fn set_keep_alive(&mut self) {
        self.keep_alive = Some(Arc::default());
    }

    fn unique_id(&self) -> &str {
        if self.use_true_uid { &self.identity.unique_id } else { "0123456789ABCDEF" }
    }

    /// Fetches `serverinfo`, preferring HTTPS when a certificate is pinned.
    /// Mirrors `NvHTTP::getServerInfo`.
    pub fn get_server_info(&mut self, fast_fail: bool) -> Result<String, HttpError> {
        let timeout = if fast_fail { FAST_FAIL_TIMEOUT } else { REQUEST_TIMEOUT };
        if self.server_cert.is_some() && self.https_port != 0 {
            match self.get_string(true, "serverinfo", "", timeout) {
                Ok(info) => match xml::verify_status(&info) {
                    Ok(()) => Ok(info),
                    Err(HttpError::Status { code: 401, .. }) => self.plain_server_info(timeout),
                    Err(e) => Err(e),
                },
                Err(HttpError::CertMismatch) | Err(HttpError::Status { code: 401, .. }) => self.plain_server_info(timeout),
                Err(e) => Err(e),
            }
        } else {
            let info = self.plain_server_info(timeout)?;
            let port = xml::get_string(&info, "HttpsPort").and_then(|p| p.parse::<u16>().ok()).filter(|p| *p != 0).unwrap_or(DEFAULT_HTTPS_PORT);
            self.https_port = port;
            if self.server_cert.is_some() {
                // Now that we know the HTTPS port, try again securely
                return self.get_server_info(fast_fail);
            }
            Ok(info)
        }
    }

    fn plain_server_info(&self, timeout: Duration) -> Result<String, HttpError> {
        let info = self.get_string(false, "serverinfo", "", timeout)?;
        xml::verify_status(&info)?;
        Ok(info)
    }

    pub fn get_app_list(&self) -> Result<Vec<super::host::App>, HttpError> {
        let xml_text = self.get_string(true, "applist", "", REQUEST_TIMEOUT)?;
        xml::verify_status(&xml_text)?;
        super::host::parse_app_list(&xml_text).map_err(HttpError::Network)
    }

    pub fn get_box_art(&self, app_id: i32) -> Result<Vec<u8>, HttpError> {
        let resp = self.request(true, "appasset", &format!("appid={app_id}&AssetType=2&AssetIdx=0"), REQUEST_TIMEOUT, None)?;
        Ok(resp.body)
    }

    /// `launch`, or `resume` for the app already running; returns the RTSP
    /// session URL when the host sends one (older hosts don't)
    pub fn start_app(&self, resume: bool, request: &LaunchRequest) -> Result<Option<String>, HttpError> {
        let resp = self.get_string(true, if resume { "resume" } else { "launch" }, &self.launch_arguments(request), LAUNCH_TIMEOUT)?;
        log::info!("Launch response: {resp}");
        xml::verify_status(&resp)?;
        Ok(xml::get_string(&resp, "sessionUrl0").filter(|url| !url.is_empty()))
    }

    fn launch_arguments(&self, r: &LaunchRequest) -> String {
        let is_gfe = !self.use_true_uid;
        let fps = if r.fractional_fps > 0.0 && !is_gfe {
            // Qt's fixed notation rounds exact ties up, Rust's rounds them to even
            let exact = format!("{:.1100}", r.fractional_fps);
            let tie = exact.find('.').is_some_and(|dot| exact[dot + 4..].trim_end_matches('0') == "5");
            format!("{:.3}", if tie { r.fractional_fps.next_up() } else { r.fractional_fps })
        } else {
            // GFE falls back to 720p60 for an fps over 60, and 60 locks GFE 3.20.3 to 60 fps
            (if r.fps > 60 && is_gfe { 0 } else { r.fps }).to_string()
        };
        let mut q = format!("appid={}", r.app_id);
        if !r.app_uuid.is_empty() {
            q.push_str(&format!("&appuuid={}", r.app_uuid));
        }
        if r.virtual_display {
            q.push_str("&virtualDisplay=1");
        }
        if r.scale_factor > 0 && r.scale_factor != 100 {
            q.push_str(&format!("&scaleFactor={}", r.scale_factor));
        }
        if r.vrr {
            q.push_str("&clientVrrRequested=1");
        }
        if r.hide_cursor {
            q.push_str("&hideCursor=1");
        }
        if r.desk {
            q.push_str("&desk=1");
        } else {
            if r.efficient {
                q.push_str("&efficient=1");
            }
            if r.quiet_idle {
                q.push_str("&quiet=1");
            }
        }
        let key_id = i32::from_be_bytes(r.remote_input_iv[..4].try_into().unwrap());
        q.push_str(&format!("&mode={}x{}x{fps}&additionalStates=1&sops={}&rikey={}&rikeyid={key_id}", r.width, r.height, r.sops as i32, hex::encode(r.remote_input_key)));
        if r.hdr {
            q.push_str("&hdrMode=1&clientHdrCapVersion=0&clientHdrCapSupportedFlagsInUint32=0&clientHdrCapMetaDataId=NV_STATIC_METADATA_TYPE_1&clientHdrCapDisplayData=0x0x0x0x0x0x0x0x0x0x0");
        }
        q.push_str(&format!(
            "&localAudioPlayMode={}&continuousAudio=1&surroundAudioInfo={}&remoteControllersBitmap={}&gcmap={}&gcpersist={}{}",
            r.local_audio as i32, r.surround_audio_info, r.gamepad_mask, r.gamepad_mask, r.persist_gamepads as i32, r.core_query
        ));
        q
    }

    /// Sends `cancel` and verifies the game actually stopped. `keep_app` ends
    /// only the session, leaving the app running (see `Host::keep_app_on_cancel`).
    pub fn quit_app(&mut self, keep_app: bool) -> Result<(), HttpError> {
        let resp = self.get_string(true, "cancel", if keep_app { "keep_app=1" } else { "" }, QUIT_TIMEOUT).map_err(|e| {
            log::warn!("cancel request failed: {e:?}");
            e
        })?;
        log::info!("Quit response: {resp}");
        xml::verify_status(&resp)?;
        // Newer GFE returns success even if we weren't the original requester
        let info = self.get_server_info(false)?;
        if super::host::current_game(&info) != 0 {
            return Err(HttpError::Status { code: 599, message: String::new() });
        }
        Ok(())
    }

    /// App-window streaming (Sloplight server): the host's top-level windows.
    pub fn get_host_windows(&self) -> Result<Vec<HostWindow>, HttpError> {
        let body = self.get_string(true, "actions/windows", "", REQUEST_TIMEOUT)?;
        let parsed: HostWindowList = serde_json::from_str(&body).map_err(|e| HttpError::Network(format!("windows list: {e}")))?;
        Ok(parsed.windows)
    }

    /// App launcher (Sloplight server): what the host's signed-in user can
    /// launch (Start menu apps, PATH programs). The host asks its shell the
    /// first time, which takes a moment; `refresh` asks it again.
    pub fn get_launchables(&self, refresh: bool) -> Result<Launchables, HttpError> {
        let body = self.get_string(true, "actions/launchables", if refresh { "refresh=1" } else { "" }, Duration::from_secs(45))?;
        serde_json::from_str(&body).map_err(|e| HttpError::Network(format!("launchables: {e}")))
    }

    /// Icons of launcher apps by key, many in one request: key -> PNG
    pub fn get_launchable_icons(&self, keys: &[String]) -> Result<Vec<(String, Vec<u8>)>, HttpError> {
        let body = self.get_string(true, "actions/launchable-icons", &format!("keys={}", keys.join(",")), Duration::from_secs(30))?;
        let map: std::collections::HashMap<String, String> = serde_json::from_str(&body).map_err(|e| HttpError::Network(format!("launcher icons: {e}")))?;
        Ok(map.into_iter().filter_map(|(k, v)| decode_base64(&v).map(|png| (k, png))).collect())
    }

    /// Launch a launcher app (`Launchable::id`) as the host's user
    pub fn launch_app(&self, id: &str) -> Result<(), HttpError> {
        let q = format!("id={}", percent_encoding::utf8_percent_encode(id, percent_encoding::NON_ALPHANUMERIC));
        self.request(true, "actions/launch", &q, REQUEST_TIMEOUT, Some(("text/plain", b"")))?;
        Ok(())
    }

    /// Run a command line as the host's user (from their home folder)
    pub fn launch_command(&self, command: &str) -> Result<(), HttpError> {
        let q = format!("command={}", percent_encoding::utf8_percent_encode(command, percent_encoding::NON_ALPHANUMERIC));
        self.request(true, "actions/launch", &q, REQUEST_TIMEOUT, Some(("text/plain", b"")))?;
        Ok(())
    }

    /// PNG bytes of a host window's icon.
    pub fn get_window_icon(&self, hwnd: &str) -> Result<Vec<u8>, HttpError> {
        let resp = self.request(true, "actions/window-icon", &format!("hwnd={hwnd}"), Duration::from_millis(3000), None)?;
        Ok(resp.body)
    }

    /// The client's desk: a private host display mirroring this screen. `open`
    /// creates (or retunes) it, host px / Hz / DPI; the reply carries the size
    /// the driver could give (its mode catalog is fixed), which the stream uses.
    /// background: windows other than the focused one at 1/n of the frame
    /// rate; covered: stream windows that others cover whole
    pub fn open_desk(&self, w: i32, h: i32, fps: i32, dpi: i32, opts: &DeskOptions) -> Result<DeskInfo, HttpError> {
        let query = format!(
            "op=open&w={w}&h={h}&fps={fps}&dpi={dpi}&unfocused={}&covered={}&atlas_w={}&atlas_h={}&bgqp={}&efficient={}&quiet={}",
            opts.background_divisor, opts.keep_covered as i32, opts.atlas.0, opts.atlas.1, opts.background_qp, opts.efficient as i32, opts.quiet_idle as i32
        );
        let resp = self.request(true, "actions/desk", &query, Duration::from_secs(40), Some(("text/plain", b"")))?;
        serde_json::from_slice(&resp.body).map_err(|e| HttpError::Network(format!("desk: {e}")))
    }

    pub fn get_desk(&self) -> Result<Option<DeskInfo>, HttpError> {
        match self.request(true, "actions/desk", "op=get", REQUEST_TIMEOUT, Some(("text/plain", b""))) {
            Ok(resp) => Ok(serde_json::from_slice(&resp.body).ok()),
            Err(HttpError::Status { code: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Puts every adopted window back and lets the desk display idle out.
    pub fn close_desk(&self) -> Result<(), HttpError> {
        self.request(true, "actions/desk", "op=close", REQUEST_TIMEOUT, Some(("text/plain", b"")))?;
        Ok(())
    }

    /// Act on a host window: activate, move (x,y), resize (w,h), minimize, restore, maximize, close,
    /// adopt (onto the desk at desk-relative x,y; moves it when already there), release.
    pub fn window_action(&self, hwnd: &str, op: &str, x: i32, y: i32, w: i32, h: i32) -> Result<(), HttpError> {
        self.request(true, "actions/window", &format!("hwnd={hwnd}&op={op}&x={x}&y={y}&w={w}&h={h}"), Duration::from_millis(2000), Some(("text/plain", b"")))?;
        Ok(())
    }

    /// The desk's layout (JSON) once its etag differs from `etag`, or after
    /// `wait_ms`. `DESK_LAYOUT_DELAY` has the host delay its answers (tests).
    pub fn get_desk_layout(&self, etag: u64, wait_ms: u64) -> Result<String, HttpError> {
        let mut query = format!("etag={etag}&wait={wait_ms}");
        if let Ok(delay) = std::env::var("DESK_LAYOUT_DELAY") {
            query.push_str(&format!("&delay={delay}"));
        }
        self.get_string(true, "actions/desk-layout", &query, Duration::from_millis(wait_ms + 3000))
    }

    /// Stacks the desk's windows like `hwnds` ("0x..,0x..", top-most first); focus: activates the first
    pub fn order_desk(&self, hwnds: &str, focus: bool) -> Result<(), HttpError> {
        let query = format!("op=order&hwnds={hwnds}{}", if focus { "&focus=1" } else { "" });
        self.request(true, "actions/desk", &query, Duration::from_millis(2000), Some(("text/plain", b"")))?;
        Ok(())
    }

    /// What the host window has under (x, y) (window-relative host px): "drag", "close", "client"...
    pub fn hit_test_window(&self, hwnd: &str, x: i32, y: i32) -> Result<String, HttpError> {
        let body = self.get_string(true, "actions/window-hittest", &format!("hwnd={hwnd}&x={x}&y={y}"), Duration::from_millis(2000))?;
        let hit = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v.get("hit")?.as_str().map(str::to_string));
        Ok(hit.unwrap_or_else(|| "none".into()))
    }

    pub fn get_clipboard_text(&self) -> Result<String, HttpError> {
        self.get_string(true, "actions/clipboard", "type=text", REQUEST_TIMEOUT)
    }

    pub fn set_clipboard_text(&self, text: &str) -> Result<(), HttpError> {
        self.request(true, "actions/clipboard", "type=text", REQUEST_TIMEOUT, Some(("text/plain; charset=utf-8", text.as_bytes())))?;
        Ok(())
    }

    /// Sloplight host: every clipboard format, nothing while the host clipboard
    /// sequence still equals `since`. Hosts without formats (Apollo) answer 400.
    pub fn get_clipboard_formats(&self, since: &str) -> Result<HostClipboard, HttpError> {
        let resp = self.request(true, "actions/clipboard", &format!("type=formats&since={since}"), CLIPBOARD_FORMATS_TIMEOUT, None)?;
        let sequence = resp.get_header("X-Clipboard-Sequence").unwrap_or_default().to_string();
        let mut formats = Vec::new();
        let mut body = resp.body.as_slice();
        while !body.is_empty() {
            let (Some(kind), Some(data)) = (read_byte_array(&mut body), read_byte_array(&mut body)) else {
                return Err(HttpError::Network("Malformed clipboard formats".into()));
            };
            formats.push((String::from_utf8_lossy(&kind).into_owned(), data));
        }
        Ok(HostClipboard { sequence, unchanged: resp.status == 204, formats })
    }

    /// Returns the host clipboard sequence afterwards
    pub fn set_clipboard_formats(&self, formats: &[(String, Vec<u8>)]) -> Result<String, HttpError> {
        let mut body = Vec::new();
        for (kind, data) in formats {
            for bytes in [kind.as_bytes(), data] {
                body.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                body.extend_from_slice(bytes);
            }
        }
        let resp = self.request(true, "actions/clipboard", "type=formats", CLIPBOARD_FORMATS_TIMEOUT, Some(("application/octet-stream", &body)))?;
        Ok(resp.get_header("X-Clipboard-Sequence").unwrap_or_default().to_string())
    }

    /// Sloplight host: type in this language's layout
    pub fn set_keyboard_language(&self, language: &str) -> Result<(), HttpError> {
        const UNRESERVED: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
        let q = format!("lang={}", percent_encoding::utf8_percent_encode(language, UNRESERVED));
        self.request(true, "actions/keyboard-language", &q, Duration::from_millis(3000), Some(("text/plain", b"")))?;
        Ok(())
    }

    /// GET and decode the body as UTF-8. `timeout == 0` disables the read
    /// timeout (pairing waits for the user to type a PIN on the host).
    pub fn get_string(&self, https: bool, command: &str, arguments: &str, timeout: Duration) -> Result<String, HttpError> {
        let resp = self.request(https, command, arguments, timeout, None)?;
        Ok(String::from_utf8_lossy(&resp.body).into_owned())
    }

    pub fn request(
        &self,
        https: bool,
        command: &str,
        arguments: &str,
        timeout: Duration,
        post: Option<(&str, &[u8])>,
    ) -> Result<Response, HttpError> {
        let port = if https { self.https_port } else { self.address.port };
        if port == 0 {
            return Err(HttpError::Network("port not known".into()));
        }
        let mut query = format!("uniqueid={}&uuid={}", self.unique_id(), uuid::Uuid::new_v4().simple());
        if !arguments.is_empty() {
            query.push('&');
            query.push_str(arguments);
        }
        let path = format!("/{command}?{query}");
        let url_for_log = format!("{}://{}:{}{}", if https { "https" } else { "http" }, self.address.host, port, path);
        log::debug!("Executing request: {url_for_log}");

        let start = Instant::now();
        if self.cancel.as_ref().map(|c| c.is_cancelled()).unwrap_or(false) {
            return Err(HttpError::Cancelled);
        }
        let connect_timeout = if timeout.is_zero() { REQUEST_TIMEOUT } else { timeout.min(REQUEST_TIMEOUT) };
        let open = || -> Result<TcpStream, HttpError> {
            let stream = connect(&self.address.host, port, connect_timeout)?;
            if let Some(c) = &self.cancel
                && !c.register(&stream) {
                    return Err(HttpError::Cancelled);
                }
            stream.set_write_timeout(Some(REQUEST_TIMEOUT)).ok();
            stream.set_nodelay(true).ok();
            Ok(stream)
        };
        let get_read_timeout = || if timeout.is_zero() { None } else { Some(timeout.saturating_sub(start.elapsed()).max(Duration::from_millis(50))) };
        let kept = self.keep_alive.as_ref().filter(|_| https);

        let host_header = self.host_header(port);
        let mut req = String::new();
        let method = if post.is_some() { "POST" } else { "GET" };
        let connection = if kept.is_some() { "keep-alive" } else { "close" };
        req.push_str(&format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: sloplight\r\nAccept: */*\r\nConnection: {connection}\r\n"));
        if let Some((content_type, body)) = post {
            req.push_str(&format!("Content-Type: {content_type}\r\nContent-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");

        let raw = if let Some(kept) = kept {
            self.exchange_on_kept_connection(&mut kept.lock().unwrap(), &open, get_read_timeout, req.as_bytes(), post.map(|p| p.1))?
        } else {
            let stream = open()?;
            let read_timeout = get_read_timeout();
            stream.set_read_timeout(read_timeout).ok();
            if https {
                let mut tls = self.wrap_tls(stream)?;
                write_all(&mut tls, req.as_bytes(), post.map(|p| p.1)).map_err(map_tls_io)?;
                let mut raw = Vec::new();
                read_response(&mut tls, read_timeout, &mut raw).map_err(map_tls_io)?;
                raw
            } else {
                let mut s = stream;
                write_all(&mut s, req.as_bytes(), post.map(|p| p.1)).map_err(map_io)?;
                let mut raw = Vec::new();
                read_response(&mut s, read_timeout, &mut raw).map_err(map_io)?;
                raw
            }
        };

        if self.cancel.as_ref().map(|c| c.is_cancelled()).unwrap_or(false) {
            return Err(HttpError::Cancelled);
        }
        let (status, headers, body) = parse_response(&raw)?;
        if status >= 400 {
            let text = String::from_utf8_lossy(&body);
            if let Some((code, message)) = xml::root_status(&text) {
                log::warn!("{command} failed: {code} {message}");
                return Err(HttpError::Status { code, message });
            }
            log::warn!("{command} failed with HTTP {status}");
            return Err(HttpError::Status { code: status as i32, message: http_reason(status).to_string() });
        }
        Ok(Response { status, headers, body })
    }
}

impl NvHttp {
    pub fn host_header(&self, port: u16) -> String {
        if self.address.host.contains(':') { format!("[{}]:{}", self.address.host, port) } else { format!("{}:{}", self.address.host, port) }
    }

    /// A connection to the HTTPS port with the pinned server certificate and our client certificate
    pub fn connect_https(&self) -> Result<StreamOwned<ClientConnection, TcpStream>, HttpError> {
        self.wrap_tls(connect(&self.address.host, self.https_port, REQUEST_TIMEOUT)?)
    }

    fn exchange_on_kept_connection(
        &self,
        kept: &mut Option<TlsStream>,
        open: &dyn Fn() -> Result<TcpStream, HttpError>,
        get_read_timeout: impl Fn() -> Option<Duration> + Copy,
        head: &[u8],
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>, HttpError> {
        let reused = kept.is_some();
        let mut tls = match kept.take() {
            Some(tls) => tls,
            None => self.wrap_tls(open()?)?,
        };
        let read_timeout = get_read_timeout();
        tls.sock.set_read_timeout(read_timeout).ok();
        let timed_out = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut);
        let mut raw = Vec::new();
        match write_all(&mut tls, head, body).and_then(|()| read_response(&mut tls, read_timeout, &mut raw)) {
            Ok(()) if !raw.is_empty() => {
                let closes = parse_response(&raw).is_ok_and(|(_, headers, _)| {
                    headers.iter().any(|(n, v)| n.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close"))
                });
                if !closes && response_complete(&raw) {
                    *kept = Some(tls);
                }
                Ok(raw)
            }
            // The host closed the idle connection meanwhile: once more on a new one
            Ok(()) if reused => self.exchange_on_kept_connection(kept, open, get_read_timeout, head, body),
            Err(e) if reused && raw.is_empty() && !timed_out(&e) => self.exchange_on_kept_connection(kept, open, get_read_timeout, head, body),
            Ok(()) => Err(HttpError::Network("empty HTTP response".into())),
            Err(e) => Err(map_tls_io(e)),
        }
    }

    fn wrap_tls(&self, stream: TcpStream) -> Result<StreamOwned<ClientConnection, TcpStream>, HttpError> {
        let config = self.tls.clone().ok_or_else(|| HttpError::Network("HTTPS request without a pinned certificate".into()))?;
        let server_name = ServerName::try_from(self.address.host.clone())
            .or_else(|_| ServerName::try_from("moonlight.invalid".to_string()))
            .map_err(|e| HttpError::Network(e.to_string()))?;
        let conn = ClientConnection::new(config, server_name).map_err(|e| HttpError::Network(e.to_string()))?;
        Ok(StreamOwned::new(conn, stream))
    }
}

fn http_reason(status: u16) -> &'static str {
    match status {
        400 => "Bad request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not found",
        500 => "Internal server error",
        503 => "Service unavailable",
        _ => "HTTP error",
    }
}

fn map_io(e: std::io::Error) -> HttpError {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => HttpError::Timeout { connecting: false },
        _ => HttpError::Network(e.to_string()),
    }
}

fn map_tls_io(e: std::io::Error) -> HttpError {
    // rustls surfaces certificate failures as InvalidData with an inner rustls::Error
    if e.kind() == std::io::ErrorKind::InvalidData {
        let msg = e.to_string();
        log::debug!("TLS error: {msg}");
        if msg.contains("certificate") || msg.contains("Certificate") || msg.contains("HandshakeFailure") || msg.contains("BadCertificate") {
            return HttpError::CertMismatch;
        }
        return HttpError::Network(msg);
    }
    map_io(e)
}

fn write_all<W: Write>(w: &mut W, head: &[u8], body: Option<&[u8]>) -> std::io::Result<()> {
    w.write_all(head)?;
    if let Some(body) = body {
        w.write_all(body)?;
    }
    w.flush()
}

fn read_response<R: Read>(r: &mut R, timeout: Option<Duration>, buf: &mut Vec<u8>) -> std::io::Result<()> {
    let start = Instant::now();
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if response_complete(buf) {
                    break;
                }
                if buf.len() > 64 * 1024 * 1024 {
                    return Err(std::io::Error::other("the response is too large"));
                }
                if timeout.is_some_and(|t| start.elapsed() > t) {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // rustls close_notify is sometimes missing; a clean TCP close is fine
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !buf.is_empty() => break,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted && !buf.is_empty() => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// True when `raw` holds a full response (headers plus Content-Length body or
/// a terminated chunked body).
fn response_complete(raw: &[u8]) -> bool {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    let Ok(httparse::Status::Complete(header_len)) = resp.parse(raw) else {
        return false;
    };
    let body = &raw[header_len..];
    let mut content_length = None;
    let mut chunked = false;
    for h in resp.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            content_length = std::str::from_utf8(h.value).ok().and_then(|v| v.trim().parse::<usize>().ok());
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = std::str::from_utf8(h.value).map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false);
        }
    }
    if let Some(len) = content_length {
        body.len() >= len
    } else if chunked {
        read_chunks(body, |_| {})
    } else {
        false
    }
}

/// A QDataStream QByteArray: u32 big-endian length (0xFFFFFFFF: null), then the bytes
fn read_byte_array(data: &mut &[u8]) -> Option<Vec<u8>> {
    let len = u32::from_be_bytes(data.get(..4)?.try_into().ok()?);
    *data = &data[4..];
    if len == u32::MAX {
        return Some(Vec::new());
    }
    let bytes = data.get(..len as usize)?.to_vec();
    *data = &data[len as usize..];
    Some(bytes)
}

fn parse_response(raw: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>), HttpError> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    let header_len = match resp.parse(raw) {
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) => return Err(HttpError::Network("incomplete HTTP response".into())),
        Err(e) => return Err(HttpError::Network(format!("bad HTTP response: {e}"))),
    };
    let status = resp.code.unwrap_or(0);
    let mut content_length = None;
    let mut chunked = false;
    for h in resp.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            content_length = std::str::from_utf8(h.value).ok().and_then(|v| v.trim().parse::<usize>().ok());
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = std::str::from_utf8(h.value).map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false);
        }
    }
    let body = &raw[header_len..];
    let body = if chunked {
        let mut decoded = Vec::with_capacity(body.len());
        read_chunks(body, |chunk| decoded.extend_from_slice(chunk));
        decoded
    } else if let Some(len) = content_length {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    let headers = resp.headers.iter().map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).into_owned())).collect();
    Ok((status, headers, body))
}

/// Returns whether the body holds its terminating chunk
fn read_chunks(mut body: &[u8], mut on_chunk: impl FnMut(&[u8])) -> bool {
    while let Some(line_end) = body.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&body[..line_end])
            .ok()
            .and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok());
        let Some(size) = size else { return false };
        if size == 0 {
            let trailer = &body[line_end..];
            return trailer.windows(4).any(|w| w == b"\r\n\r\n");
        }
        body = &body[line_end + 2..];
        if body.len() < size {
            return false;
        }
        on_chunk(&body[..size]);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
    false
}

fn connect(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, HttpError> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| HttpError::Network(format!("Could not resolve {host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(HttpError::Network(format!("Could not resolve {host}")));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    let e = last_err.unwrap();
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Err(HttpError::Timeout { connecting: true }),
        std::io::ErrorKind::HostUnreachable | std::io::ErrorKind::NetworkUnreachable => Err(HttpError::HostUnreachable),
        _ if is_unreachable_errno(&e) => Err(HttpError::HostUnreachable),
        _ => Err(HttpError::Network(e.to_string())),
    }
}

fn is_unreachable_errno(e: &std::io::Error) -> bool {
    // EHOSTUNREACH / ENETUNREACH: 65 / 51 on the BSDs and macOS, 113 / 101 on Linux.
    matches!(e.raw_os_error(), Some(65) | Some(51) | Some(113) | Some(101))
}

fn build_tls_config(pinned: CertificateDer<'static>, identity: &Identity) -> ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedCertVerifier { pinned, provider: provider.clone() });
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let mut config = builder
        .with_client_auth_cert(vec![identity.cert_der().clone()], identity.key_der())
        .expect("client certificate");
    config.enable_sni = false;
    // Sunshine-family hosts answer a resumed TLS session with a fatal
    // InternalError alert; every request gets a full handshake instead.
    config.resumption = rustls::client::Resumption::disabled();
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore]
    fn fake_host_https() {
        let _ = env_logger::try_init();
        let s = std::env::var("FAKEHOST_DIR").unwrap();
        let cert = crate::identity::pem_to_der(&std::fs::read_to_string(format!("{s}/cert.pem")).unwrap()).unwrap();
        let identity = Identity::load_or_create(std::path::Path::new(&format!("{s}/id"))).unwrap();
        let http = NvHttp::new(Address::new("127.0.0.1", 47989), 47984, Some(cert), true, identity);
        match http.get_string(true, "serverinfo", "", REQUEST_TIMEOUT) {
            Ok(s) => println!("OK {}", &s[..60]),
            Err(e) => println!("ERR {e:?}"),
        }
    }

    /// Queries the C++ client (`moonlight stream-helper`) sent to a local listener
    #[test]
    fn launch_arguments_match_cpp_client() {
        let launch = |gfe: bool, r: LaunchRequest| {
            let identity = Identity::load_or_create(&std::env::temp_dir().join("gamestream-test-identity")).unwrap();
            NvHttp::new(Address::new("127.0.0.1", 47989), 47984, None, !gfe, identity).launch_arguments(&r)
        };
        let key_iv = |key: &str, id: i32| {
            let mut iv = [0u8; 16];
            iv[..4].copy_from_slice(&id.to_be_bytes());
            (hex::decode(key).unwrap().try_into().unwrap(), iv)
        };
        let base = LaunchRequest { app_id: 12345, width: 1920, height: 1080, fps: 120, sops: true, local_audio: true, core_query: "&corever=1".into(), ..LaunchRequest::default() };

        let (remote_input_key, remote_input_iv) = key_iv("1292c98b277a2480335437851526ffb1", -660628054);
        assert_eq!(
            launch(false, LaunchRequest { app_uuid: "360AC3A5-4ECF-EA2E-6D8B-8E429BB853A4".into(), remote_input_key, remote_input_iv, surround_audio_info: 196610, ..base.clone() }),
            "appid=12345&appuuid=360AC3A5-4ECF-EA2E-6D8B-8E429BB853A4&mode=1920x1080x120&additionalStates=1&sops=1&rikey=1292c98b277a2480335437851526ffb1&rikeyid=-660628054&localAudioPlayMode=1&continuousAudio=1&surroundAudioInfo=196610&remoteControllersBitmap=0&gcmap=0&gcpersist=0&corever=1"
        );

        let (remote_input_key, remote_input_iv) = key_iv("5a69cf916ec78129d64ae7a6a6c7e82e", -288597943);
        assert_eq!(
            launch(false, LaunchRequest {
                app_uuid: "360AC3A5-4ECF-EA2E-6D8B-8E429BB853A4".into(),
                fractional_fps: 119.88,
                remote_input_key,
                remote_input_iv,
                surround_audio_info: 4128774,
                gamepad_mask: 1,
                persist_gamepads: true,
                virtual_display: true,
                scale_factor: 150,
                vrr: true,
                hide_cursor: true,
                efficient: true,
                quiet_idle: true,
                ..base.clone()
            }),
            "appid=12345&appuuid=360AC3A5-4ECF-EA2E-6D8B-8E429BB853A4&virtualDisplay=1&scaleFactor=150&clientVrrRequested=1&hideCursor=1&efficient=1&quiet=1&mode=1920x1080x119.880&additionalStates=1&sops=1&rikey=5a69cf916ec78129d64ae7a6a6c7e82e&rikeyid=-288597943&localAudioPlayMode=1&continuousAudio=1&surroundAudioInfo=4128774&remoteControllersBitmap=1&gcmap=1&gcpersist=1&corever=1"
        );

        let (remote_input_key, remote_input_iv) = key_iv("231339ac6195786bc94dbe87d7b6c534", -100900950);
        assert_eq!(
            launch(true, LaunchRequest { fractional_fps: 59.94, sops: false, remote_input_key, remote_input_iv, surround_audio_info: 104792072, ..base }),
            "appid=12345&mode=1920x1080x0&additionalStates=1&sops=0&rikey=231339ac6195786bc94dbe87d7b6c534&rikeyid=-100900950&localAudioPlayMode=1&continuousAudio=1&surroundAudioInfo=104792072&remoteControllersBitmap=0&gcmap=0&gcpersist=0&corever=1"
        );
    }
}

pub struct HostClipboard {
    pub sequence: String,
    pub unchanged: bool,
    /// (type, data)
    pub formats: Vec<(String, Vec<u8>)>,
}

/// What `start_app` asks the host for
#[derive(Debug, Clone, Default)]
pub struct LaunchRequest {
    pub app_id: i32,
    /// Apollo's app UUID, "" when the host lists none
    pub app_uuid: String,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    /// A refresh rate with a fraction (59.94) that replaces `fps`; 0 for none. Not sent to GFE
    pub fractional_fps: f64,
    /// Let the host change its display mode and game settings
    pub sops: bool,
    pub remote_input_key: [u8; 16],
    pub remote_input_iv: [u8; 16],
    /// The client takes a 10-bit format (`VIDEO_FORMAT_MASK_10BIT`)
    pub hdr: bool,
    /// Keep playing audio on the host
    pub local_audio: bool,
    /// `SURROUNDAUDIOINFO_FROM_AUDIO_CONFIGURATION` of the stream's audio configuration
    pub surround_audio_info: i32,
    pub gamepad_mask: i32,
    /// Keep the host's virtual gamepads after a disconnect
    pub persist_gamepads: bool,
    pub virtual_display: bool,
    /// Host render scale in percent; 0 and 100 leave it alone
    pub scale_factor: i32,
    /// Vibeshine's VRR capture: a 1000 Hz virtual display, frames captured as the game presents them
    pub vrr: bool,
    pub hide_cursor: bool,
    /// Sloplight server: stream this client's desk (opened with `open_desk` beforehand)
    pub desk: bool,
    /// Sloplight server, streams other than a desk: a quality ceiling on the encoder
    pub efficient: bool,
    /// Sloplight server, streams other than a desk: about a frame a second while nothing changes
    pub quiet_idle: bool,
    /// moonlight-common's `LiGetLaunchUrlQueryParameters()`
    pub core_query: String,
}

/// How the host runs a desk (`open_desk`)
#[derive(Debug, Clone, Default)]
pub struct DeskOptions {
    /// Windows other than the focused one at 1/n of the frame rate
    pub background_divisor: i32,
    /// Keep windows covered whole in the stream
    pub keep_covered: bool,
    /// The atlas (what is streamed): width, height
    pub atlas: (i32, i32),
    /// Background windows' quantizer offset (0: same quality)
    pub background_qp: i32,
    /// The encoder's efficient mode
    pub efficient: bool,
    /// A frame a second while nothing changes; the host's text cursor still
    pub quiet_idle: bool,
}

/// The client's desk as the host reports it (`POST /actions/desk`).
#[derive(Clone, Debug, serde::Deserialize, PartialEq)]
pub struct DeskInfo {
    /// GDI display name the stream captures
    pub display: String,
    /// Where the desk sits on the host's virtual screen: x, y, w, h (host px)
    pub rect: [i32; 4],
    pub fps: i32,
    pub dpi: i32,
    /// The size of what the session streams (the atlas of window pictures);
    /// older hosts stream the desk itself
    #[serde(default)]
    pub capture_size: Option<[i32; 2]>,
}

impl DeskInfo {
    /// The stream's resolution
    pub fn stream_size(&self) -> (i32, i32) {
        match self.capture_size {
            Some([w, h]) if w > 0 && h > 0 => (w, h),
            _ => (self.rect[2], self.rect[3]),
        }
    }
}

/// `GET /actions/launchables`: what the host's user can launch.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Launchables {
    #[serde(default)]
    pub apps: Vec<LaunchableApp>,
    #[serde(default)]
    pub commands: Vec<LaunchableCommand>,
}

/// A Start menu app (Win32 or Store)
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LaunchableApp {
    pub name: String,
    /// Its id in the shell's Apps folder (AppUserModelID or path)
    pub id: String,
    /// Icon key ("" when it has none)
    #[serde(default)]
    pub icon: String,
}

/// A program on the host user's PATH
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LaunchableCommand {
    pub name: String,
    pub path: String,
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in text.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        acc = acc << 6 | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// One entry of `GET /actions/windows` (Sloplight server, app-window streaming).
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq)]
pub struct HostWindow {
    pub hwnd: String,
    pub title: String,
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub pid: u32,
    /// Visible (DWM frame) rect: x, y, w, h in host pixels
    pub rect: [i32; 4],
    #[serde(default)]
    pub bounds: [i32; 4],
    #[serde(default)]
    pub client: [i32; 4],
    #[serde(default)]
    pub caption: i32,
    #[serde(default)]
    pub borders: [i32; 4],
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub monitor: String,
    #[serde(default)]
    pub monitor_rect: [i32; 4],
    #[serde(default = "default_dpi")]
    pub dpi: i32,
}

fn default_dpi() -> i32 {
    96
}

#[derive(serde::Deserialize)]
struct HostWindowList {
    windows: Vec<HostWindow>,
}
