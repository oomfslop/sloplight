use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use moonlight_common::{
    LiGetLaunchUrlQueryParameters, StreamConfiguration, VIDEO_FORMAT_MASK_10BIT,
    get_surround_audio_info_from_audio_configuration,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};

use crate::config::{HelperConfig, Identity};

pub enum HttpError {
    Status { code: i32, message: String },
    Network(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Status { code, message } => write!(f, "{message} (Error {code})"),
            HttpError::Network(message) => write!(f, "{message}"),
        }
    }
}

pub fn load_identity(identity: &Identity) -> Option<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    let key = rustls_pemfile::private_key(&mut identity.private_key_pem.as_bytes()).ok()??;
    Some((load_certificate(&identity.certificate_pem)?, key))
}

pub fn load_certificate(pem: &str) -> Option<CertificateDer<'static>> {
    rustls_pemfile::certs(&mut pem.as_bytes()).next()?.ok()
}

/// `/launch` or `/resume` (the host already runs the app); returns the RTSP session URL ("" from older hosts)
pub fn launch_or_resume_app(
    config: &HelperConfig,
    stream_config: &StreamConfiguration,
    sops: bool,
    gamepad_mask: i32,
) -> Result<String, HttpError> {
    let (host, settings, desk) = (&config.host, &config.settings, config.app_window.is_some());
    let ri_key_id = i32::from_be_bytes(std::array::from_fn(|i| stream_config.remote_input_aes_iv[i] as u8));
    let fps = if settings.fractional_fps > 0.0 && !host.is_nvidia_server_software {
        // Apollo accepts a fractional refresh rate in the mode string (e.g. 1920x1080x59.94)
        format!("{:.3}", settings.fractional_fps)
    } else if stream_config.fps > 60 && host.is_nvidia_server_software {
        // Using an FPS value over 60 causes SOPS to default to 720p60
        "0".into()
    } else {
        stream_config.fps.to_string()
    };

    // Apollo-specific launch parameters (ignored by other hosts)
    let mut apollo = String::new();
    if !config.app.uuid.is_empty() {
        apollo += &format!("&appuuid={}", config.app.uuid);
    }
    if settings.use_virtual_display {
        apollo += "&virtualDisplay=1";
    }
    if settings.resolution_scale_factor > 0 && settings.resolution_scale_factor != 100 {
        apollo += &format!("&scaleFactor={}", settings.resolution_scale_factor);
    }
    if settings.vrr_capture {
        apollo += "&clientVrrRequested=1";
    }
    if settings.hide_host_cursor || desk {
        apollo += "&hideCursor=1";
    }
    if desk {
        apollo += "&desk=1";
    } else {
        if settings.app_window_efficient_encoding {
            apollo += "&efficient=1";
        }
        if settings.app_window_quiet_idle {
            apollo += "&quiet=1";
        }
    }

    let ri_key: String = stream_config.remote_input_aes_key.iter().map(|b| format!("{:02x}", *b as u8)).collect();
    let hdr = if stream_config.supported_video_formats & VIDEO_FORMAT_MASK_10BIT != 0 {
        "&hdrMode=1&clientHdrCapVersion=0&clientHdrCapSupportedFlagsInUint32=0&clientHdrCapMetaDataId=NV_STATIC_METADATA_TYPE_1&clientHdrCapDisplayData=0x0x0x0x0x0x0x0x0x0x0"
    } else {
        ""
    };
    let arguments = format!(
        "appid={}{apollo}&mode={}x{}x{fps}&additionalStates=1&sops={}&rikey={ri_key}&rikeyid={ri_key_id}{hdr}&localAudioPlayMode={}&continuousAudio=1&surroundAudioInfo={}&remoteControllersBitmap={gamepad_mask}&gcmap={gamepad_mask}&gcpersist={}{}",
        config.app.id,
        stream_config.width,
        stream_config.height,
        sops as i32,
        settings.play_audio_on_host as i32,
        get_surround_audio_info_from_audio_configuration(stream_config.audio_configuration),
        !settings.multi_controller as i32,
        unsafe { std::ffi::CStr::from_ptr(LiGetLaunchUrlQueryParameters()) }.to_string_lossy(),
    );

    let verb = if host.current_game_id != 0 { "resume" } else { "launch" };
    let mut attempt = 0;
    let response = loop {
        match request(config, verb, &arguments, Duration::from_secs(120)) {
            // The host admits one launch/resume at a time and answers 503 while
            // another is being set up. App-window sessions are routinely started
            // in bursts (several windows, dialogs), so wait our turn.
            Err(HttpError::Status { code: 503, .. }) if desk && attempt < 40 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            result => break result?,
        }
    };
    info!("Launch response: {response}");
    verify_response_status(&response)?;
    Ok(get_xml_string(&response, "sessionUrl0").unwrap_or_default())
}

pub fn quit_app(config: &HelperConfig) -> Result<(), HttpError> {
    let response = request(config, "cancel", "", Duration::from_secs(30))?;
    info!("Quit response: {response}");
    verify_response_status(&response)
}

fn get_xml_string(xml: &str, tag: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let node = doc.descendants().find(|n| n.is_element() && n.tag_name().name() == tag)?;
    Some(node.text().unwrap_or_default().to_string())
}

fn verify_response_status(xml: &str) -> Result<(), HttpError> {
    let missing_root = || HttpError::Status { code: -1, message: "Malformed XML (missing root element)".into() };
    let doc = roxmltree::Document::parse(xml).map_err(|_| missing_root())?;
    let root = doc.root_element();
    if root.tag_name().name() != "root" {
        return Err(missing_root());
    }
    // Status code can be 0xFFFFFFFF in some rare cases on GFE 3.20.3
    let code = root.attribute("status_code").and_then(|c| c.parse::<u32>().ok()).unwrap_or(0) as i32;
    if code == 200 {
        return Ok(());
    }
    let message = root.attribute("status_message").unwrap_or_default();
    warn!("Request failed: {code} {message}");
    if code == -1 && message == "Invalid" {
        // An audio capture error which GFE doesn't provide any useful status message for
        return Err(HttpError::Status {
            code: 418,
            message: "Missing audio capture device. Reinstalling GeForce Experience should resolve this error.".into(),
        });
    }
    Err(HttpError::Status { code, message: message.into() })
}

fn request(config: &HelperConfig, command: &str, arguments: &str, timeout: Duration) -> Result<String, HttpError> {
    let host = &config.host;
    let network = |e: std::io::Error| HttpError::Network(e.to_string());
    // GFE wants a placeholder UID so clients can quit each other's games
    let unique_id = if host.is_nvidia_server_software { "0123456789ABCDEF" } else { &config.identity.unique_id };
    let mut uuid = [0u8; 16];
    getrandom::getrandom(&mut uuid).map_err(|e| HttpError::Network(e.to_string()))?;
    let uuid: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    let separator = if arguments.is_empty() { "" } else { "&" };
    let path = format!("/{command}?uniqueid={unique_id}&uuid={uuid}{separator}{arguments}");
    let logged_path: Vec<String> = path
        .split('&')
        .map(|p| match p.split_once('=') {
            Some((key @ ("rikey" | "rikeyid"), _)) => format!("{key}=REDACTED"),
            _ => p.into(),
        })
        .collect();
    info!("Executing request: https://{}:{}{}", host.address, host.https_port, logged_path.join("&"));

    let addrs = (host.address.as_str(), host.https_port).to_socket_addrs().map_err(network)?;
    let mut last_error = HttpError::Network(format!("Could not resolve {}", host.address));
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => last_error = HttpError::Network("Connection timed out".into()),
            Err(e) => last_error = network(e),
        }
    }
    let stream = stream.ok_or(last_error)?;
    stream.set_read_timeout(Some(timeout)).map_err(network)?;
    stream.set_write_timeout(Some(Duration::from_secs(5))).map_err(network)?;

    let server_name = ServerName::try_from(host.address.clone())
        .or_else(|_| ServerName::try_from("moonlight.invalid".to_string()))
        .map_err(|e| HttpError::Network(e.to_string()))?;
    let tls = ClientConnection::new(create_tls_config(config)?, server_name).map_err(|e| HttpError::Network(e.to_string()))?;
    let mut tls = StreamOwned::new(tls, stream);
    let host_header = if host.address.contains(':') { format!("[{}]", host.address) } else { host.address.clone() };
    let head = format!("GET {path} HTTP/1.1\r\nHost: {host_header}:{}\r\nConnection: close\r\n\r\n", host.https_port);
    tls.write_all(head.as_bytes()).map_err(network)?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_len = loop {
        match tls.read(&mut chunk) {
            Ok(0) => break parse_header_len(&raw)?,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            // Sunshine-family hosts may close without a TLS close_notify
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => break parse_header_len(&raw)?,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return Err(HttpError::Network("Request timed out".into()));
            }
            Err(e) => return Err(network(e)),
        }
        if let Some((header_len, content_length)) = get_body_bounds(&raw)
            && raw.len() >= header_len + content_length
        {
            raw.truncate(header_len + content_length);
            break header_len;
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    let _ = response.parse(&raw);
    let status = response.code.unwrap_or(0);
    let body = String::from_utf8_lossy(&raw[header_len..]).into_owned();
    if status >= 400 {
        return Err(match verify_response_status(&body) {
            Err(e @ HttpError::Status { .. }) if !body.is_empty() => e,
            _ => HttpError::Status { code: status as i32, message: response.reason.unwrap_or_default().into() },
        });
    }
    Ok(body)
}

fn parse_header_len(raw: &[u8]) -> Result<usize, HttpError> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    match httparse::Response::new(&mut headers).parse(raw) {
        Ok(httparse::Status::Complete(n)) => Ok(n),
        _ => Err(HttpError::Network("bad HTTP response".into())),
    }
}

fn get_body_bounds(raw: &[u8]) -> Option<(usize, usize)> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(header_len) = response.parse(raw).ok()? else { return None };
    let length = response.headers.iter().find(|h| h.name.eq_ignore_ascii_case("content-length"))?;
    Some((header_len, std::str::from_utf8(length.value).ok()?.trim().parse().ok()?))
}

fn create_tls_config(config: &HelperConfig) -> Result<Arc<ClientConfig>, HttpError> {
    let invalid = |what: &str| HttpError::Network(format!("Invalid {what} in helper config"));
    let pinned = load_certificate(&config.host.server_cert_pem).ok_or_else(|| invalid("host certificate"))?;
    let (cert, key) = load_identity(&config.identity).ok_or_else(|| invalid("client identity"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedCertVerifier { pinned, provider: provider.clone() });
    let mut tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| HttpError::Network(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| HttpError::Network(e.to_string()))?;
    tls.enable_sni = false;
    Ok(Arc::new(tls))
}

#[derive(Debug)]
struct PinnedCertVerifier {
    pinned: CertificateDer<'static>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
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
