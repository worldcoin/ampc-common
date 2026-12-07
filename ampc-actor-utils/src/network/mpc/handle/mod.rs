pub mod config;
pub mod control_channel;
mod data;
mod network_handle;
mod session;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use self::config::MpcConfig;
use self::network_handle::MpcNetworkHandle;
use crate::execution::local::{generate_local_identities, generate_local_identities_orbit5};
use crate::execution::player::{Role, RoleAssignment};
use crate::execution::session::{NetworkSession, Session};
use crate::network::mpc::handle::control_channel::{ControlChannel, MeshControlChannel};
use crate::network::tcp::connection::client::{BoxTcpClient, TcpClient, TlsClient};
use crate::network::tcp::connection::server::{BoxTcpServer, TcpServer, TlsServer};
use crate::network::tcp::{self, TcpStreamConn, TlsClientConfig, TlsConfig, TlsServerConfig};
use crate::protocol::prf::ORBIT5_PARTY_COUNT;
use async_trait::async_trait;
use eyre::Result;
use itertools::izip;
use rustls::{
    crypto::aws_lc_rs::{self, kx_group::MLKEM1024},
    version::TLS13,
    ClientConfig, ServerConfig,
};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_MPC_TIMEOUT: Duration = Duration::from_secs(10);

#[async_trait]
pub trait NetworkHandle: Send + Sync {
    // warning: dropping sessions may close the underlying connection. If other MPC
    // parties are still working, closing the connection may cause the other party to
    // raise an error due to the connection being closed.
    async fn make_network_sessions(&mut self) -> Result<(Vec<NetworkSession>, CancellationToken)>;
    async fn make_sessions(&mut self) -> Result<(Vec<Session>, CancellationToken)>;
    /// Establish a dedicated control-plane channel to each ring neighbour.
    ///
    /// Unlike sessions returned by `make_sessions`, sends on the returned
    /// `ControlChannel` block until the data is flushed to the wire. Use this
    /// for coordination and phase-transition signalling, not data-plane throughput.
    ///
    /// Opens new TCP/TLS connections on every call. Returns an error if connections
    /// cannot be established. If a connection drops during use, operations on the
    /// channel return an error immediately — there is no retry; call this method
    /// again to reconnect.
    async fn control_channel(&mut self) -> Result<Box<dyn ControlChannel>>;

    /// Establish a dedicated control-plane channel to every other party,
    /// addressed by [`Role`] rather than ring position.
    ///
    /// Generalizes `control_channel` beyond the 3-party ring case: use this
    /// for any protocol with more than 3 parties. Same blocking-send,
    /// no-retry semantics as `control_channel`.
    ///
    /// Defaults to an error so existing `NetworkHandle` implementations
    /// outside this crate keep compiling without change; only the
    /// TCP-backed `MpcNetworkHandle` in this crate currently overrides it.
    async fn mesh_control_channel(&mut self) -> Result<Box<dyn MeshControlChannel>> {
        Err(eyre::eyre!(
            "mesh_control_channel is not implemented for this NetworkHandle"
        ))
    }
}

pub struct NetworkHandleArgs {
    pub party_index: usize,
    pub addresses: Vec<String>,
    // using separate addresses for listen and dial (outbound) allows
    // for inserting a proxy between mpc parties, to facilitate network testing
    pub outbound_addresses: Vec<String>,
    pub connection_parallelism: usize,
    pub request_parallelism: usize,
    pub sessions_per_request: usize,
    /// assumes that if tls is Some, everything needed for mutual TLS will
    /// be present
    pub tls: Option<TlsConfig>,
}

pub async fn build_network_handle(
    args: NetworkHandleArgs,
    shutdown_ct: CancellationToken,
) -> Result<Box<dyn NetworkHandle>> {
    build_network_handle_with_timeout(args, shutdown_ct, DEFAULT_MPC_TIMEOUT).await
}

pub async fn build_network_handle_with_timeout(
    args: NetworkHandleArgs,
    shutdown_ct: CancellationToken,
    timeout_duration: Duration,
) -> Result<Box<dyn NetworkHandle>> {
    tcp::init_rustls_crypto_provider();

    let identities = match args.addresses.len() {
        3 => generate_local_identities(),
        n if n == ORBIT5_PARTY_COUNT => generate_local_identities_orbit5(),
        n => eyre::bail!("unsupported party count {n}: expected 3 or {ORBIT5_PARTY_COUNT}"),
    };
    let role_assignments: RoleAssignment = identities
        .iter()
        .enumerate()
        .map(|(index, id)| (Role::new(index), id.clone()))
        .collect();
    let role_assignments = Arc::new(role_assignments);

    let my_index = args.party_index;
    let my_identity = identities[my_index].clone();
    let my_address = &args.addresses[my_index];
    let my_addr = tcp::to_inaddr_any(my_address.parse::<SocketAddr>()?);

    let tcp_config = MpcConfig::new(
        timeout_duration,
        args.connection_parallelism,
        args.request_parallelism * args.sessions_per_request,
    );

    let peers = izip!(identities, &args.outbound_addresses)
        .enumerate()
        .filter(|(idx, _)| *idx != my_index)
        .map(|(_, (id, url))| (id.clone(), url.to_string()));

    macro_rules! build_network_handle {
        ($listener:expr, $connector:expr, $tls:expr) => {
            Ok(Box::new(
                MpcNetworkHandle::new(
                    my_identity,
                    peers,
                    $connector,
                    $listener,
                    tcp_config,
                    shutdown_ct,
                    my_index,
                    role_assignments,
                    $tls,
                )
                .await?,
            ))
        };
    }

    if let Some(tls) = args.tls.as_ref() {
        tracing::info!(
            "Building NetworkHandle, with TLS, from configs: {:?} {:?}",
            tcp_config,
            tls,
        );

        let root_certs = tls.clone().root_certs;

        tracing::info!("Running in full app TLS mode.");
        if tls.private_key.is_none() || tls.leaf_cert.is_none() {
            return Err(eyre::eyre!(
                "TLS configuration is required for this operation"
            ));
        }
        let private_key = tls
            .private_key
            .as_ref()
            .ok_or(eyre::eyre!("Private key is required for TLS"))?;

        let leaf_cert = tls
            .leaf_cert
            .as_ref()
            .ok_or(eyre::eyre!("Leaf certificate is required for TLS"))?;

        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![MLKEM1024];
        let provider = Arc::new(provider);
        let server_builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&TLS13])?;
        let client_builder =
            ClientConfig::builder_with_provider(provider).with_protocol_versions(&[&TLS13])?;

        let listener = TlsServer::new_with_builder(
            my_addr,
            TlsServerConfig::Mutual {
                root_certs: root_certs.clone(),
                key_file: private_key.clone(),
                cert_file: leaf_cert.clone(),
            },
            server_builder,
        )
        .await?;
        let connector = TlsClient::new_with_builder(
            TlsClientConfig::Mutual {
                root_certs,
                key_file: private_key.clone(),
                cert_file: leaf_cert.clone(),
            },
            client_builder,
        )
        .await?;
        build_network_handle!(listener, connector, args.tls.clone())
    } else {
        tracing::info!(
            "Building NetworkHandle, without TLS, from config: {:?}, listen_addr: {:?}",
            tcp_config,
            my_addr
        );
        let listener = BoxTcpServer(TcpServer::new(my_addr).await?);
        let connector = BoxTcpClient(TcpClient::default());
        build_network_handle!(listener, connector, args.tls.clone())
    }
}

pub mod testing {
    use super::*;
    use crate::execution::player::Identity;
    use eyre::Result;
    use futures::future::join_all;
    use itertools::izip;
    use std::{collections::HashSet, net::SocketAddr, sync::LazyLock, time::Duration};
    use tokio::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    static USED_PORTS: LazyLock<Mutex<HashSet<SocketAddr>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));

    async fn get_free_local_addresses(num_ports: usize) -> Result<Vec<SocketAddr>> {
        let mut addresses = vec![];
        while addresses.len() < num_ports {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            if USED_PORTS.lock().await.insert(addr) {
                addresses.push(addr);
            } else {
                tracing::warn!("SocketAddr {addr} already in use, retrying");
            }
        }
        tracing::info!("Found free addresses: {addresses:?}");
        Ok(addresses)
    }

    pub async fn setup_local_mpc_networking(
        parties: Vec<Identity>,
        connection_parallelism: usize,
        request_parallelism: usize,
    ) -> Result<(
        Vec<MpcNetworkHandle<TcpStreamConn, TcpClient>>,
        Vec<Vec<NetworkSession>>,
    )> {
        let mut handles =
            get_local_mpc_handles(parties, connection_parallelism, request_parallelism).await?;

        let results =
            futures::future::join_all(handles.iter_mut().map(|h| h.make_network_sessions())).await;
        let mut sessions = results.into_iter().collect::<Result<Vec<_>, _>>()?;
        let no_ct = sessions.drain(..).map(|(s, _ct)| s).collect::<Vec<_>>();

        Ok((handles, no_ct))
    }

    pub async fn get_local_mpc_handles(
        parties: Vec<Identity>,
        connection_parallelism: usize,
        request_parallelism: usize,
    ) -> Result<Vec<MpcNetworkHandle<TcpStreamConn, TcpClient>>> {
        assert!(
            parties.len() >= 2,
            "MPC networking requires at least 2 parties"
        );

        let config = MpcConfig::new(
            Duration::from_secs(30),
            connection_parallelism,
            request_parallelism,
        );
        let addresses = get_free_local_addresses(parties.len()).await?;
        let shutdown_ct = CancellationToken::new();

        let role_assignments: RoleAssignment = parties
            .iter()
            .enumerate()
            .map(|(index, id)| (Role::new(index), id.clone()))
            .collect();
        let role_assignments = Arc::new(role_assignments);

        let handles_fut = izip!(&parties, &addresses)
            .enumerate()
            .map(|(peer_idx, (id, addr))| {
                let config = config.clone();
                let shutdown_ct = shutdown_ct.clone();
                let parties = parties.clone();
                let addresses = addresses.clone();
                let role_assignments = role_assignments.clone();
                async move {
                    let connector = TcpClient::default();
                    let listener = TcpServer::new(*addr).await?;

                    let peers = izip!(&parties, &addresses)
                        .enumerate()
                        .filter(|(idx, _)| *idx != peer_idx)
                        .map(|(_, (id, url))| (id.clone(), url.to_string()))
                        .collect::<Vec<_>>();

                    let handle: MpcNetworkHandle<TcpStreamConn, TcpClient> = MpcNetworkHandle::new(
                        id.clone(),
                        peers.into_iter(),
                        connector,
                        listener,
                        config,
                        shutdown_ct,
                        peer_idx,
                        role_assignments,
                        None,
                    )
                    .await?;
                    Ok(handle)
                }
            });

        let handles: Vec<MpcNetworkHandle<TcpStreamConn, TcpClient>> = join_all(handles_fut)
            .await
            .into_iter()
            .collect::<Result<Vec<_>, eyre::Report>>()?;

        Ok(handles)
    }

    /// Interleaves a Vec of Vecs into a single Vec by taking one element from each inner Vec in turn.
    /// For example, interleaving `[[1,2,3],[4,5,6],[7,8,9]]` yields `[1,4,7,2,5,8,3,6,9]`.
    pub fn interleave_vecs<T>(vecs: Vec<Vec<T>>) -> Vec<T> {
        let mut result = Vec::new();
        let mut iters: Vec<_> = vecs.into_iter().map(|v| v.into_iter()).collect();
        loop {
            let mut did_push = false;
            for iter in iters.iter_mut() {
                if let Some(item) = iter.next() {
                    result.push(item);
                    did_push = true;
                }
            }
            if !did_push {
                break;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;

    use eyre::Result;
    use rand::Rng;
    use std::time::Duration;

    use tokio::task::JoinSet;
    use tokio::time::sleep;
    use tracing_test::traced_test;

    use crate::execution::local::{generate_local_identities, generate_local_identities_orbit5};
    use crate::execution::player::{Identity, Role};
    use crate::execution::session::NetworkSession;
    use crate::network::mpc::NetworkValue;

    // can only send NetworkValue over the network. PrfKey is easy to make so this is used here.
    fn get_prf() -> NetworkValue {
        let mut rng = rand::thread_rng();
        let mut key = [0u8; 16];
        rng.fill(&mut key);
        NetworkValue::PrfKey(key)
    }

    async fn all_parties_talk(identities: Vec<Identity>, sessions: Vec<NetworkSession>) {
        let mut tasks = JoinSet::new();
        let message_to_next = get_prf();
        let message_to_prev = get_prf();
        let num_parties = identities.len() as u8;

        for (player_id, session) in sessions.into_iter().enumerate() {
            let role = Role::new(player_id);
            let next = role.next(num_parties).index();
            let prev = role.prev(num_parties).index();

            let next_id = identities[next].clone();
            let prev_id = identities[prev].clone();
            let message_to_next = message_to_next.clone();
            let message_to_prev = message_to_prev.clone();

            let mut session = session;
            tasks.spawn(async move {
                // Sending
                session
                    .networking
                    .send(message_to_next.clone(), &next_id)
                    .await
                    .unwrap();
                session
                    .networking
                    .send(message_to_prev.clone(), &prev_id)
                    .await
                    .unwrap();

                // Receiving
                let received_message_from_prev =
                    session.networking.receive(&prev_id).await.unwrap();
                assert_eq!(received_message_from_prev, message_to_next);
                let received_message_from_next =
                    session.networking.receive(&next_id).await.unwrap();
                assert_eq!(received_message_from_next, message_to_prev);
                // Keep connections alive while other parties finish receiving.
                session
            });
        }
        let sessions = tasks.join_all().await;
        drop(sessions);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[traced_test]
    async fn test_mpc_comms_correct() -> Result<()> {
        let identities = generate_local_identities();
        let (_managers, mut sessions) =
            setup_local_mpc_networking(identities.clone(), 1, 4).await?;
        sleep(Duration::from_millis(500)).await;

        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[0].len(), 4);

        let mut iters = vec![];
        for session in sessions.iter_mut() {
            iters.push(session.drain(..));
        }

        let mut session_list = vec![];
        for _ in 0..3 {
            let mut s = vec![];
            for x in iters.iter_mut() {
                s.push(x.next().unwrap());
            }
            session_list.push(s);
        }
        let mut session_list = session_list.drain(..);

        let mut jobs = JoinSet::new();

        // Simple session with one message sent from one party to another
        let mut players = session_list.next().unwrap();
        {
            jobs.spawn(async move {
                // we don't need the last player here
                players.pop();

                let mut bob = players.pop().unwrap();
                let mut alice = players.pop().unwrap();

                // Send a message from the first party to the second party
                let alice_prf = get_prf();
                let alice_msg = alice_prf.clone();

                let task1 = tokio::spawn(async move {
                    alice
                        .networking
                        .send(alice_msg, &"bob".into())
                        .await
                        .unwrap();
                });
                let task2 = tokio::spawn(async move {
                    let rx_msg = bob.networking.receive(&"alice".into()).await.unwrap();
                    assert_eq!(alice_prf, rx_msg);
                });
                let _ = tokio::try_join!(task1, task2).unwrap();
            });
        }

        // Multiple parties sending messages to each other
        let players = session_list.next().unwrap();
        // Each party sending and receiving messages to each other
        {
            let identities = identities.clone();
            jobs.spawn(async move {
                // Test that parties can send and receive messages
                all_parties_talk(identities, players).await;
            });
        }

        let players = session_list.next().unwrap();
        // Parties create a session asynchronously
        {
            // Test that parties can send and receive messages
            all_parties_talk(identities, players).await;
        }

        jobs.join_all().await;

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    #[traced_test]
    async fn test_mpc_comms_correct_five_parties() -> Result<()> {
        let identities = generate_local_identities_orbit5();
        let (_managers, mut sessions) =
            setup_local_mpc_networking(identities.clone(), 1, 1).await?;
        sleep(Duration::from_millis(500)).await;

        assert_eq!(sessions.len(), 5);
        assert_eq!(sessions[0].len(), 1);

        let players: Vec<NetworkSession> = sessions.iter_mut().map(|s| s.remove(0)).collect();
        all_parties_talk(identities, players).await;

        Ok(())
    }
}
