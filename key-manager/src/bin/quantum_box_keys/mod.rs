use std::{
    io::{self, Write},
    num::NonZeroU32,
    path::PathBuf,
    time::Duration,
};

use aws_config::{timeout::TimeoutConfig, BehaviorVersion};
use aws_sdk_secretsmanager::{
    config::Region, error::ProvideErrorMetadata, primitives::Blob, Client,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::Subcommand;
use eyre::{ensure, eyre, Result, WrapErr};
use quantum_box::SecretKey;
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

// Request tokens are scoped to a secret. One immutable version per generation.
const SEED_VERSION: &str = "ampc-quantum-box-seed-v1-00000000";

#[derive(clap::Args, Debug)]
pub(super) struct Args {
    /// Full ARN of the pre-created secret in this party's account and approved region.
    #[arg(long)]
    secret_arn: String,
    #[arg(long)]
    generation: NonZeroU32,
    /// Also write the public JSON result to this path.
    #[arg(long)]
    public_output_file: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Seed the generation if it is empty; emit only the public key and its metadata.
    Provision,
    /// Read the stored seed, derive its key ID and verify it against the registry.
    Verify {
        #[arg(long)]
        key_id: String,
    },
}

#[derive(Serialize)]
struct PublicKeyEntry {
    key_id: String,
    key_b64: String,
    chk: String,
}

impl Args {
    pub(super) async fn run(self, environment: &str, app_name: &str, node_id: &str) -> Result<()> {
        let party: usize = node_id.parse()?;
        let region = validate_target(
            &self.secret_arn,
            environment,
            app_name,
            party,
            self.generation,
        )?;
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(Duration::from_secs(30))
                    .operation_attempt_timeout(Duration::from_secs(10))
                    .build(),
            )
            .load()
            .await;
        // Use the regional AWS endpoint even if a legacy AWS endpoint override is configured.
        let client = Client::from_conf(
            aws_sdk_secretsmanager::config::Builder::from(&config)
                .endpoint_url(format!("https://secretsmanager.{region}.amazonaws.com"))
                .build(),
        );
        let seed = match (read_seed(&client, &self.secret_arn).await?, &self.action) {
            (Some(seed), _) => seed,
            (None, Action::Provision) => provision_seed(&client, &self.secret_arn).await?,
            (None, Action::Verify { .. }) => {
                return Err(eyre!(
                    "Quantum Box seed version missing for {}",
                    self.secret_arn
                ));
            }
        };
        let seed: &[u8; 32] = seed
            .as_slice()
            .try_into()
            .map_err(|_| eyre!("Quantum Box seed must be exactly 32 bytes"))?;
        let public_key = SecretKey::from_seed(seed).public_key();
        let entry = public_key_entry(
            environment,
            app_name,
            party,
            self.generation,
            &public_key.to_bytes(),
        );
        if let Action::Verify { key_id } = self.action {
            ensure!(
                entry.key_id == key_id,
                "Stored seed does not match the expected Quantum Box key ID"
            );
        }
        write_public_entry(
            &entry,
            self.public_output_file.as_deref(),
            io::stdout().lock(),
        )
    }
}

fn write_public_entry(
    entry: &PublicKeyEntry,
    path: Option<&std::path::Path>,
    mut output: impl Write,
) -> Result<()> {
    let mut json = serde_json::to_vec_pretty(entry)?;
    json.push(b'\n');
    if let Some(path) = path {
        std::fs::write(path, &json)
            .wrap_err_with(|| format!("Write public Quantum Box entry to {}", path.display()))?;
    }
    output.write_all(&json)?;
    Ok(())
}

async fn provision_seed(client: &Client, arn: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut seed = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(&mut seed[..])
        .map_err(|_| eyre!("OS randomness unavailable"))?;
    client
        .put_secret_value()
        .secret_id(arn)
        .client_request_token(SEED_VERSION)
        .secret_binary(Blob::new(seed.to_vec()))
        .send()
        .await
        .map_err(|error| {
            eyre!(
                "PutSecretValue for {arn} failed ({}); rerun provision to read any committed version",
                error.code().unwrap_or("SDK transport or response error")
            )
        })?;
    drop(seed);
    read_seed(client, arn)
        .await?
        .ok_or_else(|| eyre!("Quantum Box seed for {arn} is not visible yet; rerun provision"))
}

async fn read_seed(client: &Client, arn: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
    match client
        .get_secret_value()
        .secret_id(arn)
        .version_id(SEED_VERSION)
        .send()
        .await
    {
        Ok(value) => value
            .secret_binary
            .map(|blob| Some(Zeroizing::new(blob.into_inner())))
            .ok_or_else(|| eyre!("Expected a binary Quantum Box seed for {arn}")),
        Err(error)
            if error
                .as_service_error()
                .is_some_and(|error| error.is_resource_not_found_exception()) =>
        {
            Ok(None)
        }
        Err(error) => Err(eyre!(
            "GetSecretValue for {arn} failed ({})",
            error.code().unwrap_or("SDK transport or response error")
        )),
    }
}

fn validate_target<'a>(
    arn: &'a str,
    environment: &str,
    app_name: &str,
    party: usize,
    generation: NonZeroU32,
) -> Result<&'a str> {
    for (field, value) in [("environment", environment), ("application name", app_name)] {
        ensure!(
            value
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
            "Invalid Quantum Box {field}: use lowercase ASCII letters, digits and hyphens"
        );
    }
    let fields: Vec<_> = arn.split(':').collect();
    let ["arn", "aws", "secretsmanager", region, account, "secret", resource] = fields.as_slice()
    else {
        return Err(eyre!("Expected a full AWS Secrets Manager ARN"));
    };
    ensure!(
        account.len() == 12 && account.bytes().all(|byte| byte.is_ascii_digit()),
        "Invalid AWS account in secret ARN"
    );
    ensure!(
        region.len() <= 32
            && region.contains('-')
            && region
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
        "Invalid AWS region in secret ARN"
    );
    let prefix =
        format!("{environment}/{app_name}/quantum-box-share-encryption-seed-{party}-{generation}-");
    ensure!(
        resource
            .strip_prefix(&prefix)
            .is_some_and(|suffix| suffix.len() == 6
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())),
        "Secret ARN must name {prefix}<AWS-generated suffix>"
    );
    Ok(region)
}

fn public_key_entry(
    environment: &str,
    app_name: &str,
    party: usize,
    generation: NonZeroU32,
    key: &[u8],
) -> PublicKeyEntry {
    let mut id = Sha256::new();
    id.update(format!(
        "{app_name}/quantum-box/v1/{environment}/{party}/{generation}\0"
    ));
    id.update(key);
    let key_b64 = STANDARD.encode(key);
    PublicKeyEntry {
        key_id: hex::encode(id.finalize()),
        chk: format!("sha256:{}", hex::encode(Sha256::digest(key_b64.as_bytes()))),
        key_b64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quantum_box::PublicKey;

    #[test]
    fn secret_arn_is_scoped_to_environment_app_party_and_generation() {
        let arn = "arn:aws:secretsmanager:eu-central-1:123456789012:secret:stage/iris-mpc/quantum-box-share-encryption-seed-1-42-abCD12";
        let generation = NonZeroU32::new(42).unwrap();
        assert_eq!(
            validate_target(arn, "stage", "iris-mpc", 1, generation).unwrap(),
            "eu-central-1"
        );
        for (env, app, party) in [
            ("prod", "iris-mpc", 1),
            ("stage", "face-ampc", 1),
            ("stage", "iris-mpc", 0),
            ("stage", "../iris-mpc", 1),
        ] {
            assert!(validate_target(arn, env, app, party, generation).is_err());
        }
        assert!(
            validate_target(arn, "stage", "iris-mpc", 1, NonZeroU32::new(43).unwrap()).is_err()
        );
        for invalid in [
            arn.replace("eu-central-1", "eu.example.org"),
            arn.replace("123456789012", "12345678901"),
            arn.replace("quantum-box-share-encryption-seed", "ecdh-private-key"),
            arn.replace("quantum-box-share-encryption-seed", "quantum-box-seed"),
            arn.replace("-abCD12", ""),
        ] {
            assert!(validate_target(&invalid, "stage", "iris-mpc", 1, generation).is_err());
        }
        for app in ["face-ampc", "deep-identifier"] {
            let arn = arn
                .replace("iris-mpc", app)
                .replace("eu-central-1", "eu-north-1");
            assert_eq!(
                validate_target(&arn, "stage", app, 1, generation).unwrap(),
                "eu-north-1"
            );
        }
        let fifth_party = arn.replace("seed-1-42", "seed-4-42");
        assert!(validate_target(&fifth_party, "stage", "iris-mpc", 4, generation).is_ok());
    }

    #[test]
    fn key_ids_bind_environment_app_party_and_generation() {
        let raw_key = vec![1; 1216];
        let generation = NonZeroU32::new(1).unwrap();
        let entry = public_key_entry("stage", "iris-mpc", 0, generation, &raw_key);
        assert_eq!(STANDARD.decode(&entry.key_b64).unwrap(), raw_key);
        assert_eq!(
            entry.key_id,
            "558ded632d843df2c2edd9113630bae4942bbc9b16b3b1bc4afc0da01b8b2cf8"
        );
        assert_eq!(
            entry.chk,
            "sha256:2f21fab9f8f9a1c74c08198a91a802ef901c11d4daf122069b6834f9fd71269e"
        );
        for (environment, app_name, party, generation) in [
            ("prod", "iris-mpc", 0, 1),
            ("stage", "iris-mpc", 1, 1),
            ("stage", "iris-mpc", 0, 2),
            ("stage", "face-ampc", 0, 1),
            ("stage", "deep-identifier", 0, 1),
        ] {
            let other = public_key_entry(
                environment,
                app_name,
                party,
                NonZeroU32::new(generation).unwrap(),
                &raw_key,
            );
            assert_ne!(other.key_id, entry.key_id);
        }
    }

    #[test]
    fn public_result_is_only_registry_metadata() {
        let entry = public_key_entry(
            "stage",
            "iris-mpc",
            0,
            NonZeroU32::new(1).unwrap(),
            &[1; 1216],
        );
        let mut output = Vec::new();
        write_public_entry(&entry, None, &mut output).unwrap();
        let expected =
            serde_json::json!({"key_b64": entry.key_b64, "key_id": entry.key_id, "chk": entry.chk});
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
            expected
        );
        assert!(output.len() < 4096);
    }

    #[test]
    fn derived_keys_open_shares_only_for_their_party_and_generation() {
        let keys: Vec<_> = (0..6).map(|i| SecretKey::from_seed(&[i + 1; 32])).collect();
        for (index, key) in keys.iter().enumerate() {
            let party = index % 3;
            let generation = NonZeroU32::new(1 + (index / 3) as u32).unwrap();
            let public_key = key.public_key();
            let entry = public_key_entry(
                "stage",
                "iris-mpc",
                party,
                generation,
                &public_key.to_bytes(),
            );
            let parsed = PublicKey::from_bytes(&STANDARD.decode(entry.key_b64).unwrap()).unwrap();
            let share = b"synthetic iris share";
            let ciphertext = PublicKey::seal(&parsed, share, None).unwrap();
            for (reader, reader_key) in keys.iter().enumerate() {
                let result = SecretKey::unseal(reader_key, &ciphertext, None);
                if reader == index {
                    assert_eq!(result.unwrap(), share);
                } else {
                    assert!(result.is_err());
                }
            }
        }
    }
}
