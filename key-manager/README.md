# key-manager

A CLI tool for managing encryption keys used by AMPC parties. It generates ECDH key pairs and manages their storage in AWS S3 (public keys) and AWS Secrets Manager (private keys).

## Kubernetes Usage

Deploy a temporary pod - needs access to the kubernetes cluster, where AMPC is deployed:

```yaml
apiVersion: v1
kind: Pod
metadata:
  name: temporary-key-manager
  namespace: <your-namespace>
spec:
  serviceAccountName: <your-service-account>
  hostNetwork: true
  containers:
  - name: key-manager
    image: ghcr.io/worldcoin/ampc-key-manager:latest
    imagePullPolicy: Always
    command: ["/bin/bash"]
    args: ["-c", "while true; do ping localhost; sleep 60; done"]
  imagePullSecrets:
  - name: github-secret
```

Execute the key rotation command **twice**:

```bash
kubectl exec -n <your-namespace> -it temporary-key-manager -- key-manager \
  --node-id <0|1|2> \
  --env <environment> \
  --region <aws-region> \
  --app-name <app-name> \
  --public-key-bucket-name <bucket-name> \
  --public-key-object-name-prefix <prefix> \
  --public-key-bucket-region <bucket-region> \
  rotate \
  --dry-run false
```

**Arguments:**
- `--node-id` (required): Node identifier, must be `0`, `1`, or `2`
- `--env` (default: `stage`): Environment name
- `--region` (default: `eu-north-1`): AWS region used for the Secrets Manager client (and the S3 client when `--public-key-bucket-region` is unset)
- `--app-name` (default: `iris-mpc`): Application name used in secret IDs
- `--public-key-bucket-name` (default: `wf-smpcv2-stage-public-keys`): S3 bucket name for public keys
- `--public-key-object-name-prefix` (default: `public-key`): Prefix for the public-key S3 object name. The final object key is `{prefix}-{node-id}`. Override when colocating multiple services' public keys in the same bucket to avoid collisions (e.g. `deep-identifier-public-key` when sharing a bucket with `iris-mpc`'s default `public-key`).
- `--public-key-bucket-region` (optional, defaults to `--region`): Override for the S3 bucket's region. Use when the bucket lives in a different region from the Secrets Manager secret (e.g. SM in `eu-central-1`, bucket in `eu-north-1`).
- `--dry-run`: If set, generates keys but doesn't upload them

Delete the temporary pod:

```bash
kubectl delete pod temporary-key-manager -n <your-namespace>
```

## Quantum Box keys

Use `quantum-box` to provision a key or verify its public key against an expected key ID. The command targets a separate, pre-created, KMS-encrypted Secrets Manager secret for each application, environment, party, and generation. Use the full ARN of `{env}/{app-name}/quantum-box-share-encryption-seed-{node-id}-{generation}` from the party's approved AWS account and region. The command takes its region from the ARN. The legacy `rotate` command and S3 options apply to legacy keys.

Run inside the party's authorized boundary. Use the service's existing namespace, for example `iris-mpc`, `face-ampc`, or `deep-identifier`. The Infra and party operator own secret creation and access. The provisioning role needs `GetSecretValue` and `PutSecretValue`. A reader or verification-only role needs `GetSecretValue`. IAM and KMS policies scope access to that party's approved secrets.

```sh
key-manager --env "$environment" --app-name "$app_name" --node-id "$party_id" quantum-box \
  --generation "$generation" --secret-arn "$secret_arn" provision > "$public_entry"
key-manager --env "$environment" --app-name "$app_name" --node-id "$party_id" quantum-box \
  --generation "$generation" --secret-arn "$secret_arn" verify --key-id "$expected_key_id"
```

Provisioning fills an empty generation with a fresh 32-byte OS-random seed stored as `SecretBinary` under the fixed `VersionId` `ampc-quantum-box-seed-v1-00000000`. The version token is scoped to the individual AWS secret and shared by all applications. Re-run provisioning with the same ARN and generation after a timeout or interrupted run to recover the existing version. Keep automatic rotation disabled on these generation secrets. Allocate a new secret for each new generation and retain old versions for the service's cache and replay windows.

The command returns public JSON with `key_b64` (standard padded base64 of the 1216-byte X-Wing public key), `chk` (SHA-256 of the base64 text with a `sha256:` prefix), and `key_id`. The key ID is lowercase hex SHA-256 of `{app-name}/quantum-box/v1/{env}/{node-id}/{generation}`, one NUL byte, and the raw public key. Use `--public-output-file <path>` before the action to also write the same public JSON to a file, such as a Kubernetes termination message. Party ordering, registry publishing, and rollout belong to the service that consumes the entry.
