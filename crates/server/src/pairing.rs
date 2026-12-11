use std::ffi::CStr;

use gamestream::identity::{certificate_signature, pem_to_der};
use gamestream::pairing::{aes_ecb, verify_signature};
use rsa::RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::{Digest, Sha256};
use rsa::signature::{SignatureEncoding, Signer};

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
