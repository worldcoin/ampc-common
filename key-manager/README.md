# key-manager

A CLI tool for managing encryption keys used by AMPC parties. It generates ECDH (`--key-type ecdh`, default) or Quantum Box / X-Wing (`--key-type quantum-box`) key pairs and manages their storage in AWS S3 (public keys) and AWS Secrets Manager (private keys / seeds via `AWSCURRENT` and `AWSPREVIOUS`).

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

Execute the key rotation command **once** (the decryption reader accepts a missing `AWSPREVIOUS` on initial provisioning, and a single rotation on subsequent updates keeps the outgoing key in `AWSPREVIOUS` so queued shares and replay remain decryptable; running `rotate` twice evicts the outgoing key):

```bash
kubectl exec -n <your-namespace> -it temporary-key-manager -- key-manager \
  --node-id <0|1|2> \
  --env <environment> \
  --region <aws-region> \
  --app-name <app-name> \
  --key-type <ecdh|quantum-box> \
  --public-key-bucket-name <bucket-name> \
  --public-key-object-name-prefix <prefix> \
  --public-key-bucket-region <bucket-region> \
  rotate \
  --dry-run false
```

**Arguments:**
- `--node-id` (required): Node identifier, must be `0`, `1`, `2`, `3`, or `4`
- `--env` (default: `stage`): Environment name
- `--region` (default: `eu-north-1`): AWS region used for the Secrets Manager client (and the S3 client when `--public-key-bucket-region` is unset). Use `eu-central-1` for Quantum Box keys.
- `--app-name` (default: `iris-mpc`): Application name used in secret IDs
- `--key-type` (default: `ecdh`): `ecdh` (Curve25519 sealed-box, secret `{env}/{app-name}/ecdh-private-key-{node-id}`) or `quantum-box` (X-Wing 32-byte seed stored as base64 `SecretString` in `{env}/{app-name}/quantum-box-private-key-{node-id}`)
- `--public-key-bucket-name` (default: `wf-smpcv2-pki-stage`): S3 bucket name for public keys (stage PKI bucket served at `pki-smpcv2-stage.worldcoin.org`; use `wf-smpcv2-prod-public-keys` in prod)
- `--public-key-object-name-prefix` (default: `public-key` for `ecdh`, `quantum-box-public-key` for `quantum-box`): Prefix for the public-key S3 object name. The final object key is `{prefix}-{node-id}`. Override when colocating multiple services' public keys in the same bucket to avoid collisions (e.g. `deep-identifier-public-key` when sharing a bucket with `iris-mpc`'s default `public-key`).
- `--public-key-bucket-region` (optional, defaults to `--region`): Override for the S3 bucket's region. Use when the bucket lives in a different region from the Secrets Manager secret (e.g. SM in `eu-central-1`, bucket in `eu-north-1`).
- `--dry-run`: If set, generates keys and prints the public key and SHA-256 checksum without uploading them

To validate that the stored Secrets Manager key matches the published S3 public key:

```bash
kubectl exec -n <your-namespace> -it temporary-key-manager -- key-manager \
  --node-id <0|1|2> \
  --env <environment> \
  --region <aws-region> \
  --app-name <app-name> \
  --key-type <ecdh|quantum-box> \
  --public-key-bucket-name <bucket-name> \
  --public-key-bucket-region <bucket-region> \
  validate \
  --version-stage AWSCURRENT
```

Delete the temporary pod:

```bash
kubectl delete pod temporary-key-manager -n <your-namespace>
```
