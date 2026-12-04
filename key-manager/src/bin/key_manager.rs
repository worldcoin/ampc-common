use alkali::asymmetric::seal::{Keypair, PrivateKey, PublicKey};
use aws_config::SdkConfig;
use aws_sdk_s3::{
    config::Region as S3Region, operation::put_object::PutObjectOutput, Client as S3Client,
    Error as S3Error,
};
use aws_sdk_secretsmanager::{
    operation::{get_secret_value::GetSecretValueOutput, put_secret_value::PutSecretValueOutput},
    Client as SecretsManagerClient, Error as SecretsManagerError,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::{Parser, Subcommand, ValueEnum};
use eyre::{bail, ensure, eyre, Result};
use quantum_box::{PublicKey as QuantumBoxPublicKey, SecretKey as QuantumBoxSecretKey};
use rand::{rngs::OsRng, RngCore};
use reqwest::Client;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum KeyType {
    /// Legacy Curve25519 sealed-box keypair
    #[default]
    Ecdh,
    /// Post-quantum X-Wing (Quantum Box) keypair stored as a 32-byte seed
    #[value(name = "quantum-box")]
    QuantumBox,
}

impl KeyType {
    fn default_public_key_object_name_prefix(self) -> &'static str {
        match self {
            KeyType::Ecdh => "public-key",
            KeyType::QuantumBox => "quantum-box-public-key",
        }
    }

    fn secret_id(self, env: &str, app_name: &str, node_id: &str) -> String {
        match self {
            KeyType::Ecdh => format!("{env}/{app_name}/ecdh-private-key-{node_id}"),
            KeyType::QuantumBox => format!("{env}/{app_name}/quantum-box-private-key-{node_id}"),
        }
    }
}

#[derive(Debug, Parser)] // requires `derive` feature
#[command(name = "key-manager")]
#[command(about = "Key manager CLI", long_about = None)]
struct KeyManagerCli {
    #[command(subcommand)]
    command: Commands,

    #[arg(
        short, long, env, value_parser = clap::builder::PossibleValuesParser::new(& ["0", "1", "2", "3", "4"])
    )]
    node_id: String,

    #[arg(long, env, default_value = "stage")]
    env: String,

    #[arg(short, long, env, default_value = "eu-north-1")]
    region: String,

    #[arg(long, env, default_value = None)]
    endpoint_url: Option<String>,

    #[arg(short, long, env, default_value = "iris-mpc")]
    app_name: String,

    /// Encryption key type to rotate or validate (`ecdh` or `quantum-box`).
    #[arg(long, env, value_enum, default_value_t = KeyType::Ecdh)]
    key_type: KeyType,

    #[arg(short, long, env, default_value = "wf-smpcv2-stage-public-keys")]
    public_key_bucket_name: String,

    /// Prefix for the public-key S3 object name. Final object key is `{prefix}-{node_id}`.
    /// Defaults to `public-key` for `ecdh` and `quantum-box-public-key` for `quantum-box`.
    /// Allows colocating public keys for multiple services in the same bucket without collision.
    #[arg(long, env, default_value = None)]
    public_key_object_name_prefix: Option<String>,

    /// Optional override for the S3 bucket's region. When unset, falls back to `--region`.
    /// Use when the bucket lives in a different region from the Secrets Manager secret
    /// (e.g. SM in eu-central-1, bucket in eu-north-1).
    #[arg(long, env, default_value = None)]
    public_key_bucket_region: Option<String>,
}

impl KeyManagerCli {
    fn resolved_public_key_object_name_prefix(&self) -> &str {
        self.public_key_object_name_prefix
            .as_deref()
            .unwrap_or_else(|| self.key_type.default_public_key_object_name_prefix())
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Rotate private and public keys
    #[command(arg_required_else_help = true)]
    Rotate {
        #[arg(short, long, env)]
        dry_run: Option<bool>,
    },
    /// Validate private key in key manager against public keys (either provided
    /// or in s3)
    Validate {
        // AWSCURRENT or AWSPREVIOUS or a specific version
        #[arg(
            short, long, env, value_parser = clap::builder::PossibleValuesParser::new(& ["AWSCURRENT", "AWSPREVIOUS"])
        )]
        version_stage: String,

        #[arg(short, long, env)]
        b64_pub_key: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args = KeyManagerCli::parse();
    let region = args.region.clone();
    let key_type = args.key_type;

    let region_provider = S3Region::new(region.clone());
    let shared_config = aws_config::from_env().region(region_provider).load().await;

    let object_name = format!(
        "{}-{}",
        args.resolved_public_key_object_name_prefix(),
        args.node_id
    );
    let private_key_secret_id = key_type.secret_id(&args.env, &args.app_name, &args.node_id);

    match args.command {
        Commands::Rotate { dry_run } => {
            rotate_keys(
                &shared_config,
                key_type,
                &object_name,
                &private_key_secret_id,
                dry_run,
                &args.public_key_bucket_name,
                args.public_key_bucket_region,
                args.endpoint_url,
            )
            .await?;
        }
        Commands::Validate {
            version_stage,
            b64_pub_key,
        } => {
            validate_keys(
                &shared_config,
                key_type,
                &private_key_secret_id,
                &version_stage,
                b64_pub_key,
                &object_name,
                &args.public_key_bucket_name,
                region,
                args.public_key_bucket_region,
                args.endpoint_url,
            )
            .await?;
        }
    }
    Ok(())
}

fn generate_encoded_keypair(key_type: KeyType) -> Result<(String, Zeroizing<String>)> {
    match key_type {
        KeyType::Ecdh => {
            let keypair = Keypair::generate()?;
            let pub_key_str = STANDARD.encode(keypair.public_key);
            let priv_key_str = Zeroizing::new(STANDARD.encode(keypair.private_key.as_ref()));
            Ok((pub_key_str, priv_key_str))
        }
        KeyType::QuantumBox => {
            let mut seed = Zeroizing::new([0u8; 32]);
            OsRng
                .try_fill_bytes(&mut seed[..])
                .map_err(|_| eyre!("OS randomness unavailable"))?;
            let public_key = QuantumBoxSecretKey::from_seed(&seed).public_key();
            let pub_key_str = STANDARD.encode(public_key.to_bytes());
            let priv_key_str = Zeroizing::new(STANDARD.encode(*seed));
            Ok((pub_key_str, priv_key_str))
        }
    }
}

fn verify_encoded_keypair(key_type: KeyType, b64_pub_key: &str, b64_priv_key: &str) -> Result<()> {
    match key_type {
        KeyType::Ecdh => {
            let user_pubkey = STANDARD.decode(b64_pub_key.as_bytes())?;
            let pub_key = PublicKey::try_from(user_pubkey.as_slice())
                .map_err(|_| eyre!("Invalid ECDH public key"))?;

            let user_privkey = Zeroizing::new(STANDARD.decode(b64_priv_key.as_bytes())?);
            let decoded_priv_key = PrivateKey::try_from(user_privkey.as_slice())
                .map_err(|_| eyre!("Invalid ECDH private key"))?;

            ensure!(
                decoded_priv_key.public_key()? == pub_key,
                "Stored ECDH private key does not match public key"
            );
            Ok(())
        }
        KeyType::QuantumBox => {
            let pub_key_bytes = STANDARD.decode(b64_pub_key.as_bytes())?;
            let pub_key = QuantumBoxPublicKey::from_bytes(&pub_key_bytes)
                .map_err(|_| eyre!("Invalid Quantum Box public key"))?;

            let seed_vec = Zeroizing::new(STANDARD.decode(b64_priv_key.as_bytes())?);
            let seed: &[u8; 32] = seed_vec
                .as_slice()
                .try_into()
                .map_err(|_| eyre!("Quantum Box seed must be exactly 32 bytes"))?;
            let derived_pub_key = QuantumBoxSecretKey::from_seed(seed).public_key();

            ensure!(
                derived_pub_key.to_bytes() == pub_key.to_bytes(),
                "Stored Quantum Box seed does not match public key"
            );
            Ok(())
        }
    }
}

fn public_key_checksum(b64_pub_key: &str) -> String {
    format!(
        "sha256:{}",
        hex::encode(Sha256::digest(b64_pub_key.as_bytes()))
    )
}

#[allow(clippy::too_many_arguments)]
async fn validate_keys(
    sdk_config: &SdkConfig,
    key_type: KeyType,
    secret_id: &str,
    version_stage: &str,
    b64_pub_key: Option<String>,
    object_name: &str,
    bucket_name: &str,
    region: String,
    bucket_region: Option<String>,
    endpoint_url: Option<String>,
) -> Result<()> {
    let mut sm_config_builder = aws_sdk_secretsmanager::config::Builder::from(sdk_config);

    if let Some(endpoint_url) = endpoint_url.as_ref() {
        sm_config_builder = sm_config_builder.endpoint_url(endpoint_url);
    }

    let sm_client = SecretsManagerClient::from_conf(sm_config_builder.build());

    // Parse user-provided public key, if present; otherwise download from S3.
    let pub_key_str = if let Some(b64_pub_key) = b64_pub_key {
        b64_pub_key
    } else {
        let s3_region = bucket_region.unwrap_or(region);
        download_key_from_s3(bucket_name, object_name, s3_region).await?
    };

    let private_key = download_key_from_asm(&sm_client, secret_id, version_stage).await?;
    let data = Zeroizing::new(
        private_key
            .secret_string
            .ok_or_else(|| eyre!("Secret string missing for {secret_id} ({version_stage})"))?,
    );

    verify_encoded_keypair(key_type, &pub_key_str, &data)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn rotate_keys(
    sdk_config: &SdkConfig,
    key_type: KeyType,
    object_name: &str,
    private_key_secret_id: &str,
    dry_run: Option<bool>,
    bucket_name: &str,
    bucket_region: Option<String>,
    endpoint_url: Option<String>,
) -> Result<()> {
    let mut s3_config_builder = aws_sdk_s3::config::Builder::from(sdk_config);
    let mut sm_config_builder = aws_sdk_secretsmanager::config::Builder::from(sdk_config);

    // Override the S3 client's region when the bucket lives in a different region
    // from the SM secret (e.g. SM in eu-central-1, bucket in eu-north-1).
    if let Some(br) = bucket_region {
        s3_config_builder = s3_config_builder.region(S3Region::new(br));
    }

    if let Some(endpoint_url) = endpoint_url.as_ref() {
        s3_config_builder = s3_config_builder.endpoint_url(endpoint_url);
        s3_config_builder = s3_config_builder.force_path_style(true);
        sm_config_builder = sm_config_builder.endpoint_url(endpoint_url);
    }

    let s3_client = S3Client::from_conf(s3_config_builder.build());
    let sm_client = SecretsManagerClient::from_conf(sm_config_builder.build());

    let (pub_key_str, priv_key_str) = generate_encoded_keypair(key_type)?;
    let checksum = public_key_checksum(&pub_key_str);

    if dry_run.unwrap_or(false) {
        println!("Dry run enabled, skipping upload of public key to S3");
        println!("Public key: {}", pub_key_str);
        println!("Public key checksum: {}", checksum);

        verify_encoded_keypair(key_type, &pub_key_str, &priv_key_str)?;
        return Ok(());
    }

    // Upload private key (or Quantum Box seed) to Secrets Manager
    match upload_private_key_to_asm(&sm_client, private_key_secret_id, priv_key_str.as_str()).await
    {
        Ok(output) => {
            println!("Secret ARN: {}", output.arn.unwrap());
            println!("Secret Name: {}", output.name.unwrap());
            println!("Version ID: {}", output.version_id.unwrap());
        }
        Err(e) => {
            eprintln!("Error uploading private key to Secrets Manager: {:?}", e);
            bail!("Error uploading private key to Secrets Manager");
        }
    }

    // Upload public key to S3
    match upload_public_key_to_s3(&s3_client, bucket_name, object_name, pub_key_str.as_str()).await
    {
        Ok(output) => {
            println!("Bucket: {}", bucket_name);
            println!("Key: {}", object_name);
            println!("ETag: {}", output.e_tag.unwrap());
            println!("Public key checksum: {}", checksum);
        }
        Err(e) => {
            eprintln!("Error uploading public key to S3: {:?}", e);
            bail!("Error uploading public key to S3");
        }
    }

    println!("File uploaded successfully!");

    Ok(())
}

async fn download_key_from_s3(
    bucket: &str,
    key: &str,
    region: String,
) -> Result<String, reqwest::Error> {
    print!("Downloading key from S3 bucket: {} key: {}", bucket, key);
    let s3_url = format!("https://{}.s3.{}.amazonaws.com/{}", bucket, region, key);
    let client = Client::new();
    let response = client.get(&s3_url).send().await?.text().await?;
    Ok(response)
}

async fn download_key_from_asm(
    client: &SecretsManagerClient,
    secret_id: &str,
    version_stage: &str,
) -> Result<GetSecretValueOutput, Box<SecretsManagerError>> {
    client
        .get_secret_value()
        .secret_id(secret_id)
        .version_stage(version_stage)
        .send()
        .await
        .map_err(|e| Box::new(e.into()))
}

async fn upload_private_key_to_asm(
    client: &SecretsManagerClient,
    secret_id: &str,
    content: &str,
) -> Result<PutSecretValueOutput, Box<SecretsManagerError>> {
    client
        .put_secret_value()
        .secret_string(content)
        .secret_id(secret_id)
        .send()
        .await
        .map_err(|e| Box::new(e.into()))
}

async fn upload_public_key_to_s3(
    client: &S3Client,
    bucket: &str,
    key: &str,
    content: &str,
) -> Result<PutObjectOutput, Box<S3Error>> {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(content.to_string().into_bytes().into())
        .send()
        .await
        .map_err(|e| Box::new(e.into()))
}

// tests
#[cfg(test)]
mod test {
    use super::*;
    use alkali::asymmetric::seal::{self, Seed};

    fn test_keypair() -> Keypair {
        let seed = Seed::try_from([0u8; 32].as_slice()).unwrap();
        Keypair::from_seed(&seed).unwrap()
    }

    #[test]
    fn test_node_ids_support_three_and_five_parties() {
        for node in ["0", "1", "2", "3", "4"] {
            KeyManagerCli::try_parse_from([
                "key-manager",
                "--node-id",
                node,
                "rotate",
                "--dry-run",
                "true",
            ])
            .expect("valid party ID");
        }
        assert!(KeyManagerCli::try_parse_from([
            "key-manager",
            "--node-id",
            "5",
            "rotate",
            "--dry-run",
            "true",
        ])
        .is_err());
    }

    pub fn get_public_key(user_pub_key: &str) -> PublicKey {
        let user_pubkey = STANDARD.decode(user_pub_key.as_bytes()).unwrap();
        PublicKey::try_from(user_pubkey.as_slice()).expect("Invalid public key")
    }

    #[test]
    fn test_encode_pk_to_pem() {
        let public_key = test_keypair().public_key;
        let pub_key_str = STANDARD.encode(public_key);
        let decoded_pub_key = get_public_key(&pub_key_str);
        assert_eq!(public_key, decoded_pub_key);
    }

    #[test]
    fn test_public_key_object_name_prefix_defaults() {
        let cli = KeyManagerCli::try_parse_from([
            "key-manager",
            "--node-id",
            "0",
            "rotate",
            "--dry-run",
            "true",
        ])
        .expect("CLI should parse with defaults");
        assert_eq!(cli.key_type, KeyType::Ecdh);
        assert_eq!(cli.resolved_public_key_object_name_prefix(), "public-key");
        assert_eq!(
            cli.key_type.secret_id("stage", "iris-mpc", "0"),
            "stage/iris-mpc/ecdh-private-key-0"
        );
    }

    #[test]
    fn test_quantum_box_cli_defaults_and_secret_id() {
        let cli = KeyManagerCli::try_parse_from([
            "key-manager",
            "--node-id",
            "1",
            "--key-type",
            "quantum-box",
            "--region",
            "eu-central-1",
            "rotate",
            "--dry-run",
            "true",
        ])
        .expect("CLI should parse quantum-box key type");
        assert_eq!(cli.key_type, KeyType::QuantumBox);
        assert_eq!(
            cli.resolved_public_key_object_name_prefix(),
            "quantum-box-public-key"
        );
        assert_eq!(
            cli.key_type.secret_id("stage", "iris-mpc", "1"),
            "stage/iris-mpc/quantum-box-private-key-1"
        );
    }

    #[test]
    fn test_public_key_object_name_prefix_provided() {
        let cli = KeyManagerCli::try_parse_from([
            "key-manager",
            "--node-id",
            "0",
            "--public-key-object-name-prefix",
            "custom-prefix",
            "rotate",
            "--dry-run",
            "true",
        ])
        .expect("CLI should parse with provided prefix");
        assert_eq!(
            cli.resolved_public_key_object_name_prefix(),
            "custom-prefix"
        );
    }

    #[test]
    fn test_public_key_bucket_region_defaults() {
        let cli = KeyManagerCli::try_parse_from([
            "key-manager",
            "--node-id",
            "0",
            "rotate",
            "--dry-run",
            "true",
        ])
        .expect("CLI should parse with defaults");
        assert_eq!(cli.public_key_bucket_region, None);
    }

    #[test]
    fn test_public_key_bucket_region_provided() {
        let cli = KeyManagerCli::try_parse_from([
            "key-manager",
            "--node-id",
            "0",
            "--public-key-bucket-region",
            "eu-north-1",
            "rotate",
            "--dry-run",
            "true",
        ])
        .expect("CLI should parse with provided bucket region");
        assert_eq!(cli.public_key_bucket_region, Some("eu-north-1".to_string()));
    }

    #[test]
    fn test_quantum_box_generate_verify_and_roundtrip_seal() {
        let (pub_key_b64, seed_b64) = generate_encoded_keypair(KeyType::QuantumBox).unwrap();
        let pub_bytes = STANDARD.decode(pub_key_b64.as_bytes()).unwrap();
        assert_eq!(pub_bytes.len(), 1216);
        let seed_bytes = STANDARD.decode(seed_b64.as_bytes()).unwrap();
        assert_eq!(seed_bytes.len(), 32);

        verify_encoded_keypair(KeyType::QuantumBox, &pub_key_b64, &seed_b64).unwrap();

        let (other_pub_b64, _) = generate_encoded_keypair(KeyType::QuantumBox).unwrap();
        assert!(verify_encoded_keypair(KeyType::QuantumBox, &other_pub_b64, &seed_b64).is_err());
        assert!(verify_encoded_keypair(
            KeyType::QuantumBox,
            &pub_key_b64,
            &STANDARD.encode([0u8; 31])
        )
        .is_err());

        // Ensure the stored base64 seed deterministically derives the same decryption key.
        let seed: [u8; 32] = seed_bytes.try_into().unwrap();
        let secret_key = QuantumBoxSecretKey::from_seed(&seed);
        let public_key = QuantumBoxPublicKey::from_bytes(&pub_bytes).unwrap();
        let share = b"synthetic iris share";
        let ciphertext = QuantumBoxPublicKey::seal(&public_key, share, None).unwrap();
        let opened = QuantumBoxSecretKey::unseal(&secret_key, &ciphertext, None).unwrap();
        assert_eq!(opened, share);
    }

    #[test]
    fn test_encrypt_and_decrypt_shares() {
        let keypair = test_keypair();
        let share = "Rf7N3+yJm6iTIBIFV2RVZXZXV3RVXN/826gTBV/v+6IBRXdnZFV0Xf7/qquoAyARATIgESEzIBEBVVVM3+ybqAEgOombqboiIBRVRf/+6Jm6oAATIjBFZFff/sm6iboyABEyRkX+3+uoiZurugERRXZFd2V2V2d2VVzf/tuoEwVXTf/+yaEyBWRVdN3+6oqoIgEgVE3+qJuJMyARBXZF7N/om6IBEX6Ju6ibIyAEV0X8/6iZsgEAEyMwBXRXz/7Juqm6gyAQAXZl3vuogAETM7qBEyR0RXZldFdnft3d/vqqATZFV0X+/s36ugEkVVff/qqKgBICBVRd/u6bqBMkVUV+zezbqokSARdnzf+omasyAFVf6LqoATIBiJurIgFUV23+z7uouokgEAE2ZN/7qoABFXd+zduqAFV2RVRX///szbq6AAV2dVdFfN//+rqBIEVX7/qqqqAQAgRVVf7++6gQRFdnXd3826qIEBM2RU3/7NmqsiAZmpuqIAE2Tfy4u6IBBFdF/t+qqJiBMiABF2R/+qqAAQBXZN3/6oEBV0VVX/3/7sm6ogAUVXZXd2Tf///bqqAAV2/surqoAAEEVVX+/tuqIAVXZk3//v+6qgATZFV9/+ybqJuoqCATIDJFbf6oqLqiAARXXf/6qqiJAzIiAAVVf+6bqoABF2Rd/+6IBVdlVd/v//7Nu6AAFFV2RXZkV1/f76qogBIjqLi6oiABFFd0/N7buiAFd2RF3/7tm7oDEkVX7v+qiYmbq6IgEyV2zf26qIi6IgAEVV//+qqIABMiIiAFVX/s3bqoARdFVf/u6AVXZFX/7s3fzbupIBRHd+32RlZF3//6iYiSKqiIEyIBRVdX7s3c3f6ogTMkRVX/7fu6gwJFf+ybqoEJu6qiIAFFX//6uqiBMiIgBFX9/7qqgAATIBMgBVV3bN3/qgAERVX/7qgRd2V0f//N3/+pgTJWRXft//ZEVV/+/omouLq6oBIgRVVf/+7NVVX/7ImzIERVX+37qoEgBX/qm7oBAbuqoAABRV3/uqqgARMjIARV7f+qqIAAAyATIAAXd2RN3+7EVEX//uqIE3ZFZXV/7f7/qEV2dkVfzd/+xFVXX//LqqiboiASBWRV3/7qBVRV/+7IkyBUVV/s+7qBIAE7qpuiAQEbqqgDIQRd+7qqIAETMyIAE0XfqqiaiImoMgAQA2V1RV/uzd3N/7qJATdmRXV0X+3+3+RFdndk39zf+oARVlff67qomyMgEAVkXd/+oBV0VV/t7NdkVV3f7ru6gSABE6qaASAFX+m6uyAAX+q6qgABExOqqBIBF3Kom4mbqroAEiBFV2RXfs3f/6qqAEV2ZEV0VFdk/F/+Rd3/7N/Mzf6gFFdN3+q6qJEyIBBFZX/N/qAXZFdXRXZ3ZF3t3+qqigEgAVfumomgEbqpurIgEV/ruqqAAAATqqgSARMyBN/puqioABIgBVZVV3/N39+roABVdkftdFRXdFV//83d/+zf7ERX7N3fzNmou6iJMiASAWV2zf7sVXZXZkVXZWTf7f/qqogTIgVX/pqJqBKaiboyAAVX//qqiAAAG6qokgABMiiZu6oAEDIyoAF2VVd37f3N+6oAFXZXf2RUVXRX//9F3f7s36hFV2zd/+zZi7uomTIBEgABF2V2RNV+12REV2VVX83/+6qoEyIAG7qqiIAyCIm6IBIEVX/+qoiBALuqiJogARO6ibogARF3uqgBdkVXX+/szd/qAFV0V1dkVV3//+7FRc3+7LugRXZkXf/s34urqJoiATIiARF3ZEXdfvdkRVdlVf/P7f/oqJuiiJuqIAAbi6iLqokyIAFVd/7uyYm7qoi6IAETOom6IAETd3ogBXZs3//FZEVXZ2RVVVdXZd3f/+/sRVVs/sm4sgFVVVX//t+6iai6AgEDMgEVd3ZN32R2ZEVXZVX/383/7cybqoATZFRc38+oiYmJsiABFVV37/7Nu6qIuqIAETIpoiABMjIyIBVXbN/+RUVVV3dkVVVUV3/N3//mZERVbP7NuLoAEVRVf/7/uomJuJqLATIBBWV2Tf1kVmZFV2V1f9/N/+zN3+qAF2RUXd/PqIuJibIAARVVd+/+zZuqibqqAAAiICIAATIiEw==";
        let mut encrypted_share = vec![0; share.len() + seal::OVERHEAD_LENGTH];
        seal::encrypt(share.as_bytes(), &keypair.public_key, &mut encrypted_share).unwrap();

        let mut decrypted_share = vec![0; share.len()];
        seal::decrypt(&encrypted_share, &keypair, &mut decrypted_share).unwrap();

        assert_eq!(share.as_bytes(), decrypted_share.as_slice());
    }
}
