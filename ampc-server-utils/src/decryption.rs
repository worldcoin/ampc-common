use alkali::asymmetric::seal::{
    curve25519xsalsa20poly1305::{self as seal, Keypair, PrivateKey},
    SealError,
};
use aws_sdk_secretsmanager::{
    error::SdkError, operation::get_secret_value::GetSecretValueError,
    Client as SecretsManagerClient,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use eyre::Result;
use serde::de::DeserializeOwned;
use std::{fmt, string::FromUtf8Error, time::Duration};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

const CURRENT_SECRET_LABEL: &str = "AWSCURRENT";
const PREVIOUS_SECRET_LABEL: &str = "AWSPREVIOUS";
const QUANTUM_BOX_SEED_LENGTH: usize = 32;
const MAX_ROTATION_RELOAD_ATTEMPTS: usize = 3;

/// Default wall-clock deadline for a full Secrets Manager key load
/// (covering all `GetSecretValue` calls and rotation reloads).
pub const DEFAULT_KEY_LOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Encryption scheme used to decrypt a share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecryptionScheme {
    /// Post-quantum X-Wing Quantum Box sealing.
    QuantumBox,
    /// Legacy Curve25519 sealed-box (ECDH) encryption.
    Ecdh,
}

impl DecryptionScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuantumBox => "quantum_box",
            Self::Ecdh => "ecdh",
        }
    }
}

/// Secret version stage that successfully decrypted a share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStage {
    Current,
    Previous,
}

impl KeyStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Previous => "previous",
        }
    }
}

/// Decrypted binary share payload together with decryption metadata.
#[derive(Clone, PartialEq, Eq)]
pub struct DecryptedShare {
    pub plaintext: Vec<u8>,
    pub scheme: DecryptionScheme,
    pub key_stage: KeyStage,
}

impl fmt::Debug for DecryptedShare {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecryptedShare")
            .field("scheme", &self.scheme)
            .field("key_stage", &self.key_stage)
            .field("plaintext_len", &self.plaintext.len())
            .finish_non_exhaustive()
    }
}

#[derive(Error, Debug)]
pub enum SharesDecodingError {
    #[error("Secrets Manager error: {0}")]
    SecretsManagerError(#[from] Box<SdkError<GetSecretValueError>>),
    #[error("Secret string not found")]
    SecretStringNotFound,
    #[error("Decoding error: {0}")]
    DecodingError(#[from] base64::DecodeError),
    #[error("Parsing bytes to UTF8 error")]
    DecodedShareParsingToUTF8Error(#[from] FromUtf8Error),
    #[error("Parsing key error")]
    ParsingKeyError,
    #[error("Sealed box open error")]
    SealedBoxOpenError,
    #[error("Quantum box open error")]
    QuantumBoxOpenError,
    #[error("Cryptography error: {0}")]
    CryptoError(#[from] alkali::AlkaliError),
    #[error("Previous key not found error")]
    PreviousKeyNotFound,
    #[error("Private key not found error")]
    PrivateKeyNotFound,
    #[error("Base64 decoding error")]
    Base64DecodeError,
    #[error(transparent)]
    SerdeError(#[from] serde_json::error::Error),
    #[error("Failed to parse decrypted share: {0}")]
    ShareParsingError(String),
    #[error("Secret rotated concurrently during load")]
    SecretRotationInProgress,
    #[error("Timed out loading keys from Secrets Manager after {0:?}")]
    KeyLoadTimeout(Duration),
}

impl From<SdkError<GetSecretValueError>> for SharesDecodingError {
    fn from(value: SdkError<GetSecretValueError>) -> Self {
        Self::SecretsManagerError(Box::new(value))
    }
}

impl SharesDecodingError {
    /// Returns `true` when the error is an AWS Secrets Manager `ResourceNotFoundException`.
    pub fn is_resource_not_found(&self) -> bool {
        matches!(
            self,
            Self::SecretsManagerError(err)
                if matches!(
                    err.as_ref(),
                    SdkError::ServiceError(service_err)
                        if service_err.err().is_resource_not_found_exception()
                )
        )
    }
}

/// Loaded once and shared by server tasks through `Arc`; secret bytes are not cloned.
/// Explicit zeroization requires exclusive access. Drop wipes the last owner's keys.
#[derive(Debug)]
pub struct SharesEncryptionKeyPairs {
    pub current_key_pair: SharesEncryptionKeyPair,
    pub previous_key_pair: Option<SharesEncryptionKeyPair>,
    pub quantum_box_key_pairs: Option<QuantumBoxKeyPairs>,
}

impl Zeroize for SharesEncryptionKeyPairs {
    fn zeroize(&mut self) {
        self.current_key_pair.zeroize();
        self.previous_key_pair.zeroize();
        self.quantum_box_key_pairs.zeroize();
    }
}

impl Drop for SharesEncryptionKeyPairs {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl SharesEncryptionKeyPairs {
    /// Load legacy ECDH encryption key pairs from AWS Secrets Manager.
    ///
    /// # Arguments
    /// * `client` - AWS Secrets Manager client
    /// * `environment` - Environment name (e.g., "dev", "stage", "prod")
    /// * `service_name` - Service name for the secret path (e.g., "face-ampc", "deep-identifier", "iris-mpc")
    /// * `party_id` - Party ID (0, 1, or 2)
    pub async fn from_storage(
        client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
    ) -> Result<Self, SharesDecodingError> {
        Self::from_storage_ecdh_with_timeout(
            client,
            environment,
            service_name,
            party_id,
            DEFAULT_KEY_LOAD_TIMEOUT,
        )
        .await
    }

    async fn from_storage_ecdh_with_timeout(
        client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
        timeout: Duration,
    ) -> Result<Self, SharesDecodingError> {
        with_key_load_timeout(
            timeout,
            Self::load_ecdh_from_storage(client, environment, service_name, party_id),
        )
        .await
    }

    async fn load_ecdh_from_storage(
        client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
    ) -> Result<Self, SharesDecodingError> {
        let ecdh_secret_id = ecdh_private_key_secret_id(environment, service_name, party_id);
        let Some((current_sk_b64_string, previous_sk_b64_string)) =
            download_current_and_previous_secrets(&client, &ecdh_secret_id, "ECDH", true).await?
        else {
            unreachable!("required secret load must either succeed or return Err")
        };

        Self::from_b64_private_key_zeroizing(current_sk_b64_string, previous_sk_b64_string)
    }

    /// Load legacy ECDH encryption key pairs together with Quantum Box keys from
    /// AWS Secrets Manager.
    ///
    /// `ecdh_client` and `quantum_box_client` may point to different AWS regions
    /// when legacy ECDH secrets and Quantum Box secrets live in separate regions.
    /// When `require_quantum_box` is `false` and the Quantum Box secret does not
    /// exist (`ResourceNotFoundException`), this logs a warning and continues with
    /// legacy ECDH keys only; non-`ResourceNotFoundException` errors always fail.
    ///
    /// The full key load (both ECDH and Quantum Box secrets) is bounded by
    /// [`DEFAULT_KEY_LOAD_TIMEOUT`].
    pub async fn from_storage_with_quantum_box(
        ecdh_client: SecretsManagerClient,
        quantum_box_client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
        require_quantum_box: bool,
    ) -> Result<Self, SharesDecodingError> {
        Self::from_storage_with_timeout(
            ecdh_client,
            quantum_box_client,
            environment,
            service_name,
            party_id,
            require_quantum_box,
            DEFAULT_KEY_LOAD_TIMEOUT,
        )
        .await
    }

    async fn from_storage_with_timeout(
        ecdh_client: SecretsManagerClient,
        quantum_box_client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
        require_quantum_box: bool,
        timeout: Duration,
    ) -> Result<Self, SharesDecodingError> {
        with_key_load_timeout(timeout, async {
            let key_pairs =
                Self::load_ecdh_from_storage(ecdh_client, environment, service_name, party_id)
                    .await?;
            let quantum_box_key_pairs = QuantumBoxKeyPairs::load_from_storage(
                quantum_box_client,
                environment,
                service_name,
                party_id,
                require_quantum_box,
            )
            .await?;

            Ok(key_pairs.with_quantum_box_key_pairs(quantum_box_key_pairs))
        })
        .await
    }

    pub fn from_b64_private_key_strings(
        current_sk_b64_string: String,
        previous_sk_b64_string: String,
    ) -> Result<Self, SharesDecodingError> {
        let current = Zeroizing::new(current_sk_b64_string);
        let previous =
            (!previous_sk_b64_string.is_empty()).then(|| Zeroizing::new(previous_sk_b64_string));
        Self::from_b64_private_key_zeroizing(current, previous)
    }

    fn from_b64_private_key_zeroizing(
        current_sk_b64_string: Zeroizing<String>,
        previous_sk_b64_string: Option<Zeroizing<String>>,
    ) -> Result<Self, SharesDecodingError> {
        let current_key_pair =
            SharesEncryptionKeyPair::from_b64_private_key_zeroizing(current_sk_b64_string)?;

        let previous_key_pair = match previous_sk_b64_string {
            Some(prev) => Some(SharesEncryptionKeyPair::from_b64_private_key_zeroizing(
                prev,
            )?),
            None => None,
        };
        Ok(SharesEncryptionKeyPairs {
            current_key_pair,
            previous_key_pair,
            quantum_box_key_pairs: None,
        })
    }

    pub fn with_quantum_box_key_pairs(
        mut self,
        quantum_box_key_pairs: Option<QuantumBoxKeyPairs>,
    ) -> Self {
        self.quantum_box_key_pairs = quantum_box_key_pairs;
        self
    }
}

/// Outcome of attempting to open a ciphertext with configured Quantum Box keys.
pub enum QuantumBoxOpenOutcome {
    Opened {
        plaintext: Vec<u8>,
        key_stage: KeyStage,
    },
    /// Ciphertext does not carry valid Quantum Box header/encapsulation framing
    /// (for example, a legacy Curve25519 sealed box).
    NotQuantumBox,
    /// Ciphertext matched Quantum Box framing, but could not be opened by any
    /// configured Quantum Box secret key.
    OpenFailed,
}

/// Current and optional previous Quantum Box (X-Wing) decryption keys.
#[derive(Debug)]
pub struct QuantumBoxKeyPairs {
    pub current_key_pair: QuantumBoxKeyPair,
    pub previous_key_pair: Option<QuantumBoxKeyPair>,
}

impl Zeroize for QuantumBoxKeyPairs {
    fn zeroize(&mut self) {
        self.current_key_pair.zeroize();
        self.previous_key_pair.zeroize();
    }
}

impl Drop for QuantumBoxKeyPairs {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl QuantumBoxKeyPairs {
    /// Load Quantum Box decryption keys from AWS Secrets Manager at
    /// `{environment}/{service_name}/quantum-box-private-key-{party_id}`.
    ///
    /// Bounded by [`DEFAULT_KEY_LOAD_TIMEOUT`].
    pub async fn from_storage(
        client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
        required: bool,
    ) -> Result<Option<Self>, SharesDecodingError> {
        Self::from_storage_with_timeout(
            client,
            environment,
            service_name,
            party_id,
            required,
            DEFAULT_KEY_LOAD_TIMEOUT,
        )
        .await
    }

    async fn from_storage_with_timeout(
        client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
        required: bool,
        timeout: Duration,
    ) -> Result<Option<Self>, SharesDecodingError> {
        with_key_load_timeout(
            timeout,
            Self::load_from_storage(client, environment, service_name, party_id, required),
        )
        .await
    }

    async fn load_from_storage(
        client: SecretsManagerClient,
        environment: &str,
        service_name: &str,
        party_id: usize,
        required: bool,
    ) -> Result<Option<Self>, SharesDecodingError> {
        let secret_id = quantum_box_private_key_secret_id(environment, service_name, party_id);
        let Some((current_seed_b64, previous_seed_b64)) =
            download_current_and_previous_secrets(&client, &secret_id, "Quantum Box", required)
                .await?
        else {
            return Ok(None);
        };

        let key_pairs = Self::from_b64_seed_zeroizing(current_seed_b64, previous_seed_b64)?;
        tracing::info!(
            secret_id = %secret_id,
            has_previous_key = key_pairs.previous_key_pair.is_some(),
            "Loaded Quantum Box share decryption keys"
        );
        Ok(Some(key_pairs))
    }

    pub fn from_b64_seed_strings(
        current_seed_b64: String,
        previous_seed_b64: Option<String>,
    ) -> Result<Self, SharesDecodingError> {
        Self::from_b64_seed_zeroizing(
            Zeroizing::new(current_seed_b64),
            previous_seed_b64.map(Zeroizing::new),
        )
    }

    fn from_b64_seed_zeroizing(
        current_seed_b64: Zeroizing<String>,
        previous_seed_b64: Option<Zeroizing<String>>,
    ) -> Result<Self, SharesDecodingError> {
        let current_key_pair = QuantumBoxKeyPair::from_b64_seed_zeroizing(current_seed_b64)?;
        let previous_key_pair = match previous_seed_b64 {
            Some(prev) => Some(QuantumBoxKeyPair::from_b64_seed_zeroizing(prev)?),
            None => None,
        };
        Ok(Self {
            current_key_pair,
            previous_key_pair,
        })
    }

    pub fn try_open(&self, code: &[u8]) -> QuantumBoxOpenOutcome {
        self.try_open_with_info(code, None)
    }

    fn try_open_with_info(&self, code: &[u8], info: Option<&[u8]>) -> QuantumBoxOpenOutcome {
        match self.current_key_pair.try_unseal_with_info(code, info) {
            Ok(plaintext) => QuantumBoxOpenOutcome::Opened {
                plaintext,
                key_stage: KeyStage::Current,
            },
            Err(
                quantum_box::Error::EmptyCiphertext
                | quantum_box::Error::Decode
                | quantum_box::Error::UnsupportedVersion(_)
                | quantum_box::Error::UnsupportedSuite,
            ) => QuantumBoxOpenOutcome::NotQuantumBox,
            Err(_) => {
                if let Some(previous) = &self.previous_key_pair {
                    if let Ok(plaintext) = previous.try_unseal_with_info(code, info) {
                        return QuantumBoxOpenOutcome::Opened {
                            plaintext,
                            key_stage: KeyStage::Previous,
                        };
                    }
                }
                QuantumBoxOpenOutcome::OpenFailed
            }
        }
    }
}

/// Single Quantum Box (X-Wing) secret key derived from a 32-byte seed.
pub struct QuantumBoxKeyPair {
    secret_key: Option<quantum_box::SecretKey>,
}

impl fmt::Debug for QuantumBoxKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuantumBoxKeyPair")
            .field("configured", &self.secret_key.is_some())
            .finish_non_exhaustive()
    }
}

impl Zeroize for QuantumBoxKeyPair {
    fn zeroize(&mut self) {
        // Dropping `quantum_box::SecretKey` invokes its `ZeroizeOnDrop` impl,
        // wiping the underlying `x_wing::DecapsulationKey`.
        self.secret_key = None;
    }
}

impl Drop for QuantumBoxKeyPair {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl QuantumBoxKeyPair {
    pub fn from_b64_seed_string(seed_b64: String) -> Result<Self, SharesDecodingError> {
        Self::from_b64_seed_zeroizing(Zeroizing::new(seed_b64))
    }

    fn from_b64_seed_zeroizing(seed_b64: Zeroizing<String>) -> Result<Self, SharesDecodingError> {
        let seed_bytes = decode_base64_zeroizing(seed_b64.as_bytes())?;
        if seed_bytes.len() != QUANTUM_BOX_SEED_LENGTH {
            return Err(SharesDecodingError::ParsingKeyError);
        }
        let mut seed = Zeroizing::new([0u8; QUANTUM_BOX_SEED_LENGTH]);
        seed.copy_from_slice(&seed_bytes);
        Ok(Self {
            secret_key: Some(quantum_box::SecretKey::from_seed(&seed)),
        })
    }

    pub fn public_key(&self) -> Result<quantum_box::PublicKey, SharesDecodingError> {
        self.secret_key
            .as_ref()
            .map(quantum_box::SecretKey::public_key)
            .ok_or(SharesDecodingError::PrivateKeyNotFound)
    }

    pub fn open_quantum_box(&self, code: &[u8]) -> Result<Vec<u8>, SharesDecodingError> {
        self.try_unseal(code)
            .map_err(|_| SharesDecodingError::QuantumBoxOpenError)
    }

    pub fn try_unseal(&self, code: &[u8]) -> Result<Vec<u8>, quantum_box::Error> {
        self.try_unseal_with_info(code, None)
    }

    fn try_unseal_with_info(
        &self,
        code: &[u8],
        info: Option<&[u8]>,
    ) -> Result<Vec<u8>, quantum_box::Error> {
        let Some(secret_key) = self.secret_key.as_ref() else {
            return Err(quantum_box::Error::Unseal);
        };
        quantum_box::SecretKey::unseal(secret_key, code, info)
    }
}

/// Legacy Curve25519 sealed-box keypair.
pub struct SharesEncryptionKeyPair {
    keypair: Keypair,
}

impl fmt::Debug for SharesEncryptionKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharesEncryptionKeyPair")
            .field("pk", &self.keypair.public_key)
            .finish_non_exhaustive()
    }
}

impl Zeroize for SharesEncryptionKeyPair {
    fn zeroize(&mut self) {
        self.keypair.public_key.zeroize();
        self.keypair.private_key.as_mut().zeroize();
    }
}

impl Drop for SharesEncryptionKeyPair {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl SharesEncryptionKeyPair {
    pub fn from_b64_private_key_string(sk: String) -> Result<Self, SharesDecodingError> {
        Self::from_b64_private_key_zeroizing(Zeroizing::new(sk))
    }

    fn from_b64_private_key_zeroizing(sk: Zeroizing<String>) -> Result<Self, SharesDecodingError> {
        // Parse the secret string - it might be JSON with a "private-key" field
        let sk_b64 = if sk.trim().starts_with('{') {
            #[derive(serde::Deserialize)]
            struct WrappedPrivateKey {
                #[serde(rename = "private-key", deserialize_with = "deserialize_private_key")]
                private_key: Zeroizing<String>,
            }

            fn deserialize_private_key<'de, D>(
                deserializer: D,
            ) -> Result<Zeroizing<String>, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                serde::Deserialize::deserialize(deserializer).map(Zeroizing::new)
            }

            let wrapped: WrappedPrivateKey =
                serde_json::from_str(&sk).map_err(|_| SharesDecodingError::ParsingKeyError)?;
            wrapped.private_key
        } else {
            sk
        };

        let sk_bytes = decode_base64_zeroizing(sk_b64.as_bytes())
            .map_err(SharesDecodingError::DecodingError)?;
        if sk_bytes.len() != seal::PRIVATE_KEY_LENGTH {
            return Err(SharesDecodingError::ParsingKeyError);
        }

        let private_key = PrivateKey::try_from(sk_bytes.as_slice())?;
        let public_key = private_key.public_key()?;
        Ok(Self {
            keypair: Keypair {
                public_key,
                private_key,
            },
        })
    }

    pub fn public_key(&self) -> &seal::PublicKey {
        &self.keypair.public_key
    }

    pub fn open_sealed_box(&self, code: Vec<u8>) -> Result<Vec<u8>, SharesDecodingError> {
        self.open_sealed_box_slice(&code)
    }

    pub fn open_sealed_box_slice(&self, code: &[u8]) -> Result<Vec<u8>, SharesDecodingError> {
        let plaintext_len = code
            .len()
            .checked_sub(seal::OVERHEAD_LENGTH)
            .ok_or(SharesDecodingError::SealedBoxOpenError)?;
        let mut decrypted = Zeroizing::new(vec![0; plaintext_len]);
        seal::decrypt(code, &self.keypair, &mut decrypted).map_err(|error| {
            if error == alkali::AlkaliError::SealError(SealError::DecryptionFailed) {
                SharesDecodingError::SealedBoxOpenError
            } else {
                SharesDecodingError::CryptoError(error)
            }
        })?;
        Ok(std::mem::take(&mut *decrypted))
    }
}

fn decode_base64_zeroizing(input: &[u8]) -> Result<Zeroizing<Vec<u8>>, base64::DecodeError> {
    let mut decoded = Zeroizing::new(Vec::new());
    STANDARD.decode_vec(input, &mut decoded)?;
    Ok(decoded)
}

fn ecdh_private_key_secret_id(env: &str, service_name: &str, party_id: usize) -> String {
    format!("{env}/{service_name}/ecdh-private-key-{party_id}")
}

fn quantum_box_private_key_secret_id(env: &str, service_name: &str, party_id: usize) -> String {
    format!("{env}/{service_name}/quantum-box-private-key-{party_id}")
}

type LoadedSecretPair = (Zeroizing<String>, Option<Zeroizing<String>>);

async fn with_key_load_timeout<T, F>(timeout: Duration, fut: F) -> Result<T, SharesDecodingError>
where
    F: std::future::Future<Output = Result<T, SharesDecodingError>>,
{
    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        tracing::error!(
            timeout_secs = timeout.as_secs_f64(),
            "Timed out loading share encryption keys from Secrets Manager"
        );
        SharesDecodingError::KeyLoadTimeout(timeout)
    })?
}

/// Download `AWSCURRENT` and optional `AWSPREVIOUS` for `secret_id` from one
/// consistent rotation view.
///
/// After reading `AWSPREVIOUS`, re-reads `AWSCURRENT` to confirm no rotation
/// completed during the load. If `AWSCURRENT` changed (including across
/// single or multiple rotations), reloads `AWSPREVIOUS` against the newer
/// `AWSCURRENT` up to `MAX_ROTATION_RELOAD_ATTEMPTS` times. Fails with
/// [`SharesDecodingError::SecretRotationInProgress`] if the retry budget is
/// exhausted rather than returning an unverified pair.
async fn download_current_and_previous_secrets(
    client: &SecretsManagerClient,
    secret_id: &str,
    key_kind: &str,
    required: bool,
) -> Result<Option<LoadedSecretPair>, SharesDecodingError> {
    let mut current = match download_secret_from_asm(client, secret_id, CURRENT_SECRET_LABEL).await
    {
        Ok(secret) => secret,
        Err(e) if !required && e.is_resource_not_found() => {
            tracing::warn!(
                secret_id = %secret_id,
                key_kind = %key_kind,
                "Private key secret not found; continuing without this key set"
            );
            return Ok(None);
        }
        Err(e) => return Err(e),
    };

    for attempt in 0..MAX_ROTATION_RELOAD_ATTEMPTS {
        let previous = download_optional_previous_secret(client, secret_id, key_kind).await?;
        let confirmed_current =
            download_secret_from_asm(client, secret_id, CURRENT_SECRET_LABEL).await?;

        if confirmed_current.as_str() == current.as_str() {
            return Ok(Some((current, previous)));
        }

        tracing::info!(
            secret_id = %secret_id,
            key_kind = %key_kind,
            attempt = attempt + 1,
            "Detected key rotation during Secrets Manager load; reloading AWSPREVIOUS"
        );
        current = confirmed_current;
    }

    tracing::error!(
        secret_id = %secret_id,
        key_kind = %key_kind,
        attempts = MAX_ROTATION_RELOAD_ATTEMPTS,
        "Secret rotated concurrently across all reload attempts"
    );
    Err(SharesDecodingError::SecretRotationInProgress)
}

async fn download_optional_previous_secret(
    client: &SecretsManagerClient,
    secret_id: &str,
    key_kind: &str,
) -> Result<Option<Zeroizing<String>>, SharesDecodingError> {
    match download_secret_from_asm(client, secret_id, PREVIOUS_SECRET_LABEL).await {
        Ok(secret) => Ok(Some(secret)),
        Err(e) if e.is_resource_not_found() => {
            tracing::warn!(
                secret_id = %secret_id,
                version_stage = PREVIOUS_SECRET_LABEL,
                key_kind = %key_kind,
                "Previous private key version not found; continuing with current key only"
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

async fn download_secret_from_asm(
    client: &SecretsManagerClient,
    secret_id: &str,
    version_stage: &str,
) -> Result<Zeroizing<String>, SharesDecodingError> {
    tracing::info!(
        secret_id = %secret_id,
        version_stage = %version_stage,
        region = ?client.config().region().map(|r| r.as_ref()),
        "Downloading private key from Secrets Manager"
    );

    match client
        .get_secret_value()
        .secret_id(secret_id)
        .version_stage(version_stage)
        .send()
        .await
    {
        Ok(secret_key_output) => match secret_key_output.secret_string {
            Some(data) => Ok(Zeroizing::new(data)),
            None => Err(SharesDecodingError::SecretStringNotFound),
        },
        Err(e) => Err(e.into()),
    }
}

/// Decrypt a base64-encoded encrypted share and deserialize it into a type `T`.
///
/// Supports Quantum Box decryption (when configured) with automatic fallback
/// to legacy Curve25519 sealed-box decryption during migration.
///
/// # Type Parameters
/// * `T` - The type to deserialize the decrypted share into (must implement `DeserializeOwned`)
///
/// # Arguments
/// * `encrypted_share_b64` - Base64-encoded encrypted share
/// * `key_pairs` - Encryption key pairs (legacy ECDH and optional Quantum Box)
pub fn decrypt_share<T: DeserializeOwned>(
    encrypted_share_b64: String,
    key_pairs: &SharesEncryptionKeyPairs,
) -> Result<T, SharesDecodingError> {
    // Base64 decode the encrypted share
    let share_bytes = STANDARD
        .decode(encrypted_share_b64.as_bytes())
        .map_err(|_| SharesDecodingError::Base64DecodeError)?;

    let decrypted_bytes = decrypt_binary_share(share_bytes, key_pairs)?;

    // Parse the decrypted JSON string
    let json_string = String::from_utf8(decrypted_bytes)
        .map_err(SharesDecodingError::DecodedShareParsingToUTF8Error)?;

    // Parse the JSON into type T
    let share: T = serde_json::from_str(&json_string).map_err(|e| {
        SharesDecodingError::ShareParsingError(format!("Failed to parse share JSON: {}", e))
    })?;

    Ok(share)
}

/// Decrypt a binary share and return the decrypted bytes.
///
/// Supports Quantum Box decryption (when configured) with automatic fallback
/// to legacy Curve25519 sealed-box decryption during migration.
pub fn decrypt_binary_share(
    share_bytes: Vec<u8>,
    key_pairs: &SharesEncryptionKeyPairs,
) -> Result<Vec<u8>, SharesDecodingError> {
    decrypt_binary_share_with_info(&share_bytes, key_pairs).map(|d| d.plaintext)
}

/// Decrypt a binary share and return the decrypted bytes along with the scheme
/// and key version stage that succeeded.
/// Quantum Box ciphertexts are opened with empty HPKE `info`.
pub fn decrypt_binary_share_with_info(
    share_bytes: &[u8],
    key_pairs: &SharesEncryptionKeyPairs,
) -> Result<DecryptedShare, SharesDecodingError> {
    decrypt_binary_share_with_quantum_box_info(share_bytes, key_pairs, None)
}

/// Decrypt a binary share with caller-supplied Quantum Box HPKE `info`, and
/// return the plaintext, scheme, and key version stage that succeeded.
///
/// Use the same public protocol context bytes supplied by the sealer. The context
/// applies to both Quantum Box key stages. Pass `None` for an empty context.
/// Keep the context within the Quantum Box size limit, including during legacy
/// ECDH coexistence.
///
/// When Quantum Box keys are configured and the ciphertext matches Quantum Box
/// framing, failure to open with the configured Quantum Box keys returns
/// [`SharesDecodingError::QuantumBoxOpenError`] immediately without falling
/// back to an empty context or legacy ECDH.
pub fn decrypt_binary_share_with_quantum_box_info(
    share_bytes: &[u8],
    key_pairs: &SharesEncryptionKeyPairs,
    quantum_box_info: Option<&[u8]>,
) -> Result<DecryptedShare, SharesDecodingError> {
    if let Some(qb_keys) = &key_pairs.quantum_box_key_pairs {
        match qb_keys.try_open_with_info(share_bytes, quantum_box_info) {
            QuantumBoxOpenOutcome::Opened {
                plaintext,
                key_stage,
            } => {
                metrics::counter!(
                    "share_decryption",
                    "scheme" => DecryptionScheme::QuantumBox.as_str(),
                    "key_stage" => key_stage.as_str(),
                )
                .increment(1);
                return Ok(DecryptedShare {
                    plaintext,
                    scheme: DecryptionScheme::QuantumBox,
                    key_stage,
                });
            }
            QuantumBoxOpenOutcome::NotQuantumBox => {}
            QuantumBoxOpenOutcome::OpenFailed => {
                return Err(SharesDecodingError::QuantumBoxOpenError);
            }
        }
    }

    let (plaintext, key_stage) = decrypt_legacy_sealed_box(share_bytes, key_pairs)?;
    metrics::counter!(
        "share_decryption",
        "scheme" => DecryptionScheme::Ecdh.as_str(),
        "key_stage" => key_stage.as_str(),
    )
    .increment(1);
    Ok(DecryptedShare {
        plaintext,
        scheme: DecryptionScheme::Ecdh,
        key_stage,
    })
}

fn decrypt_legacy_sealed_box(
    share_bytes: &[u8],
    key_pairs: &SharesEncryptionKeyPairs,
) -> Result<(Vec<u8>, KeyStage), SharesDecodingError> {
    match key_pairs
        .current_key_pair
        .open_sealed_box_slice(share_bytes)
    {
        Ok(bytes) => Ok((bytes, KeyStage::Current)),
        Err(SharesDecodingError::SealedBoxOpenError) => {
            let previous_key_pair = key_pairs
                .previous_key_pair
                .as_ref()
                .ok_or(SharesDecodingError::PreviousKeyNotFound)?;
            let bytes = previous_key_pair.open_sealed_box_slice(share_bytes)?;
            Ok((bytes, KeyStage::Previous))
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        extract::State,
        http::{header, StatusCode},
        response::IntoResponse,
        routing::post,
        Router,
    };
    use std::{collections::BTreeMap, sync::Arc};

    // Synthetic native-libsodium fixture, generated with crypto_box_seed_keypair
    // from seed bytes 0..31 and crypto_box_seal (the sodiumoxide construction).
    const SECRET: &str = "PZTupJxYCu+BaTV2K+BJVZ1tFEDe3hLmoSXxhB//jm8=";
    const PUBLIC: &str = "RwHQhIhFH1RaQJ+1iuPlhYHKQKw/fxFGmM1x3qxzygE=";
    const CIPHERTEXT: &str = "tYslsdK1fan3ZTcJfhqRpv1McqHvOrkpkyVgxvbHc13vpTUfSy+nCvqcHZl/E8kJu40kKpk6Q5eWeMjpEwDbeFS8zvuJ/r6g4d4CT/shyp3l5R+2F2A/HyjZusSnwQ==";
    const MESSAGE: &[u8] = b"synthetic sodiumoxide-compatible share fixture";

    fn seal_for(message: &[u8], public_key: &seal::PublicKey) -> Vec<u8> {
        let mut ciphertext = vec![0; message.len() + seal::OVERHEAD_LENGTH];
        seal::encrypt(message, public_key, &mut ciphertext).expect("encryption failed");
        ciphertext
    }

    #[test]
    fn imports_existing_private_key_and_opens_native_sealed_box() {
        let key = SharesEncryptionKeyPair::from_b64_private_key_string(SECRET.into()).unwrap();
        assert_eq!(STANDARD.encode(key.public_key()), PUBLIC);
        assert_eq!(
            key.open_sealed_box(STANDARD.decode(CIPHERTEXT).unwrap())
                .unwrap(),
            MESSAGE
        );
    }

    #[test]
    fn rejects_invalid_private_key_encoding_and_lengths() {
        assert!(matches!(
            SharesEncryptionKeyPair::from_b64_private_key_string("!".into()),
            Err(SharesDecodingError::DecodingError(_))
        ));
        for len in [0, 31, 33, 64] {
            assert!(matches!(
                SharesEncryptionKeyPair::from_b64_private_key_string(STANDARD.encode(vec![1; len])),
                Err(SharesDecodingError::ParsingKeyError)
            ));
        }
    }

    #[test]
    fn supports_json_wrapped_ecdh_private_key() {
        let wrapped = serde_json::json!({ "private-key": SECRET }).to_string();
        let key = SharesEncryptionKeyPair::from_b64_private_key_string(wrapped).unwrap();
        assert_eq!(STANDARD.encode(key.public_key()), PUBLIC);
    }

    #[test]
    fn supports_escaped_json_wrapped_ecdh_private_key() {
        let escaped = SECRET.replace('=', r"\u003d");
        let wrapped = format!(r#"{{"private-key":"{escaped}","version":1}}"#);
        let key = SharesEncryptionKeyPair::from_b64_private_key_string(wrapped).unwrap();
        assert_eq!(STANDARD.encode(key.public_key()), PUBLIC);
    }

    #[test]
    fn rejects_invalid_json_wrapped_ecdh_private_keys() {
        for wrapped in [
            r#"{"other-key":"unused"}"#.to_owned(),
            r#"{"private-key":123}"#.to_owned(),
            format!(r#"{{"private-key":"{SECRET}"}} trailing"#),
        ] {
            assert!(matches!(
                SharesEncryptionKeyPair::from_b64_private_key_string(wrapped),
                Err(SharesDecodingError::ParsingKeyError)
            ));
        }
    }

    #[test]
    fn rejects_wrong_key_tampering_and_truncated_ciphertexts() {
        let key = SharesEncryptionKeyPair::from_b64_private_key_string(SECRET.into()).unwrap();
        let ciphertext = STANDARD.decode(CIPHERTEXT).unwrap();
        let wrong = SharesEncryptionKeyPair::from_b64_private_key_string(STANDARD.encode([42; 32]))
            .unwrap();
        assert!(matches!(
            wrong.open_sealed_box(ciphertext.clone()),
            Err(SharesDecodingError::SealedBoxOpenError)
        ));
        for i in 0..ciphertext.len() {
            let mut changed = ciphertext.clone();
            changed[i] ^= 1;
            assert!(matches!(
                key.open_sealed_box(changed),
                Err(SharesDecodingError::SealedBoxOpenError)
            ));
            assert!(matches!(
                key.open_sealed_box(ciphertext[..i].to_vec()),
                Err(SharesDecodingError::SealedBoxOpenError)
            ));
        }
    }

    #[test]
    fn explicit_zeroize_clears_hardened_key_and_debug_omits_secret() {
        let mut key = SharesEncryptionKeyPair::from_b64_private_key_string(SECRET.into()).unwrap();
        assert_eq!(
            format!("{key:?}"),
            format!(
                "SharesEncryptionKeyPair {{ pk: {:?}, .. }}",
                key.keypair.public_key
            )
        );
        key.zeroize();
        assert_eq!(key.keypair.public_key, [0; 32]);
        assert_eq!(&key.keypair.private_key[..], &[0; 32]);
    }

    #[test]
    fn empty_plaintext_round_trips() {
        let key = SharesEncryptionKeyPair::from_b64_private_key_string(SECRET.into()).unwrap();
        let ciphertext = seal_for(b"", key.public_key());
        assert_eq!(key.open_sealed_box(ciphertext).unwrap(), b"");
    }

    #[test]
    fn decrypts_with_current_key() {
        let current = Keypair::generate().unwrap();
        let current_b64 = STANDARD.encode(current.private_key.as_ref());
        let key_pairs =
            SharesEncryptionKeyPairs::from_b64_private_key_strings(current_b64, String::new())
                .expect("failed to build key pairs");
        let plaintext = b"hello binary share".to_vec();
        let ciphertext = seal_for(&plaintext, &current.public_key);
        let decrypted =
            decrypt_binary_share_with_info(&ciphertext, &key_pairs).expect("decryption failed");
        assert_eq!(decrypted.plaintext, plaintext);
        assert_eq!(decrypted.scheme, DecryptionScheme::Ecdh);
        assert_eq!(decrypted.key_stage, KeyStage::Current);
    }

    #[test]
    fn falls_back_to_previous_key() {
        let current = Keypair::generate().unwrap();
        let current_b64 = STANDARD.encode(current.private_key.as_ref());
        let previous = Keypair::generate().unwrap();
        let previous_b64 = STANDARD.encode(previous.private_key.as_ref());
        let key_pairs =
            SharesEncryptionKeyPairs::from_b64_private_key_strings(current_b64, previous_b64)
                .expect("failed to build key pairs");
        let plaintext = b"sealed with the previous key".to_vec();
        let ciphertext = seal_for(&plaintext, &previous.public_key);

        let decrypted =
            decrypt_binary_share_with_info(&ciphertext, &key_pairs).expect("decryption failed");
        assert_eq!(decrypted.plaintext, plaintext);
        assert_eq!(decrypted.scheme, DecryptionScheme::Ecdh);
        assert_eq!(decrypted.key_stage, KeyStage::Previous);
    }

    #[test]
    fn errors_with_previous_key_not_found_when_no_previous() {
        let current = Keypair::generate().unwrap();
        let current_b64 = STANDARD.encode(current.private_key.as_ref());
        // Seal with an unrelated key so the current key pair cannot open it.
        let unrelated = Keypair::generate().unwrap();
        let ciphertext = seal_for(b"unopenable", &unrelated.public_key);

        let key_pairs =
            SharesEncryptionKeyPairs::from_b64_private_key_strings(current_b64, String::new())
                .expect("failed to build key pairs");
        let err = decrypt_binary_share(ciphertext, &key_pairs).unwrap_err();
        assert!(matches!(err, SharesDecodingError::PreviousKeyNotFound));
    }

    #[test]
    fn errors_with_sealed_box_open_when_neither_key_matches() {
        let current = Keypair::generate().unwrap();
        let current_b64 = STANDARD.encode(current.private_key.as_ref());
        let previous = Keypair::generate().unwrap();
        let previous_b64 = STANDARD.encode(previous.private_key.as_ref());
        let key_pairs =
            SharesEncryptionKeyPairs::from_b64_private_key_strings(current_b64, previous_b64)
                .expect("failed to build key pairs");
        let unrelated = Keypair::generate().unwrap();
        let ciphertext = seal_for(b"unopenable", &unrelated.public_key);
        let err = decrypt_binary_share(ciphertext, &key_pairs).unwrap_err();
        assert!(matches!(err, SharesDecodingError::SealedBoxOpenError));
    }

    #[test]
    fn quantum_box_seed_round_trips_and_rejects_invalid_inputs() {
        let seed_b64 = STANDARD.encode([7u8; QUANTUM_BOX_SEED_LENGTH]);
        let key = QuantumBoxKeyPair::from_b64_seed_string(seed_b64).unwrap();
        let pk = key.public_key().unwrap();

        let ciphertext = quantum_box::PublicKey::seal(&pk, MESSAGE, None).unwrap();
        assert_eq!(key.open_quantum_box(&ciphertext).unwrap(), MESSAGE);

        // Empty plaintext round-trip.
        let empty_ct = quantum_box::PublicKey::seal(&pk, b"", None).unwrap();
        assert_eq!(key.open_quantum_box(&empty_ct).unwrap(), b"");

        // Wrong key, tampered ciphertext, and truncated ciphertext fail.
        let wrong = QuantumBoxKeyPair::from_b64_seed_string(STANDARD.encode([9u8; 32])).unwrap();
        assert!(matches!(
            wrong.open_quantum_box(&ciphertext),
            Err(SharesDecodingError::QuantumBoxOpenError)
        ));
        let mut tampered = ciphertext.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(matches!(
            key.open_quantum_box(&tampered),
            Err(SharesDecodingError::QuantumBoxOpenError)
        ));
        assert!(matches!(
            key.open_quantum_box(&ciphertext[..10]),
            Err(SharesDecodingError::QuantumBoxOpenError)
        ));

        // Invalid base64 and wrong seed lengths fail.
        assert!(matches!(
            QuantumBoxKeyPair::from_b64_seed_string("!".into()),
            Err(SharesDecodingError::DecodingError(_))
        ));
        for len in [0, 31, 33, 64] {
            assert!(matches!(
                QuantumBoxKeyPair::from_b64_seed_string(STANDARD.encode(vec![1u8; len])),
                Err(SharesDecodingError::ParsingKeyError)
            ));
        }
    }

    #[test]
    fn quantum_box_explicit_zeroize_clears_key_and_debug_omits_secret() {
        let seed_b64 = STANDARD.encode([11u8; QUANTUM_BOX_SEED_LENGTH]);
        let mut key = QuantumBoxKeyPair::from_b64_seed_string(seed_b64).unwrap();
        let pk = key.public_key().unwrap();
        let ciphertext = quantum_box::PublicKey::seal(&pk, MESSAGE, None).unwrap();

        assert_eq!(
            format!("{key:?}"),
            "QuantumBoxKeyPair { configured: true, .. }"
        );
        key.zeroize();
        assert_eq!(
            format!("{key:?}"),
            "QuantumBoxKeyPair { configured: false, .. }"
        );
        assert!(matches!(
            key.open_quantum_box(&ciphertext),
            Err(SharesDecodingError::QuantumBoxOpenError)
        ));
    }

    #[test]
    fn quantum_box_info_must_match_for_both_key_stages() {
        const INFO: &[u8] = b"worldcoin/iris-share/v1";
        let qb_keys = QuantumBoxKeyPairs::from_b64_seed_strings(
            STANDARD.encode([0x11u8; 32]),
            Some(STANDARD.encode([0x22u8; 32])),
        )
        .unwrap();
        let public_keys = [
            (
                qb_keys.current_key_pair.public_key().unwrap(),
                KeyStage::Current,
            ),
            (
                qb_keys
                    .previous_key_pair
                    .as_ref()
                    .unwrap()
                    .public_key()
                    .unwrap(),
                KeyStage::Previous,
            ),
        ];
        let key_pairs =
            SharesEncryptionKeyPairs::from_b64_private_key_strings(SECRET.into(), SECRET.into())
                .unwrap()
                .with_quantum_box_key_pairs(Some(qb_keys));

        for (public_key, key_stage) in public_keys {
            let ciphertext =
                quantum_box::PublicKey::seal(&public_key, MESSAGE, Some(INFO)).unwrap();
            let opened =
                decrypt_binary_share_with_quantum_box_info(&ciphertext, &key_pairs, Some(INFO))
                    .unwrap();
            assert_eq!(opened.plaintext, MESSAGE);
            assert_eq!(opened.scheme, DecryptionScheme::QuantumBox);
            assert_eq!(opened.key_stage, key_stage);
            assert!(matches!(
                decrypt_binary_share_with_info(&ciphertext, &key_pairs),
                Err(SharesDecodingError::QuantumBoxOpenError)
            ));
            assert!(matches!(
                decrypt_binary_share_with_quantum_box_info(
                    &ciphertext,
                    &key_pairs,
                    Some(b"worldcoin/iris-share/v2")
                ),
                Err(SharesDecodingError::QuantumBoxOpenError)
            ));

            let empty_context = quantum_box::PublicKey::seal(&public_key, MESSAGE, None).unwrap();
            assert!(matches!(
                decrypt_binary_share_with_quantum_box_info(&empty_context, &key_pairs, Some(INFO)),
                Err(SharesDecodingError::QuantumBoxOpenError)
            ));
        }

        let legacy = STANDARD.decode(CIPHERTEXT).unwrap();
        let opened =
            decrypt_binary_share_with_quantum_box_info(&legacy, &key_pairs, Some(INFO)).unwrap();
        assert_eq!(opened.plaintext, MESSAGE);
        assert_eq!(opened.scheme, DecryptionScheme::Ecdh);
    }

    #[test]
    fn dual_decryption_supports_quantum_box_and_legacy_ecdh_current_and_previous() {
        let ecdh_current = Keypair::generate().unwrap();
        let ecdh_previous = Keypair::generate().unwrap();
        let qb_keys = QuantumBoxKeyPairs::from_b64_seed_strings(
            STANDARD.encode([0x11u8; 32]),
            Some(STANDARD.encode([0x22u8; 32])),
        )
        .unwrap();
        let qb_current_pk = qb_keys.current_key_pair.public_key().unwrap();
        let qb_previous_pk = qb_keys
            .previous_key_pair
            .as_ref()
            .unwrap()
            .public_key()
            .unwrap();

        let key_pairs = SharesEncryptionKeyPairs::from_b64_private_key_strings(
            STANDARD.encode(ecdh_current.private_key.as_ref()),
            STANDARD.encode(ecdh_previous.private_key.as_ref()),
        )
        .unwrap()
        .with_quantum_box_key_pairs(Some(qb_keys));

        // 1. Quantum Box current
        let qb_curr_ct = quantum_box::PublicKey::seal(&qb_current_pk, MESSAGE, None).unwrap();
        let res = decrypt_binary_share_with_info(&qb_curr_ct, &key_pairs).unwrap();
        assert_eq!(res.plaintext, MESSAGE);
        assert_eq!(res.scheme, DecryptionScheme::QuantumBox);
        assert_eq!(res.key_stage, KeyStage::Current);

        // 2. Quantum Box previous
        let qb_prev_ct = quantum_box::PublicKey::seal(&qb_previous_pk, MESSAGE, None).unwrap();
        let res = decrypt_binary_share_with_info(&qb_prev_ct, &key_pairs).unwrap();
        assert_eq!(res.plaintext, MESSAGE);
        assert_eq!(res.scheme, DecryptionScheme::QuantumBox);
        assert_eq!(res.key_stage, KeyStage::Previous);

        // 3. Legacy ECDH current
        let ecdh_curr_ct = seal_for(MESSAGE, &ecdh_current.public_key);
        let res = decrypt_binary_share_with_info(&ecdh_curr_ct, &key_pairs).unwrap();
        assert_eq!(res.plaintext, MESSAGE);
        assert_eq!(res.scheme, DecryptionScheme::Ecdh);
        assert_eq!(res.key_stage, KeyStage::Current);

        // 4. Legacy ECDH previous
        let ecdh_prev_ct = seal_for(MESSAGE, &ecdh_previous.public_key);
        let res = decrypt_binary_share_with_info(&ecdh_prev_ct, &key_pairs).unwrap();
        assert_eq!(res.plaintext, MESSAGE);
        assert_eq!(res.scheme, DecryptionScheme::Ecdh);
        assert_eq!(res.key_stage, KeyStage::Previous);

        // 5. Wrong Quantum Box key -> QuantumBoxOpenError
        let unrelated_qb_pk = quantum_box::SecretKey::from_seed(&[0x99u8; 32]).public_key();
        let wrong_qb_ct = quantum_box::PublicKey::seal(&unrelated_qb_pk, MESSAGE, None).unwrap();
        assert!(matches!(
            decrypt_binary_share(wrong_qb_ct, &key_pairs),
            Err(SharesDecodingError::QuantumBoxOpenError)
        ));

        // 6. Wrong ECDH key -> SealedBoxOpenError
        let unrelated_ecdh = Keypair::generate().unwrap();
        let wrong_ecdh_ct = seal_for(MESSAGE, &unrelated_ecdh.public_key);
        assert!(matches!(
            decrypt_binary_share(wrong_ecdh_ct, &key_pairs),
            Err(SharesDecodingError::SealedBoxOpenError)
        ));

        // 7. JSON decrypt_share works with Quantum Box too
        #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
        struct TestShare {
            value: String,
        }
        let share = TestShare {
            value: "hello-qb".to_string(),
        };
        let json = serde_json::to_string(&share).unwrap();
        let ct = quantum_box::PublicKey::seal(&qb_current_pk, json.as_bytes(), None).unwrap();
        let decrypted: TestShare = decrypt_share(STANDARD.encode(ct), &key_pairs).unwrap();
        assert_eq!(decrypted, share);
    }

    #[tokio::test]
    async fn tasks_share_hardened_storage_until_the_last_owner_drops() {
        use tokio::sync::oneshot;

        let keys = Arc::new(
            SharesEncryptionKeyPairs::from_b64_private_key_strings(SECRET.into(), String::new())
                .unwrap(),
        );
        let weak = Arc::downgrade(&keys);
        let storage = keys.current_key_pair.keypair.private_key.as_ptr() as usize;
        let worker_keys = Arc::clone(&keys);
        let (start, wait) = oneshot::channel();
        let task = tokio::spawn(async move {
            wait.await.unwrap();
            assert_eq!(
                worker_keys.current_key_pair.keypair.private_key.as_ptr() as usize,
                storage
            );
            worker_keys
                .current_key_pair
                .open_sealed_box(STANDARD.decode(CIPHERTEXT).unwrap())
                .unwrap()
        });
        assert_eq!(Arc::strong_count(&keys), 2);
        drop(keys);
        assert!(weak.upgrade().is_some());
        start.send(()).unwrap();
        assert_eq!(task.await.unwrap(), MESSAGE);
        // The final task owner releases the key set; Drop clears its private buffers.
        assert!(weak.upgrade().is_none());
    }

    #[derive(Clone)]
    enum MockSecretResponse {
        Ok(String),
        Err { error_type: String, message: String },
    }

    type MockSecretMap = BTreeMap<(String, String), MockSecretResponse>;

    #[test]
    fn decrypted_share_debug_omits_plaintext() {
        let share = DecryptedShare {
            plaintext: b"super-secret-biometric-share".to_vec(),
            scheme: DecryptionScheme::QuantumBox,
            key_stage: KeyStage::Current,
        };
        let rendered = format!("{share:?}");
        assert_eq!(
            rendered,
            "DecryptedShare { scheme: QuantumBox, key_stage: Current, plaintext_len: 28, .. }"
        );
        assert!(!rendered.contains("super-secret"));
    }

    fn extract_json_string_field(body: &str, field: &str) -> Option<String> {
        let needle = format!("\"{field}\"");
        let after_key = body.split_once(&needle)?.1.trim_start();
        let after_colon = after_key.strip_prefix(':')?.trim_start();
        let after_quote = after_colon.strip_prefix('"')?;
        let (value, _) = after_quote.split_once('"')?;
        Some(value.to_string())
    }

    async fn mock_asm_handler(
        State(secrets): State<Arc<MockSecretMap>>,
        body: Bytes,
    ) -> impl IntoResponse {
        let body_str = std::str::from_utf8(&body).unwrap_or_default();
        let secret_id = extract_json_string_field(body_str, "SecretId").unwrap_or_default();
        let version_stage = extract_json_string_field(body_str, "VersionStage").unwrap_or_default();

        match secrets.get(&(secret_id, version_stage)) {
            Some(MockSecretResponse::Ok(secret)) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/x-amz-json-1.1")],
                serde_json::json!({ "SecretString": secret }).to_string(),
            ),
            Some(MockSecretResponse::Err {
                error_type,
                message,
            }) => (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/x-amz-json-1.1")],
                serde_json::json!({ "__type": error_type, "Message": message }).to_string(),
            ),
            None => (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/x-amz-json-1.1")],
                serde_json::json!({
                    "__type": "ResourceNotFoundException",
                    "Message": "Secret not found"
                })
                .to_string(),
            ),
        }
    }

    async fn start_mock_asm_server(
        secrets: MockSecretMap,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/", post(mock_asm_handler))
            .with_state(Arc::new(secrets));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    fn mock_secrets_manager_client(endpoint_url: &str, region: &str) -> SecretsManagerClient {
        let conf = aws_sdk_secretsmanager::Config::builder()
            .behavior_version(aws_sdk_secretsmanager::config::BehaviorVersion::latest())
            .region(aws_sdk_secretsmanager::config::Region::new(
                region.to_string(),
            ))
            .endpoint_url(endpoint_url)
            .credentials_provider(aws_sdk_secretsmanager::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .build();
        SecretsManagerClient::from_conf(conf)
    }

    #[tokio::test]
    async fn from_storage_loads_ecdh_and_quantum_box_from_separate_clients() {
        let ecdh_prev = STANDARD.encode([2u8; 32]);
        let qb_curr = STANDARD.encode([3u8; 32]);
        let qb_prev = STANDARD.encode([4u8; 32]);

        let mut ecdh_secrets = MockSecretMap::new();
        ecdh_secrets.insert(
            (
                "stage/iris-mpc/ecdh-private-key-1".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(SECRET.to_string()),
        );
        ecdh_secrets.insert(
            (
                "stage/iris-mpc/ecdh-private-key-1".to_string(),
                PREVIOUS_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(ecdh_prev),
        );

        let mut qb_secrets = MockSecretMap::new();
        qb_secrets.insert(
            (
                "stage/iris-mpc/quantum-box-private-key-1".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(qb_curr),
        );
        qb_secrets.insert(
            (
                "stage/iris-mpc/quantum-box-private-key-1".to_string(),
                PREVIOUS_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(qb_prev),
        );

        let (ecdh_url, ecdh_handle) = start_mock_asm_server(ecdh_secrets).await;
        let (qb_url, qb_handle) = start_mock_asm_server(qb_secrets).await;

        let ecdh_client = mock_secrets_manager_client(&ecdh_url, "eu-north-1");
        let qb_client = mock_secrets_manager_client(&qb_url, "eu-central-1");

        let keys = SharesEncryptionKeyPairs::from_storage_with_quantum_box(
            ecdh_client,
            qb_client,
            "stage",
            "iris-mpc",
            1,
            true,
        )
        .await
        .unwrap();

        assert!(keys.previous_key_pair.is_some());
        let qb_keys = keys.quantum_box_key_pairs.as_ref().unwrap();
        assert!(qb_keys.previous_key_pair.is_some());

        let curr_ct = quantum_box::PublicKey::seal(
            &qb_keys.current_key_pair.public_key().unwrap(),
            MESSAGE,
            None,
        )
        .unwrap();
        assert_eq!(decrypt_binary_share(curr_ct, &keys).unwrap(), MESSAGE);

        let prev_pk = qb_keys
            .previous_key_pair
            .as_ref()
            .unwrap()
            .public_key()
            .unwrap();
        let prev_ct = quantum_box::PublicKey::seal(&prev_pk, MESSAGE, None).unwrap();
        assert_eq!(decrypt_binary_share(prev_ct, &keys).unwrap(), MESSAGE);

        ecdh_handle.abort();
        qb_handle.abort();
    }

    #[tokio::test]
    async fn from_storage_allows_missing_previous_versions_for_ecdh_and_quantum_box() {
        let qb_curr = STANDARD.encode([5u8; 32]);
        let mut secrets = MockSecretMap::new();
        secrets.insert(
            (
                "stage/deep-identifier/ecdh-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(SECRET.to_string()),
        );
        secrets.insert(
            (
                "stage/deep-identifier/quantum-box-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(qb_curr),
        );

        let (url, handle) = start_mock_asm_server(secrets).await;
        let client = mock_secrets_manager_client(&url, "eu-central-1");
        let keys = SharesEncryptionKeyPairs::from_storage_with_quantum_box(
            client.clone(),
            client,
            "stage",
            "deep-identifier",
            0,
            true,
        )
        .await
        .unwrap();

        assert!(keys.previous_key_pair.is_none());
        let qb_keys = keys.quantum_box_key_pairs.as_ref().unwrap();
        assert!(qb_keys.previous_key_pair.is_none());

        handle.abort();
    }

    #[tokio::test]
    async fn from_storage_handles_missing_quantum_box_secret_based_on_required_flag() {
        let mut secrets = MockSecretMap::new();
        secrets.insert(
            (
                "dev/face-ampc/ecdh-private-key-2".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(SECRET.to_string()),
        );

        let (url, handle) = start_mock_asm_server(secrets).await;
        let client = mock_secrets_manager_client(&url, "eu-central-1");

        // Optional mode falls back to legacy ECDH only.
        let optional = SharesEncryptionKeyPairs::from_storage_with_quantum_box(
            client.clone(),
            client.clone(),
            "dev",
            "face-ampc",
            2,
            false,
        )
        .await
        .unwrap();
        assert!(optional.quantum_box_key_pairs.is_none());

        // Required mode fails loudly with ResourceNotFoundException.
        let required = SharesEncryptionKeyPairs::from_storage_with_quantum_box(
            client.clone(),
            client,
            "dev",
            "face-ampc",
            2,
            true,
        )
        .await;
        let err = required.unwrap_err();
        assert!(err.is_resource_not_found());

        handle.abort();
    }

    #[tokio::test]
    async fn from_storage_does_not_swallow_non_not_found_errors() {
        let mut secrets = MockSecretMap::new();
        secrets.insert(
            (
                "stage/iris-mpc/ecdh-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(SECRET.to_string()),
        );
        secrets.insert(
            (
                "stage/iris-mpc/quantum-box-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Err {
                error_type: "AccessDeniedException".to_string(),
                message: "Access denied".to_string(),
            },
        );

        let (url, handle) = start_mock_asm_server(secrets).await;
        let client = mock_secrets_manager_client(&url, "eu-central-1");
        let err = SharesEncryptionKeyPairs::from_storage_with_quantum_box(
            client.clone(),
            client,
            "stage",
            "iris-mpc",
            0,
            false,
        )
        .await
        .unwrap_err();
        assert!(!err.is_resource_not_found());
        assert!(matches!(err, SharesDecodingError::SecretsManagerError(_)));
        assert!(format!("{err:?}").contains("AccessDeniedException"));

        handle.abort();
    }

    #[tokio::test]
    async fn from_storage_rejects_empty_previous_secret_string() {
        let qb_curr = STANDARD.encode([6u8; 32]);
        let mut secrets = MockSecretMap::new();
        secrets.insert(
            (
                "stage/iris-mpc/ecdh-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(SECRET.to_string()),
        );
        secrets.insert(
            (
                "stage/iris-mpc/quantum-box-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(qb_curr),
        );
        secrets.insert(
            (
                "stage/iris-mpc/quantum-box-private-key-0".to_string(),
                PREVIOUS_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(String::new()),
        );

        let (url, handle) = start_mock_asm_server(secrets).await;
        let client = mock_secrets_manager_client(&url, "eu-central-1");
        let err = SharesEncryptionKeyPairs::from_storage_with_quantum_box(
            client.clone(),
            client,
            "stage",
            "iris-mpc",
            0,
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SharesDecodingError::ParsingKeyError));

        // Direct API also rejects Some("").
        assert!(matches!(
            QuantumBoxKeyPairs::from_b64_seed_strings(
                STANDARD.encode([6u8; 32]),
                Some(String::new()),
            ),
            Err(SharesDecodingError::ParsingKeyError)
        ));

        handle.abort();
    }

    #[tokio::test]
    async fn from_storage_reloads_consistently_on_mid_load_rotation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let seed_a = [0xAAu8; 32];
        let seed_b = [0xBBu8; 32];
        let seed_a_b64 = STANDARD.encode(seed_a);
        let seed_b_b64 = STANDARD.encode(seed_b);

        // Simulate a rotation completing between the first AWSCURRENT read (returns A)
        // and the AWSPREVIOUS read (returns A after rotation moves A -> AWSPREVIOUS, B -> AWSCURRENT).
        let current_reads = Arc::new(AtomicUsize::new(0));
        let state = (
            Arc::clone(&current_reads),
            seed_a_b64.clone(),
            seed_b_b64.clone(),
        );

        let app = Router::new()
            .route(
                "/",
                post(
                    move |State((reads, a, b)): State<(Arc<AtomicUsize>, String, String)>,
                          body: Bytes| async move {
                        let body_str = std::str::from_utf8(&body).unwrap_or_default();
                        let stage =
                            extract_json_string_field(body_str, "VersionStage").unwrap_or_default();
                        let secret = if stage == CURRENT_SECRET_LABEL {
                            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                                a
                            } else {
                                b
                            }
                        } else {
                            // Rotation already promoted B to AWSCURRENT and A to AWSPREVIOUS.
                            a
                        };
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-amz-json-1.1")],
                            serde_json::json!({ "SecretString": secret }).to_string(),
                        )
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = mock_secrets_manager_client(&format!("http://{addr}"), "eu-central-1");
        let qb_keys = QuantumBoxKeyPairs::from_storage(client, "stage", "iris-mpc", 0, true)
            .await
            .unwrap()
            .unwrap();

        let pk_b = quantum_box::SecretKey::from_seed(&seed_b).public_key();
        let pk_a = quantum_box::SecretKey::from_seed(&seed_a).public_key();

        let ct_b = quantum_box::PublicKey::seal(&pk_b, MESSAGE, None).unwrap();
        let ct_a = quantum_box::PublicKey::seal(&pk_a, MESSAGE, None).unwrap();

        assert!(matches!(
            qb_keys.try_open(&ct_b),
            QuantumBoxOpenOutcome::Opened {
                plaintext,
                key_stage: KeyStage::Current,
            } if plaintext == MESSAGE
        ));
        assert!(matches!(
            qb_keys.try_open(&ct_a),
            QuantumBoxOpenOutcome::Opened {
                plaintext,
                key_stage: KeyStage::Previous,
            } if plaintext == MESSAGE
        ));

        handle.abort();
    }

    #[tokio::test]
    async fn from_storage_handles_double_rotation_without_mixing_stages() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let seed_a = [0xA1u8; 32];
        let seed_b = [0xB2u8; 32];
        let seed_c = [0xC3u8; 32];
        let state = (
            Arc::new(AtomicUsize::new(0)),
            STANDARD.encode(seed_a),
            STANDARD.encode(seed_b),
            STANDARD.encode(seed_c),
        );

        // First AWSCURRENT read returns A; then two rotations advance live state
        // to (AWSCURRENT=C, AWSPREVIOUS=B) before AWSPREVIOUS is read.
        let app = Router::new()
            .route(
                "/",
                post(
                    move |State((reads, a, b, c)): State<(
                        Arc<AtomicUsize>,
                        String,
                        String,
                        String,
                    )>,
                          body: Bytes| async move {
                        let body_str = std::str::from_utf8(&body).unwrap_or_default();
                        let stage =
                            extract_json_string_field(body_str, "VersionStage").unwrap_or_default();
                        let secret = if stage == CURRENT_SECRET_LABEL {
                            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                                a
                            } else {
                                c
                            }
                        } else {
                            b
                        };
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-amz-json-1.1")],
                            serde_json::json!({ "SecretString": secret }).to_string(),
                        )
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = mock_secrets_manager_client(&format!("http://{addr}"), "eu-central-1");
        let qb_keys = QuantumBoxKeyPairs::from_storage(client, "stage", "iris-mpc", 0, true)
            .await
            .unwrap()
            .unwrap();

        let pk_c = quantum_box::SecretKey::from_seed(&seed_c).public_key();
        let pk_b = quantum_box::SecretKey::from_seed(&seed_b).public_key();
        let ct_c = quantum_box::PublicKey::seal(&pk_c, MESSAGE, None).unwrap();
        let ct_b = quantum_box::PublicKey::seal(&pk_b, MESSAGE, None).unwrap();

        assert!(matches!(
            qb_keys.try_open(&ct_c),
            QuantumBoxOpenOutcome::Opened {
                plaintext,
                key_stage: KeyStage::Current,
            } if plaintext == MESSAGE
        ));
        assert!(matches!(
            qb_keys.try_open(&ct_b),
            QuantumBoxOpenOutcome::Opened {
                plaintext,
                key_stage: KeyStage::Previous,
            } if plaintext == MESSAGE
        ));

        handle.abort();
    }

    #[tokio::test]
    async fn from_storage_errors_when_rotation_reload_budget_is_exhausted() {
        use std::sync::atomic::{AtomicU8, Ordering};

        let version = Arc::new(AtomicU8::new(1));
        let app = Router::new()
            .route(
                "/",
                post(
                    move |State(ver): State<Arc<AtomicU8>>, body: Bytes| async move {
                        let body_str = std::str::from_utf8(&body).unwrap_or_default();
                        let stage =
                            extract_json_string_field(body_str, "VersionStage").unwrap_or_default();
                        // Advance AWSCURRENT on every read so confirmation never matches.
                        let byte = if stage == CURRENT_SECRET_LABEL {
                            ver.fetch_add(1, Ordering::SeqCst)
                        } else {
                            ver.load(Ordering::SeqCst).saturating_sub(1)
                        };
                        let secret = STANDARD.encode([byte; 32]);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-amz-json-1.1")],
                            serde_json::json!({ "SecretString": secret }).to_string(),
                        )
                    },
                ),
            )
            .with_state(version);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = mock_secrets_manager_client(&format!("http://{addr}"), "eu-central-1");
        let err = QuantumBoxKeyPairs::from_storage(client, "stage", "iris-mpc", 0, true)
            .await
            .unwrap_err();
        assert!(matches!(err, SharesDecodingError::SecretRotationInProgress));

        handle.abort();
    }

    #[test]
    fn recognized_quantum_box_open_failure_returns_immediately_without_ecdh_fallback() {
        let ecdh_current = Keypair::generate().unwrap();
        let qb_keys =
            QuantumBoxKeyPairs::from_b64_seed_strings(STANDARD.encode([0x33u8; 32]), None).unwrap();
        let key_pairs = SharesEncryptionKeyPairs::from_b64_private_key_strings(
            STANDARD.encode(ecdh_current.private_key.as_ref()),
            String::new(),
        )
        .unwrap()
        .with_quantum_box_key_pairs(Some(qb_keys));

        // Recognized Quantum Box ciphertext sealed to an unrelated key must fail with
        // QuantumBoxOpenError immediately (not PreviousKeyNotFound / SealedBoxOpenError).
        let unrelated_qb_pk = quantum_box::SecretKey::from_seed(&[0x44u8; 32]).public_key();
        let wrong_qb_ct = quantum_box::PublicKey::seal(&unrelated_qb_pk, MESSAGE, None).unwrap();
        let err = decrypt_binary_share_with_info(&wrong_qb_ct, &key_pairs).unwrap_err();
        assert!(matches!(err, SharesDecodingError::QuantumBoxOpenError));
    }

    async fn start_stalling_asm_server() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/",
            post(|| async {
                std::future::pending::<StatusCode>().await;
                StatusCode::OK
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn from_storage_times_out_when_secrets_manager_stalls() {
        let (stalling_url, stalling_handle) = start_stalling_asm_server().await;
        let stalling_client = mock_secrets_manager_client(&stalling_url, "eu-north-1");
        let deadline = Duration::from_millis(150);

        let err = SharesEncryptionKeyPairs::from_storage_ecdh_with_timeout(
            stalling_client.clone(),
            "stage",
            "iris-mpc",
            0,
            deadline,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SharesDecodingError::KeyLoadTimeout(d) if d == deadline));

        let qb_err = QuantumBoxKeyPairs::from_storage_with_timeout(
            stalling_client,
            "stage",
            "iris-mpc",
            0,
            true,
            deadline,
        )
        .await
        .unwrap_err();
        assert!(matches!(qb_err, SharesDecodingError::KeyLoadTimeout(d) if d == deadline));

        stalling_handle.abort();
    }

    #[tokio::test]
    async fn from_storage_with_quantum_box_applies_single_deadline_to_full_load() {
        let mut ecdh_secrets = MockSecretMap::new();
        ecdh_secrets.insert(
            (
                "stage/iris-mpc/ecdh-private-key-0".to_string(),
                CURRENT_SECRET_LABEL.to_string(),
            ),
            MockSecretResponse::Ok(SECRET.to_string()),
        );
        let (ecdh_url, ecdh_handle) = start_mock_asm_server(ecdh_secrets).await;
        let (stalling_url, stalling_handle) = start_stalling_asm_server().await;

        let ecdh_client = mock_secrets_manager_client(&ecdh_url, "eu-north-1");
        let qb_client = mock_secrets_manager_client(&stalling_url, "eu-central-1");
        let deadline = Duration::from_millis(150);

        let err = SharesEncryptionKeyPairs::from_storage_with_timeout(
            ecdh_client,
            qb_client,
            "stage",
            "iris-mpc",
            0,
            true,
            deadline,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SharesDecodingError::KeyLoadTimeout(d) if d == deadline));

        ecdh_handle.abort();
        stalling_handle.abort();
    }
}
