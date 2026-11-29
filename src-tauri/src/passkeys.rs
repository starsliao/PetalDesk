//! Client-side WebAuthn passkey support for the PetalDesk password vault.
//!
//! The desktop app is the authenticator: it generates a P-256 key pair, keeps
//! the private key in the encrypted password vault, and produces WebAuthn
//! registration/assertion responses for the browser extension. The extension
//! relays page-origin WebAuthn calls over the existing Native Messaging secret
//! pipe; this module contains the pure cryptographic and encoding logic so it
//! can be unit-tested without a browser.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;
use zeroize::Zeroize;

/// WebAuthn COSE algorithm identifier for ES256 (ECDSA over P-256 with SHA-256).
pub const ES256_ALG: i32 = -7;

/// Stable AAGUID for the PetalDesk synced passkey authenticator.
pub const PETALDESK_AAGUID: [u8; 16] = [
    0x8d, 0x9f, 0x4e, 0x2a, 0x5c, 0x3b, 0x4d, 0x8e, 0x9a, 0x2f, 0x6b, 0x1c, 0x7d, 0x3e, 0x0a, 0x54,
];

const CREDENTIAL_ID_BYTES: usize = 32;
const MAX_CHALLENGE_BYTES: usize = 1024;
const MAX_USER_HANDLE_BYTES: usize = 64;
const MAX_USER_NAME_CHARS: usize = 256;
const MAX_DISPLAY_NAME_CHARS: usize = 512;
const MAX_RP_ID_CHARS: usize = 253;

const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_BE: u8 = 0x08;
const FLAG_BS: u8 = 0x10;
const FLAG_AT: u8 = 0x40;

// Defense in depth for common shared-hosting/public suffixes. The browser
// normally enforces registrable domains; this list catches the obvious cases
// when the desktop app is acting as the WebAuthn client.
const BLOCKED_SHARED_RP_IDS: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "org.au", "co.jp",
    "co.nz", "com.br", "com.cn", "com.hk", "com.tw", "co.in", "co.kr", "com.sg",
    "github.io", "gitlab.io", "pages.dev", "vercel.app", "netlify.app",
    "herokuapp.com", "blogspot.com", "wordpress.com",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyUser {
    pub id: String,
    pub name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyCreateRequest {
    pub rp_id: String,
    pub origin: String,
    pub challenge: String,
    pub user: PasskeyUser,
    #[serde(default)]
    pub resident_key: bool,
    #[serde(default = "default_user_verification")]
    pub user_verification: String,
    #[serde(default = "default_algorithm")]
    pub algorithm: i32,
    #[serde(default)]
    pub exclude_credentials: Vec<String>,
}

fn default_user_verification() -> String {
    "preferred".to_string()
}

fn default_algorithm() -> i32 {
    ES256_ALG
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAssertionRequest {
    pub rp_id: String,
    pub origin: String,
    pub challenge: String,
    #[serde(default)]
    pub passkey_id: Option<String>,
    #[serde(default)]
    pub allow_credentials: Vec<String>,
    #[serde(default)]
    pub probe: bool,
    #[serde(default = "default_user_verification")]
    pub user_verification: String,
}

/// A passkey stored in the encrypted password vault. The private key is a
/// base64url-encoded P-256 scalar and is zeroized when the entry is dropped.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredPasskey {
    pub id: String,
    pub rp_id: String,
    pub user_handle: String,
    pub user_name: String,
    pub display_name: String,
    pub credential_id: String,
    pub private_key: String,
    pub public_key: String,
    pub algorithm: i32,
    pub sign_count: u32,
    pub aaguid: String,
    pub backup_eligible: bool,
    pub backup_state: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
}

impl Drop for StoredPasskey {
    fn drop(&mut self) {
        self.private_key.zeroize();
        self.user_handle.zeroize();
        self.credential_id.zeroize();
        self.user_name.zeroize();
        self.display_name.zeroize();
    }
}

impl std::fmt::Debug for StoredPasskey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the private scalar or the user handle.
        f.debug_struct("StoredPasskey")
            .field("id", &self.id)
            .field("rp_id", &self.rp_id)
            .field("user_name", &self.user_name)
            .field("credential_id", &self.credential_id)
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

impl StoredPasskey {
    /// Non-secret view used by the desktop UI and the extension account picker.
    pub fn summary(&self) -> PasskeySummary {
        PasskeySummary {
            id: self.id.clone(),
            rp_id: self.rp_id.clone(),
            user_name: self.user_name.clone(),
            display_name: self.display_name.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            last_used_at: self.last_used_at.clone(),
            backup_eligible: self.backup_eligible,
            backup_state: self.backup_state,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasskeySummary {
    pub id: String,
    pub rp_id: String,
    pub user_name: String,
    pub display_name: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    pub backup_eligible: bool,
    pub backup_state: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyCreateResult {
    pub id: String,
    pub raw_id: String,
    pub attestation_object: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub public_key: String,
    pub public_key_algorithm: i32,
    pub transports: Vec<String>,
    pub user_handle: String,
}

#[derive(Debug)]
pub enum PasskeyAssertionOutcome {
    Result(PasskeyAssertionResult),
    SelectionRequired(Vec<PasskeySummary>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAssertionResult {
    pub id: String,
    pub raw_id: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    pub user_handle: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasskeyError {
    InvalidRpId,
    InvalidOrigin,
    InvalidChallenge,
    InvalidUserHandle,
    InvalidAlgorithm,
    InvalidPrivateKey,
    CredentialExcluded,
    CredentialNotFound,
    RpIdMismatch,
    Encoding,
}

impl PasskeyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRpId => "passkey_invalid_rp_id",
            Self::InvalidOrigin => "passkey_invalid_origin",
            Self::InvalidChallenge => "passkey_invalid_challenge",
            Self::InvalidUserHandle => "passkey_invalid_user_handle",
            Self::InvalidAlgorithm => "passkey_algorithm_unsupported",
            Self::InvalidPrivateKey => "passkey_invalid_private_key",
            Self::CredentialExcluded => "passkey_credential_excluded",
            Self::CredentialNotFound => "passkey_credential_not_found",
            Self::RpIdMismatch => "passkey_rp_id_mismatch",
            Self::Encoding => "passkey_encoding_failed",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::InvalidRpId => "通行密钥的网站标识无效。",
            Self::InvalidOrigin => "通行密钥请求的网页来源无效。",
            Self::InvalidChallenge => "通行密钥挑战无效。",
            Self::InvalidUserHandle => "通行密钥账户标识无效。",
            Self::InvalidAlgorithm => "网站要求的通行密钥算法不受支持。",
            Self::InvalidPrivateKey => "通行密钥私钥无法读取。",
            Self::CredentialExcluded => "这个账户已经存在对应的通行密钥。",
            Self::CredentialNotFound => "没有找到可用的通行密钥。",
            Self::RpIdMismatch => "通行密钥与当前网站不匹配。",
            Self::Encoding => "通行密钥数据编码失败。",
        }
    }
}

/// Validates that `rp_id` is a registrable suffix of the exact HTTPS `origin`
/// (or HTTP on loopback), returning the normalized origin. This is the main
/// phishing boundary: a page must not be able to create or read a passkey for
/// another site.
pub fn validate_rp_id(rp_id: &str, origin: &str) -> Result<String, PasskeyError> {
    let rp_id = rp_id.trim().to_ascii_lowercase();
    if rp_id.is_empty() || rp_id.len() > MAX_RP_ID_CHARS || rp_id.contains('/') || rp_id.contains(':') {
        return Err(PasskeyError::InvalidRpId);
    }
    let url = Url::parse(origin).map_err(|_| PasskeyError::InvalidOrigin)?;
    let is_loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"));
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback) {
        return Err(PasskeyError::InvalidOrigin);
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(PasskeyError::InvalidOrigin);
    }
    let Some(host) = url.host_str() else {
        return Err(PasskeyError::InvalidOrigin);
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let rp_id = rp_id.trim_end_matches('.');
    if rp_id.is_empty() || rp_id.len() > MAX_RP_ID_CHARS {
        return Err(PasskeyError::InvalidRpId);
    }
    if rp_id != host && !host.ends_with(&format!(".{rp_id}")) {
        return Err(PasskeyError::InvalidRpId);
    }
    // A bare TLD or a public suffix is never a valid relying-party ID. The
    // check is deliberately conservative; real sites use at least two labels.
    if rp_id != "localhost"
        && (!rp_id.contains('.') || BLOCKED_SHARED_RP_IDS.contains(&rp_id))
    {
        return Err(PasskeyError::InvalidRpId);
    }
    Ok(url.origin().ascii_serialization())
}

fn decode_base64url(value: &str) -> Result<Vec<u8>, PasskeyError> {
    URL_SAFE_NO_PAD.decode(value).map_err(|_| PasskeyError::InvalidChallenge)
}

fn decode_user_handle(value: &str) -> Result<Vec<u8>, PasskeyError> {
    URL_SAFE_NO_PAD.decode(value).map_err(|_| PasskeyError::InvalidUserHandle)
}

fn encode_base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], PasskeyError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|_| PasskeyError::Encoding)?;
    Ok(bytes)
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn cbor_bytes(value: ciborium::Value) -> Result<Vec<u8>, PasskeyError> {
    let mut bytes = Vec::new();
    ciborium::into_writer(&value, &mut bytes).map_err(|_| PasskeyError::Encoding)?;
    Ok(bytes)
}

fn cose_es256_key(x: &[u8], y: &[u8]) -> Result<Vec<u8>, PasskeyError> {
    if x.len() != 32 || y.len() != 32 {
        return Err(PasskeyError::InvalidPrivateKey);
    }
    cbor_bytes(ciborium::Value::Map(vec![
        (ciborium::Value::Integer(1.into()), ciborium::Value::Integer(2.into())),
        (ciborium::Value::Integer(3.into()), ciborium::Value::Integer(i64::from(ES256_ALG).into())),
        (ciborium::Value::Integer((-1).into()), ciborium::Value::Integer(1.into())),
        (ciborium::Value::Integer((-2).into()), ciborium::Value::Bytes(x.to_vec())),
        (ciborium::Value::Integer((-3).into()), ciborium::Value::Bytes(y.to_vec())),
    ]))
}

fn attestation_object(auth_data: &[u8]) -> Result<Vec<u8>, PasskeyError> {
    cbor_bytes(ciborium::Value::Map(vec![
        (ciborium::Value::Text("fmt".into()), ciborium::Value::Text("none".into())),
        (ciborium::Value::Text("attStmt".into()), ciborium::Value::Map(Vec::new())),
        (ciborium::Value::Text("authData".into()), ciborium::Value::Bytes(auth_data.to_vec())),
    ]))
}

fn cred_props_extension(resident_key: bool) -> Option<ciborium::Value> {
    if !resident_key {
        return None;
    }
    Some(ciborium::Value::Map(vec![
        (
            ciborium::Value::Text("credProps".into()),
            ciborium::Value::Map(vec![
                (ciborium::Value::Text("rk".into()), ciborium::Value::Bool(true)),
            ]),
        ),
    ]))
}

fn client_data_json(kind: &str, challenge: &[u8], origin: &str) -> Result<Vec<u8>, PasskeyError> {
    serde_json::to_vec(&json!({
        "type": kind,
        "challenge": encode_base64url(challenge),
        "origin": origin,
        "crossOrigin": false,
    }))
    .map_err(|_| PasskeyError::Encoding)
}

fn authenticator_data(
    rp_id: &str,
    flags: u8,
    sign_count: u32,
    attested: Option<(&[u8], &[u8], &[u8])>,
    extension: Option<ciborium::Value>,
) -> Result<Vec<u8>, PasskeyError> {
    let mut data = Vec::with_capacity(37 + attested.map_or(0, |(_, id, _)| 18 + id.len()));
    data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
    data.push(flags);
    data.extend_from_slice(&sign_count.to_be_bytes());
    if let Some((aaguid, credential_id, public_key)) = attested {
        data.extend_from_slice(aaguid);
        data.extend_from_slice(&(credential_id.len() as u16).to_be_bytes());
        data.extend_from_slice(credential_id);
        data.extend_from_slice(public_key);
    }
    if let Some(extension) = extension {
        data.extend_from_slice(&cbor_bytes(extension)?);
    }
    Ok(data)
}

fn sign_authenticator_data(
    signing_key: &SigningKey,
    auth_data: &[u8],
    client_data_json: &[u8],
) -> Result<Vec<u8>, PasskeyError> {
    let mut message = Vec::with_capacity(auth_data.len() + 32);
    message.extend_from_slice(auth_data);
    message.extend_from_slice(&Sha256::digest(client_data_json));
    let signature: Signature = signing_key.sign(&message);
    Ok(signature.to_der().as_bytes().to_vec())
}

fn validate_create_request(request: &PasskeyCreateRequest) -> Result<(Vec<u8>, Vec<u8>, String), PasskeyError> {
    let origin = validate_rp_id(&request.rp_id, &request.origin)?;
    let challenge = decode_base64url(&request.challenge)?;
    if challenge.is_empty() || challenge.len() > MAX_CHALLENGE_BYTES {
        return Err(PasskeyError::InvalidChallenge);
    }
    let user_handle = decode_user_handle(&request.user.id)?;
    if user_handle.is_empty() || user_handle.len() > MAX_USER_HANDLE_BYTES {
        return Err(PasskeyError::InvalidUserHandle);
    }
    if request.algorithm != ES256_ALG {
        return Err(PasskeyError::InvalidAlgorithm);
    }
    Ok((challenge, user_handle, origin))
}

fn validate_assertion_request(request: &PasskeyAssertionRequest) -> Result<(Vec<u8>, String), PasskeyError> {
    let origin = validate_rp_id(&request.rp_id, &request.origin)?;
    let challenge = decode_base64url(&request.challenge)?;
    if challenge.is_empty() || challenge.len() > MAX_CHALLENGE_BYTES {
        return Err(PasskeyError::InvalidChallenge);
    }
    Ok((challenge, origin))
}

/// Generates a new P-256 passkey and its WebAuthn registration response.
pub fn generate_credential(
    request: &PasskeyCreateRequest,
    existing: &[StoredPasskey],
) -> Result<(StoredPasskey, PasskeyCreateResult), PasskeyError> {
    let (challenge, user_handle, origin) = validate_create_request(request)?;
    for credential_id in &request.exclude_credentials {
        let credential_id = credential_id.trim();
        if existing
            .iter()
            .any(|passkey| passkey.rp_id.eq_ignore_ascii_case(&request.rp_id) && passkey.credential_id == credential_id)
        {
            return Err(PasskeyError::CredentialExcluded);
        }
    }
    let signing_key = SigningKey::random(&mut OsRng);
    let private_key = signing_key.to_bytes();
    let public_key = signing_key.verifying_key().to_encoded_point(false);
    let public_key_bytes = public_key.as_bytes();
    // Uncompressed SEC1 is 0x04 || x || y (65 bytes). COSE stores x and y
    // separately; the vault keeps the full SEC1 point for verification.
    if public_key_bytes.len() != 65 || public_key_bytes[0] != 0x04 {
        return Err(PasskeyError::InvalidPrivateKey);
    }
    let credential_id = random_bytes::<CREDENTIAL_ID_BYTES>()?;
    let cose_key = cose_es256_key(&public_key_bytes[1..33], &public_key_bytes[33..65])?;
    let flags = FLAG_UP | FLAG_UV | FLAG_BE | FLAG_BS | FLAG_AT;
    let auth_data = authenticator_data(
        &request.rp_id.to_ascii_lowercase(),
        flags,
        0,
        Some((&PETALDESK_AAGUID, &credential_id, &cose_key)),
        cred_props_extension(request.resident_key),
    )?;
    let client_data = client_data_json("webauthn.create", &challenge, &origin)?;
    let attestation = attestation_object(&auth_data)?;
    let now = chrono::Utc::now().to_rfc3339();
    let passkey = StoredPasskey {
        id: Uuid::new_v4().to_string(),
        rp_id: request.rp_id.trim().to_ascii_lowercase(),
        user_handle: encode_base64url(&user_handle),
        user_name: truncate_chars(request.user.name.trim(), MAX_USER_NAME_CHARS),
        display_name: truncate_chars(request.user.display_name.trim(), MAX_DISPLAY_NAME_CHARS),
        credential_id: encode_base64url(&credential_id),
        private_key: encode_base64url(private_key.as_slice()),
        public_key: encode_base64url(public_key_bytes),
        algorithm: ES256_ALG,
        sign_count: 0,
        aaguid: encode_base64url(&PETALDESK_AAGUID),
        backup_eligible: true,
        backup_state: true,
        created_at: now.clone(),
        updated_at: now,
        last_used_at: None,
    };
    let result = PasskeyCreateResult {
        id: passkey.credential_id.clone(),
        raw_id: passkey.credential_id.clone(),
        attestation_object: encode_base64url(&attestation),
        client_data_json: encode_base64url(&client_data),
        authenticator_data: encode_base64url(&auth_data),
        public_key: encode_base64url(&cose_key),
        public_key_algorithm: ES256_ALG,
        transports: vec!["internal".to_string(), "hybrid".to_string()],
        user_handle: passkey.user_handle.clone(),
    };
    Ok((passkey, result))
}

/// Builds a WebAuthn assertion response for a stored passkey. The returned
/// sign count is the incremented value the caller must persist.
pub fn build_assertion(
    passkey: &StoredPasskey,
    request: &PasskeyAssertionRequest,
) -> Result<(PasskeyAssertionResult, u32), PasskeyError> {
    let (challenge, origin) = validate_assertion_request(request)?;
    if !passkey.rp_id.eq_ignore_ascii_case(&request.rp_id) {
        return Err(PasskeyError::RpIdMismatch);
    }
    if passkey.algorithm != ES256_ALG {
        return Err(PasskeyError::InvalidAlgorithm);
    }
    let private_key = URL_SAFE_NO_PAD
        .decode(&passkey.private_key)
        .map_err(|_| PasskeyError::InvalidPrivateKey)?;
    let signing_key = SigningKey::from_slice(&private_key).map_err(|_| PasskeyError::InvalidPrivateKey)?;
    let sign_count = passkey.sign_count.wrapping_add(1);
    let flags = FLAG_UP | FLAG_UV | FLAG_BE | FLAG_BS;
    let auth_data = authenticator_data(
        &passkey.rp_id.to_ascii_lowercase(),
        flags,
        sign_count,
        None,
        None,
    )?;
    let client_data = client_data_json("webauthn.get", &challenge, &origin)?;
    let signature = sign_authenticator_data(&signing_key, &auth_data, &client_data)?;
    let result = PasskeyAssertionResult {
        id: passkey.credential_id.clone(),
        raw_id: passkey.credential_id.clone(),
        client_data_json: encode_base64url(&client_data),
        authenticator_data: encode_base64url(&auth_data),
        signature: encode_base64url(&signature),
        user_handle: passkey.user_handle.clone(),
    };
    Ok((result, sign_count))
}

/// Verifies an assertion response in tests and in future import paths.
#[cfg(test)]
pub(crate) fn verify_assertion(
    passkey: &StoredPasskey,
    request: &PasskeyAssertionRequest,
    result: &PasskeyAssertionResult,
) -> bool {
    use p256::ecdsa::signature::Verifier;
    use p256::ecdsa::VerifyingKey;

    let Ok(public_key) = URL_SAFE_NO_PAD.decode(&passkey.public_key) else {
        return false;
    };
    let Ok(verifying_key) = VerifyingKey::from_sec1_bytes(&public_key) else {
        return false;
    };
    let Ok(auth_data) = URL_SAFE_NO_PAD.decode(&result.authenticator_data) else {
        return false;
    };
    let Ok(client_data) = URL_SAFE_NO_PAD.decode(&result.client_data_json) else {
        return false;
    };
    let Ok(signature) = URL_SAFE_NO_PAD.decode(&result.signature) else {
        return false;
    };
    let Ok(signature) = Signature::from_der(&signature) else {
        return false;
    };
    let mut message = Vec::with_capacity(auth_data.len() + 32);
    message.extend_from_slice(&auth_data);
    message.extend_from_slice(&Sha256::digest(&client_data));
    verifying_key.verify(&message, &signature).is_ok()
        && client_data.windows(12).any(|window| window == b"webauthn.get")
        && request.rp_id.eq_ignore_ascii_case(&passkey.rp_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_request(rp_id: &str, origin: &str) -> PasskeyCreateRequest {
        PasskeyCreateRequest {
            rp_id: rp_id.to_string(),
            origin: origin.to_string(),
            challenge: URL_SAFE_NO_PAD.encode(b"challenge-123"),
            user: PasskeyUser {
                id: URL_SAFE_NO_PAD.encode(b"user-1"),
                name: "alice@example.com".to_string(),
                display_name: "Alice".to_string(),
            },
            resident_key: true,
            user_verification: "preferred".to_string(),
            algorithm: ES256_ALG,
            exclude_credentials: Vec::new(),
        }
    }

    fn assertion_request<'a>(passkey: &StoredPasskey, origin: &'a str) -> PasskeyAssertionRequest {
        PasskeyAssertionRequest {
            rp_id: passkey.rp_id.clone(),
            origin: origin.to_string(),
            challenge: URL_SAFE_NO_PAD.encode(b"challenge-456"),
            passkey_id: Some(passkey.id.clone()),
            allow_credentials: vec![passkey.credential_id.clone()],
            probe: false,
            user_verification: "preferred".to_string(),
        }
    }

    #[test]
    fn create_and_assert_round_trip() {
        let request = create_request("example.com", "https://example.com");
        let (passkey, created) = generate_credential(&request, &[]).unwrap();
        assert_eq!(created.public_key_algorithm, ES256_ALG);
        assert_eq!(created.transports, vec!["internal", "hybrid"]);
        let assertion_request = assertion_request(&passkey, "https://example.com");
        let (assertion, count) = build_assertion(&passkey, &assertion_request).unwrap();
        assert_eq!(count, 1);
        assert!(verify_assertion(&passkey, &assertion_request, &assertion));
    }

    #[test]
    fn rp_id_must_be_a_suffix_of_the_page_origin() {
        assert!(validate_rp_id("example.com", "https://example.com").is_ok());
        assert!(validate_rp_id("example.com", "https://login.example.com").is_ok());
        assert!(validate_rp_id("example.com", "https://evil.com").is_err());
        assert!(validate_rp_id("com", "https://example.com").is_err());
        assert!(validate_rp_id("github.io", "https://evil.github.io").is_err());
        assert!(validate_rp_id("example.com", "http://example.com").is_err());
        assert!(validate_rp_id("localhost", "http://localhost").is_ok());
    }

    #[test]
    fn excluded_credential_is_rejected() {
        let request = create_request("example.com", "https://example.com");
        let (existing, _) = generate_credential(&request, &[]).unwrap();
        let mut excluded = request.clone();
        excluded.exclude_credentials = vec![existing.credential_id.clone()];
        assert_eq!(
            generate_credential(&excluded, &[existing]).unwrap_err(),
            PasskeyError::CredentialExcluded
        );
    }

    #[test]
    fn assertion_rejects_rp_id_mismatch() {
        let request = create_request("example.com", "https://example.com");
        let (passkey, _) = generate_credential(&request, &[]).unwrap();
        let mut wrong = assertion_request(&passkey, "https://other.com");
        wrong.rp_id = "other.com".to_string();
        assert_eq!(
            build_assertion(&passkey, &wrong).unwrap_err(),
            PasskeyError::RpIdMismatch
        );
    }

    #[test]
    fn attestation_and_cose_key_are_valid_cbor() {
        let request = create_request("example.com", "https://example.com");
        let (_, created) = generate_credential(&request, &[]).unwrap();
        let attestation = URL_SAFE_NO_PAD
            .decode(&created.attestation_object)
            .unwrap();
        let value: ciborium::Value = ciborium::from_reader(&attestation[..]).unwrap();
        let ciborium::Value::Map(map) = value else {
            panic!("attestation object must be a CBOR map");
        };
        let get = |key: &str| {
            map.iter().find_map(|(name, value)| match name {
                ciborium::Value::Text(name) if name == key => Some(value.clone()),
                _ => None,
            })
        };
        assert_eq!(
            get("fmt"),
            Some(ciborium::Value::Text("none".into()))
        );
        assert!(matches!(get("authData"), Some(ciborium::Value::Bytes(_))));

        let cose = URL_SAFE_NO_PAD.decode(&created.public_key).unwrap();
        let value: ciborium::Value = ciborium::from_reader(&cose[..]).unwrap();
        let ciborium::Value::Map(map) = value else {
            panic!("COSE key must be a CBOR map");
        };
        let get = |key: i64| {
            map.iter().find_map(|(name, value)| match name {
                ciborium::Value::Integer(name) if i64::try_from(*name).ok() == Some(key) => {
                    Some(value.clone())
                }
                _ => None,
            })
        };
        assert_eq!(get(1), Some(ciborium::Value::Integer(2.into())));
        assert_eq!(get(3), Some(ciborium::Value::Integer((-7).into())));
        assert_eq!(get(-1), Some(ciborium::Value::Integer(1.into())));
        assert!(matches!(get(-2), Some(ciborium::Value::Bytes(_))));
        assert!(matches!(get(-3), Some(ciborium::Value::Bytes(_))));
    }

    #[test]
    fn auth_data_flags_and_sign_count_are_encoded() {
        let request = create_request("example.com", "https://example.com");
        let (passkey, created) = generate_credential(&request, &[]).unwrap();
        let auth_data = URL_SAFE_NO_PAD.decode(&created.authenticator_data).unwrap();
        assert_eq!(auth_data[32], FLAG_UP | FLAG_UV | FLAG_BE | FLAG_BS | FLAG_AT);
        assert_eq!(&auth_data[33..37], &[0, 0, 0, 0]);
        let assertion_request = assertion_request(&passkey, "https://example.com");
        let (assertion, _) = build_assertion(&passkey, &assertion_request).unwrap();
        let auth_data = URL_SAFE_NO_PAD.decode(&assertion.authenticator_data).unwrap();
        assert_eq!(auth_data[32], FLAG_UP | FLAG_UV | FLAG_BE | FLAG_BS);
        assert_eq!(&auth_data[33..37], &[0, 0, 0, 1]);
    }
}

