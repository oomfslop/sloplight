use std::ffi::CStr;
use std::io::{self, Write};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use gamestream::identity::{certificate_signature, pem_to_der};
use gamestream::pairing::{aes_ecb, verify_signature};
use log::{trace, warn};
use rsa::RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::{Digest, Sha256};
use rsa::signature::{SignatureEncoding, Signer};
use serde_json::{Map, Value};

use crate::http::{HttpRequest, RawRequest};
use crate::nvhttp::put_status;
use crate::{config, nvhttp, webui};

type Error = &'static CStr;

enum Stage {
    ClientChallenge,
    ServerChallengeResponse {
        server_secret: [u8; 16],
        server_challenge: [u8; 16],
    },
    ClientPairingSecret {
        server_challenge: [u8; 16],
        client_hash: Vec<u8>,
    },
    Done,
}

pub struct Pairing {
    key: [u8; 16],
    stage: Stage,
}

fn decrypt_blocks(data: &[u8], key: &[u8; 16], error: Error) -> Result<Vec<u8>, Error> {
    if data.is_empty() || !data.len().is_multiple_of(16) {
        return Err(error);
    }
    Ok(aes_ecb(data, key, false))
}

impl Pairing {
    pub fn new(salt: &[u8; 16], pin: &str) -> Self {
        let hash = Sha256::new()
            .chain_update(salt)
            .chain_update(pin)
            .finalize();
        Pairing {
            key: hash[..16].try_into().unwrap(),
            stage: Stage::ClientChallenge,
        }
    }

    pub fn answer_client_challenge(
        &mut self,
        challenge: &[u8],
        server_cert_pem: &str,
    ) -> Result<Vec<u8>, Error> {
        let Stage::ClientChallenge = self.stage else {
            return Err(c"Out of order call to clientchallenge");
        };
        let challenge = decrypt_blocks(challenge, &self.key, c"Invalid client challenge")?;
        let cert = pem_to_der(server_cert_pem).ok_or(c"Invalid server certificate")?;
        let signature = certificate_signature(&cert).map_err(|_| c"Invalid server certificate")?;
        let server_secret: [u8; 16] = rand::random();
        let server_challenge: [u8; 16] = rand::random();
        let hash = Sha256::new()
            .chain_update(challenge)
            .chain_update(signature)
            .chain_update(server_secret)
            .finalize();
        self.stage = Stage::ServerChallengeResponse {
            server_secret,
            server_challenge,
        };
        Ok(aes_ecb(
            &[hash.as_slice(), &server_challenge].concat(),
            &self.key,
            true,
        ))
    }

    pub fn answer_server_challenge_response(
        &mut self,
        response: &[u8],
        server_key_pem: &str,
    ) -> Result<Vec<u8>, Error> {
        let Stage::ServerChallengeResponse {
            server_secret,
            server_challenge,
        } = self.stage
        else {
            return Err(c"Out of order call to serverchallengeresp");
        };
        let client_hash =
            decrypt_blocks(response, &self.key, c"Invalid server challenge response")?;
        let key = RsaPrivateKey::from_pkcs8_pem(server_key_pem)
            .or_else(|_| RsaPrivateKey::from_pkcs1_pem(server_key_pem))
            .map_err(|_| c"Invalid server key")?;
        let signature = SigningKey::<Sha256>::new(key).sign(&server_secret).to_vec();
        self.stage = Stage::ClientPairingSecret {
            server_challenge,
            client_hash,
        };
        Ok([server_secret.as_slice(), &signature].concat())
    }

    pub fn check_client_pairing_secret(
        &mut self,
        pairing_secret: &[u8],
        client_cert_pem: &str,
    ) -> Result<bool, Error> {
        let Stage::ClientPairingSecret {
            server_challenge,
            client_hash,
        } = std::mem::replace(&mut self.stage, Stage::Done)
        else {
            return Err(c"Out of order call to clientpairingsecret");
        };
        if pairing_secret.len() <= 16 {
            return Err(c"Client pairing secret too short");
        }
        let (secret, signature) = pairing_secret.split_at(16);
        let cert = pem_to_der(client_cert_pem).ok_or(c"Invalid client certificate")?;
        let cert_signature =
            certificate_signature(&cert).map_err(|_| c"Invalid client certificate")?;
        let hash = Sha256::new()
            .chain_update(server_challenge)
            .chain_update(cert_signature)
            .chain_update(secret)
            .finalize();
        Ok(hash.as_slice() == client_hash && verify_signature(secret, signature, &cert))
    }
}

const PAIRING_EXPIRY: Duration = Duration::from_secs(600);

/// The pairing request waiting for the PIN or completing its steps. The legacy PIN flow
/// doesn't tell the administrator which request a PIN is for, so there's at most one.
struct Pending {
    created: Instant,
    unique_id: String,
    cert: Vec<u8>,
    name: String,
    salt: String,
    pairing: Option<Pairing>,
    /// The getservercert request answered once the PIN comes
    response: Option<Box<HttpRequest>>,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
static EXPIRY: Once = Once::new();

fn lock() -> MutexGuard<'static, Option<Pending>> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn close_pending(pending: Pending, code: u16, message: &str) {
    if let Some(mut response) = pending.response {
        let mut root = Map::new();
        root.insert("paired".into(), 0.into());
        put_status(&mut root, code, Some(message));
        nvhttp::send_xml(&mut response, root, true);
    }
}

fn expire(pending: &mut Option<Pending>) {
    if pending
        .as_ref()
        .is_some_and(|p| p.created.elapsed() > PAIRING_EXPIRY)
    {
        close_pending(pending.take().unwrap(), 408, "Pairing request expired");
    }
}

fn is_valid_unique_id(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(c))
}

fn is_valid_hex(value: &[u8], minimum: usize, maximum: usize) -> bool {
    (minimum..=maximum).contains(&value.len())
        && value.len().is_multiple_of(2)
        && value.iter().all(u8::is_ascii_hexdigit)
}

/// Phase 1: the answer to getservercert once the PIN is known
fn answer_server_cert(pending: &mut Pending, root: &mut Map<String, Value>, pin: &str) {
    let salt: [u8; 16] = hex::decode(&pending.salt[..32])
        .unwrap()
        .try_into()
        .unwrap();
    pending.pairing = Some(Pairing::new(&salt, pin));
    root.insert("paired".into(), 1.into());
    root.insert(
        "plaincert".into(),
        hex::encode_upper(nvhttp::get_cert_pem()).into(),
    );
    put_status(root, 200, None);
}

fn fail(root: &mut Map<String, Value>, message: &str) -> bool {
    root.insert("paired".into(), 0.into());
    put_status(root, 400, Some(message));
    true
}

/// Answers a step of the pairing protocol, returning whether the request is over. A failed
/// step forgets it, forcing a new pairing.
fn answer_step(pending: &mut Pending, root: &mut Map<String, Value>, info: &RawRequest) -> bool {
    let decode = |name, minimum, message| {
        let value = info.get_query(name)?;
        Some(if is_valid_hex(value, minimum, 65536) {
            Ok(hex::decode(value).unwrap())
        } else {
            Err(message)
        })
    };
    let step = decode("clientchallenge", 2, "Invalid client challenge")
        .map(|value| (0, value))
        .or_else(|| {
            decode(
                "serverchallengeresp",
                2,
                "Invalid server challenge response",
            )
            .map(|value| (1, value))
        })
        .or_else(|| {
            decode("clientpairingsecret", 34, "Invalid client pairing secret")
                .map(|value| (2, value))
        });
    let (step, value) = match step {
        None => {
            put_status(root, 404, Some("Invalid pairing request"));
            return false;
        }
        Some((_, Err(message))) => {
            put_status(root, 400, Some(message));
            return false;
        }
        Some((step, Ok(value))) => (step, value),
    };
    let cert = pending.cert.split(|c| *c == 0).next().unwrap_or_default();
    let cert = String::from_utf8_lossy(cert).into_owned();
    let result = match (&mut pending.pairing, step) {
        (None, 0) => Err(c"Out of order call to clientchallenge"),
        (None, 1) => Err(c"Out of order call to serverchallengeresp"),
        (None, _) => Err(c"Out of order call to clientpairingsecret"),
        (Some(pairing), 0) => pairing
            .answer_client_challenge(&value, nvhttp::get_cert_pem())
            .map(|response| ("challengeresponse", Some(response))),
        (Some(pairing), 1) => pairing
            .answer_server_challenge_response(&value, nvhttp::get_key_pem())
            .map(|secret| ("pairingsecret", Some(secret))),
        (Some(pairing), _) => pairing
            .check_client_pairing_secret(&value, &cert)
            .map(|paired| ("", paired.then_some(Vec::new()))),
    };
    match result {
        Err(error) => fail(root, &error.to_string_lossy()),
        Ok(("challengeresponse", Some(response))) => {
            root.insert("paired".into(), 1.into());
            root.insert(
                "challengeresponse".into(),
                hex::encode_upper(response).into(),
            );
            put_status(root, 200, None);
            false
        }
        Ok(("pairingsecret", Some(secret))) => {
            root.insert("pairingsecret".into(), hex::encode_upper(secret).into());
            root.insert("paired".into(), 1.into());
            put_status(root, 200, None);
            false
        }
        Ok((_, paired)) => {
            let add = nvhttp::platform().add_client;
            if paired.is_some()
                && !unsafe { add(pending.name.as_str().into(), (&*pending.cert).into()) }
            {
                return fail(root, "Pairing database cannot accept this client");
            }
            root.insert("paired".into(), (paired.is_some() as i32).into());
            put_status(root, 200, None);
            // Success and cryptographic rejection both complete the request: a later PIN
            // must never target this certificate implicitly
            true
        }
    }
}

/// Answers /pair; the getservercert request waits for the PIN
pub fn pair(info: &RawRequest, mut request: Box<HttpRequest>) {
    nvhttp::log_request(info);
    let mut guard = lock();
    let mut root = Map::new();
    let Some(unique_id) = info.get_query("uniqueid") else {
        put_status(&mut root, 400, Some("Missing uniqueid parameter"));
        return nvhttp::send_xml(&mut request, root, true);
    };
    if !is_valid_unique_id(unique_id) {
        put_status(&mut root, 400, Some("Invalid uniqueid"));
        return nvhttp::send_xml(&mut request, root, true);
    }
    let unique_id = String::from_utf8_lossy(unique_id).into_owned();
    expire(&mut guard);
    match info.get_query("phrase") {
        Some(b"getservercert") => {
            let cert = info.get_query("clientcert").unwrap_or_default();
            let salt = info.get_query("salt").unwrap_or_default();
            let replacing = guard.as_ref().is_some_and(|p| p.unique_id == unique_id);
            // Moonlight retries with the same uniqueid and certificate after a cancelled
            // attempt: only that exact identity may take over its own request, completing
            // it still requires the certificate's key
            let same_identity = replacing
                && is_valid_hex(cert, 2, 65536)
                && guard.as_ref().unwrap().cert == hex::decode(cert).unwrap();
            let refusal = if !is_valid_hex(cert, 2, 65536) {
                Some((400, "Invalid client certificate"))
            } else if !is_valid_hex(salt, 32, 128) {
                Some((400, "Invalid pairing salt"))
            } else if guard.is_some() && !(replacing && same_identity) {
                Some((429, "Too many pending pairing sessions"))
            } else {
                None
            };
            if let Some((code, message)) = refusal {
                put_status(&mut root, code, Some(message));
                return nvhttp::send_xml(&mut request, root, true);
            }
            if replacing {
                close_pending(
                    guard.take().unwrap(),
                    409,
                    "Pairing request replaced by a newer request from the same client",
                );
            }
            let cert = hex::decode(cert).unwrap();
            trace!("{}", String::from_utf8_lossy(&cert));
            let pending = guard.insert(Pending {
                created: Instant::now(),
                unique_id: unique_id.clone(),
                cert,
                name: String::new(),
                salt: String::from_utf8_lossy(salt).into_owned(),
                pairing: None,
                response: None,
            });
            EXPIRY.call_once(|| {
                thread::spawn(|| {
                    loop {
                        thread::sleep(Duration::from_secs(1));
                        expire(&mut lock());
                    }
                });
            });
            if config::get_setting("sunshine", "flags")
                .as_u64()
                .unwrap_or(0)
                & 1
                != 0
            {
                print!("Please insert pin: ");
                let _ = io::stdout().flush();
                let mut pin = String::new();
                let _ = io::stdin().read_line(&mut pin);
                let pin = pin.strip_suffix('\n').unwrap_or(&pin);
                // Falls through to the steps, so the reply ends up a 404
                answer_server_cert(pending, &mut root, pin);
            } else {
                if let Some(require_pin) = nvhttp::platform().require_pin {
                    unsafe { require_pin() };
                }
                pending.response = Some(request);
                return;
            }
        }
        Some(b"pairchallenge") => {
            root.insert("paired".into(), 1.into());
            put_status(&mut root, 200, None);
            return nvhttp::send_xml(&mut request, root, true);
        }
        _ => {}
    }
    match guard.as_mut().filter(|p| p.unique_id == unique_id) {
        None => put_status(&mut root, 400, Some("Invalid uniqueid")),
        Some(pending) => {
            if answer_step(pending, &mut root, info) {
                *guard = None;
            }
        }
    }
    nvhttp::send_xml(&mut request, root, true);
}

/// Answers /unpair: over HTTPS the paired client unpairs itself, the pending request stays
pub fn unpair(info: &RawRequest, mut request: Box<HttpRequest>) {
    nvhttp::log_request(info);
    let _guard = lock();
    let unpair_client = webui::platform().unpair_client;
    let removed = nvhttp::get_identity(info)
        .is_some_and(|client| unsafe { unpair_client(client.uuid.as_str().into()) });
    let mut root = Map::new();
    root.insert("unpaired".into(), (removed as i32).into());
    put_status(&mut root, 200, None);
    nvhttp::send_xml(&mut request, root, true);
}

/// Answers the pending getservercert request with the PIN the administrator entered
pub fn submit_pin(pin: &str, name: &str) -> bool {
    let mut guard = lock();
    expire(&mut guard);
    let Some(pending) = guard.as_mut() else {
        warn!("PIN submitted but no pending pairing session exists");
        return false;
    };
    if pin.len() != 4 || !pin.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if pending.pairing.is_some() {
        warn!("PIN submitted but no active pending pairing session is ready");
        return false;
    }
    if pending.salt.len() < 32 {
        warn!("PIN submitted but pending pairing session has an invalid salt");
        *guard = None;
        return false;
    }
    let mut root = Map::new();
    answer_server_cert(pending, &mut root, pin);
    if !name.is_empty() {
        if name
            .trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
            .eq_ignore_ascii_case("self")
        {
            warn!(
                "PIN submitted with reserved client name '{name}'; refusing to pair with placeholder identity."
            );
            *guard = None;
            return false;
        }
        pending.name = name.into();
    }
    let Some(mut response) = pending.response.take() else {
        warn!("PIN submitted but pending pairing session has no response channel");
        *guard = None;
        return false;
    };
    // Keeps the connection: Moonlight waits for the complete body
    nvhttp::send_xml(&mut response, root, false);
    true
}
