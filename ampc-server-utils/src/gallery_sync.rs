//! Public gallery metadata, exchanged once during startup.
use crate::{config::ServerCoordinationConfig, server_coordination::try_get_endpoint_other_nodes};
use axum::{http::StatusCode, routing::get, Json, Router};
use eyre::{ensure, Result, WrapErr};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::Debug,
    sync::{Arc, RwLock},
};

/// Structural gallery state. Never include party-local secret shares in the digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalleryState {
    pub db_len: u64,
    pub next_available_serial_id: i64,
    pub serial_ids_digest: [u8; 32],
}

/// Row count, serial allocator, and digest of the loaded gallery's revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalleryStateWithRevisionDigest {
    pub db_len: u64,
    pub next_available_serial_id: i64,
    pub share_revisions_digest: [u8; 32],
}

/// Domain prefix for share revision digests, matching the Deep Identifier encoding.
pub const SHARE_REVISION_DIGEST_DOMAIN: &str = "di-ampc-share-revisions-v1";

/// Computes SHA-256 over the domain prefix and the pairs supplied in gallery order.
pub struct ShareRevisionHasher(Sha256);

impl Default for ShareRevisionHasher {
    fn default() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(SHARE_REVISION_DIGEST_DOMAIN);
        Self(hasher)
    }
}

impl ShareRevisionHasher {
    /// Append the next loaded row's big-endian serial ID and 32-byte revision.
    pub fn update(&mut self, serial_id: i64, share_revision: &[u8; 32]) {
        self.0.update(serial_id.to_be_bytes());
        self.0.update(share_revision);
    }

    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

/// Compare public metadata, identifying the conflicting party in the error.
pub fn ensure_gallery_consistency<'a>(
    local: &GalleryState,
    peers: impl IntoIterator<Item = (usize, &'a GalleryState)>,
) -> Result<()> {
    for (party, peer) in peers {
        ensure_matching_gallery(local, party, peer)?;
    }
    Ok(())
}

fn ensure_matching_gallery<T: Debug + Eq>(local: &T, party: usize, peer: &T) -> Result<()> {
    ensure!(
        local == peer,
        "Gallery mismatch with party {party}: local={local:?}, peer={peer:?}"
    );
    Ok(())
}

/// Fail if the database changed while the final gallery was being loaded.
pub fn ensure_gallery_unchanged(before: &GalleryState, after: &GalleryState) -> Result<()> {
    ensure!(
        before == after,
        "Gallery changed during startup loading: before={before:?}, after={after:?}"
    );
    Ok(())
}

/// Publishes the structural snapshot for the cross-node gallery check.
#[derive(Clone, Default)]
pub struct GallerySync(GalleryExchange<GalleryState>);

impl GallerySync {
    /// Merge these routes into the coordination server before startup barriers.
    pub fn routes(&self) -> Router {
        self.0.routes()
    }

    /// Publish fresh post-recovery metadata and wait for every peer's snapshot.
    pub async fn check(
        &self,
        config: &ServerCoordinationConfig,
        local: GalleryState,
    ) -> Result<()> {
        self.0.check(config, local).await
    }
}

/// Compares structural metadata and a digest over the loaded gallery revisions.
/// All participating servers must use the revision-aware exchange.
#[derive(Clone, Default)]
pub struct RevisionAwareGallerySync(GalleryExchange<GalleryStateWithRevisionDigest>);

impl RevisionAwareGallerySync {
    /// Register the revision-aware `/gallery-sync` route before startup barriers.
    pub fn routes(&self) -> Router {
        self.0.routes()
    }

    /// Publish the loaded gallery metadata and require the same state on all peers.
    pub async fn check(
        &self,
        config: &ServerCoordinationConfig,
        local: GalleryStateWithRevisionDigest,
    ) -> Result<()> {
        self.0.check(config, local).await
    }
}

#[derive(Clone)]
struct GalleryExchange<T>(Arc<RwLock<Option<T>>>);

impl<T> Default for GalleryExchange<T> {
    fn default() -> Self {
        Self(Arc::new(RwLock::new(None)))
    }
}

impl<T> GalleryExchange<T>
where
    T: Clone + Debug + Eq + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    fn routes(&self) -> Router {
        let shared = self.clone();
        Router::new().route(
            "/gallery-sync",
            get(move || {
                let state = shared.0.read().expect("gallery lock poisoned").clone();
                async move { state.map(Json).ok_or(StatusCode::SERVICE_UNAVAILABLE) }
            }),
        )
    }

    async fn check(&self, config: &ServerCoordinationConfig, local: T) -> Result<()> {
        config.validate()?;
        let node_count = config.node_hostnames.len();
        *self.0.write().expect("gallery lock poisoned") = Some(local.clone());
        let responses = tokio::time::timeout(
            std::time::Duration::from_secs(config.startup_sync_timeout_secs),
            async {
                loop {
                    let responses = try_get_endpoint_other_nodes(config, "gallery-sync").await?;
                    if responses
                        .iter()
                        .all(|(status, _)| *status != StatusCode::SERVICE_UNAVAILABLE)
                    {
                        return Ok::<_, eyre::Report>(responses);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(
                        config.http_query_retry_delay_ms,
                    ))
                    .await;
                }
            },
        )
        .await
        .wrap_err_with(|| {
            format!(
                "Timed out gathering post-recovery gallery state for party {}",
                config.party_id
            )
        })??;
        // The coordination client returns peers in ascending party order, excluding this party.
        ensure!(
            responses.len() == node_count - 1,
            "Expected {} gallery snapshots, received {}",
            node_count - 1,
            responses.len()
        );
        let parties = (0..node_count).filter(|party| *party != config.party_id);
        for (party, (status, body)) in parties.zip(responses) {
            ensure!(
                status.is_success(),
                "Party {party} returned {status} for post-recovery gallery state"
            );
            let peer: T = serde_json::from_slice(&body)
                .wrap_err_with(|| format!("Invalid gallery state from party {party}"))?;
            ensure_matching_gallery(&local, party, &peer)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn state() -> GalleryState {
        GalleryState {
            db_len: 2,
            next_available_serial_id: 43,
            serial_ids_digest: [7; 32],
        }
    }
    #[test]
    fn sparse_and_empty_galleries_agree() {
        for local in [
            state(),
            GalleryState {
                db_len: 0,
                next_available_serial_id: 43,
                serial_ids_digest: [0; 32],
            },
        ] {
            assert!(ensure_gallery_consistency(&local, [(0, &local), (2, &local)]).is_ok());
            assert!(ensure_gallery_unchanged(&local, &local).is_ok());
        }
    }
    #[test]
    fn mismatches_identify_party_and_state_and_detect_load_changes() {
        let local = state();
        let mut peers = [state(), state(), state()];
        peers[0].db_len += 1;
        peers[1].next_available_serial_id += 1;
        peers[2].serial_ids_digest[0] += 1;
        for peer in peers {
            let error = ensure_gallery_consistency(&local, [(2, &peer)])
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("party 2") && error.contains("local=") && error.contains("peer=")
            );
            assert!(ensure_gallery_unchanged(&local, &peer).is_err());
        }
    }
    async fn start_gallery_servers(
        routes: impl IntoIterator<Item = Router>,
    ) -> (tokio::task::JoinSet<()>, Vec<ServerCoordinationConfig>) {
        let mut servers = tokio::task::JoinSet::new();
        let mut ports = Vec::new();
        for router in routes {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            ports.push(listener.local_addr().unwrap().port().to_string());
            servers.spawn(async move { axum::serve(listener, router).await.unwrap() });
        }
        let node_count = ports.len();
        let configs = (0..node_count)
            .map(|party| {
                serde_json::from_value(serde_json::json!({
                    "party_id": party,
                    "node_hostnames": serde_json::to_string(&vec!["127.0.0.1"; node_count]).unwrap(),
                    "healthcheck_ports": serde_json::to_string(&ports).unwrap(),
                    "http_query_retry_delay_ms": 1,
                    "startup_sync_timeout_secs": 5
                }))
                .unwrap()
            })
            .collect();
        (servers, configs)
    }

    fn digest_revisions(rows: &[(i64, [u8; 32])]) -> [u8; 32] {
        let mut hasher = ShareRevisionHasher::default();
        for (serial_id, revision) in rows {
            hasher.update(*serial_id, revision);
        }
        hasher.finalize()
    }

    #[test]
    fn share_revision_digest_matches_deep_identifier_encoding() {
        let rows = [(1, [42; 32]), (5, [7; 32])];
        let digest = digest_revisions(&rows);
        assert_eq!(
            hex::encode(digest),
            "ae8ba1645cae0a3ac11969bd9156e8714a5a1e63b54b692ee129d17f76a11c85"
        );
        assert_ne!(digest, digest_revisions(&[rows[1], rows[0]]));
    }

    #[test]
    fn legacy_and_revision_aware_responses_carry_distinct_digests() {
        let legacy = serde_json::to_value(state()).unwrap();
        assert_eq!(
            legacy,
            serde_json::json!({
                "db_len": 2,
                "next_available_serial_id": 43,
                "serial_ids_digest": vec![7; 32],
            })
        );
        let revision_aware = serde_json::to_value(GalleryStateWithRevisionDigest {
            db_len: 2,
            next_available_serial_id: 43,
            share_revisions_digest: [8; 32],
        })
        .unwrap();
        assert_eq!(
            revision_aware,
            serde_json::json!({
                "db_len": 2,
                "next_available_serial_id": 43,
                "share_revisions_digest": vec![8; 32],
            })
        );
        assert!(serde_json::from_value::<GalleryStateWithRevisionDigest>(legacy).is_err());
        assert!(serde_json::from_value::<GalleryState>(revision_aware).is_err());
    }

    #[tokio::test]
    async fn revision_aware_sync_requires_matching_revisions() {
        for mismatch in [false, true] {
            let syncs = std::array::from_fn::<_, 3, _>(|_| RevisionAwareGallerySync::default());
            let (_servers, configs) =
                start_gallery_servers(syncs.iter().map(RevisionAwareGallerySync::routes)).await;
            let local = GalleryStateWithRevisionDigest {
                db_len: 2,
                next_available_serial_id: 43,
                share_revisions_digest: digest_revisions(&[(1, [7; 32]), (5, [8; 32])]),
            };
            let mut last = local.clone();
            if mismatch {
                last.share_revisions_digest = digest_revisions(&[(1, [7; 32]), (5, [9; 32])]);
            }
            let results = futures::future::join_all(
                syncs
                    .iter()
                    .zip(&configs)
                    .zip([local.clone(), local, last])
                    .map(|((sync, config), snapshot)| sync.check(config, snapshot)),
            )
            .await;
            if mismatch {
                assert!(results.iter().all(Result::is_err));
                for result in &results[..2] {
                    let message = result.as_ref().unwrap_err().to_string();
                    assert!(
                        message.contains("Gallery mismatch with party 2"),
                        "{message}"
                    );
                }
            } else {
                assert!(results.iter().all(Result::is_ok));
            }
        }
    }

    #[tokio::test]
    async fn exchanges_post_recovery_state_and_reports_conflicting_party() {
        for node_count in [3, 5] {
            for mismatch in [false, true] {
                let syncs: Vec<_> = (0..node_count).map(|_| GallerySync::default()).collect();
                let (_servers, configs) =
                    start_gallery_servers(syncs.iter().map(GallerySync::routes)).await;
                let last_party = node_count - 1;
                let results =
                    futures::future::join_all(syncs.iter().zip(&configs).enumerate().map(
                        |(party, (sync, config))| async move {
                            let mut local = state();
                            if party == last_party {
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                                if mismatch {
                                    local.serial_ids_digest[0] += 1;
                                }
                            }
                            sync.check(config, local).await
                        },
                    ))
                    .await;
                for (party, result) in results.into_iter().enumerate() {
                    if mismatch {
                        let error = result.unwrap_err().to_string();
                        if party != last_party {
                            assert!(error.contains(&format!("party {last_party}")), "{error}");
                        }
                    } else {
                        result.unwrap();
                    }
                }
            }
        }
    }
}
