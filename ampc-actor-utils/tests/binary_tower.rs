use ampc_actor_utils::{
    execution::{local::LocalRuntime, player::Role, session::Session},
    network::mpc::NetworkValue,
    protocol::test_utils::create_array_sharing,
};
use ampc_secret_sharing::{
    shares::{bit::Bit, VecShare},
    Share,
};
use binius_field::BinaryField128b;
use bytes::Bytes;
use eyre::{bail, ensure, Result, WrapErr};
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, time::timeout};

#[test]
fn first_tower_generator_squares_to_itself_plus_one() {
    // In the canonical tower basis, bit 1 represents x, where x² = x + 1.
    let x = BinaryField128b::new(0b10);
    assert_eq!((x * x).val(), 0b11);
}

async fn sender_product(
    session: Arc<Mutex<Session>>,
    rows: Vec<Share<Bit>>,
) -> Result<(BinaryField128b, Instant)> {
    let mut session = session.lock().await;
    let network = &mut session.network_session;
    let NetworkValue::Bytes(bytes) = network.receive_from(&Role::new(0)).await? else {
        bail!("expected a binary field mask from P0");
    };
    let mask = u128::from_le_bytes(
        bytes
            .as_ref()
            .try_into()
            .wrap_err("expected a 16-byte mask")?,
    );
    ensure!(mask != 0, "dealer sent a zero mask");

    // pack places row i at bit i and zero-fills both components above row 99.
    let packed = VecShare::new_vec(rows).pack::<u128>();
    let [word] = packed.shares() else {
        bail!("expected exactly one 128-bit field element per sender");
    };
    let operand = match network.own_role.index() {
        1 => word.a ^ word.b, // P1 holds (c1, c0)
        2 => word.a,          // P2 holds (c2, c1)
        _ => bail!("only P1 and P2 compute a masked product"),
    };
    let product = black_box(BinaryField128b::new(mask) * BinaryField128b::new(operand.convert()));
    Ok((product, Instant::now()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_operator_masking_100_rows() -> Result<()> {
    const ROWS: usize = 100;
    const SAMPLES: usize = 101;
    let sessions = LocalRuntime::mock_sessions_with_channel().await?;
    let [p0, p1, p2] = sessions.as_slice() else {
        bail!("expected three operator sessions");
    };
    let mut dealer = p0.lock().await;
    let mut dealer_rng = StdRng::from_entropy();
    let mut fixture_rng = StdRng::seed_from_u64(42);

    for match_row in [None, Some(0), Some(ROWS - 1)] {
        let bits = (0..ROWS).map(|i| Bit::new(Some(i) == match_row)).collect();
        let expected = BinaryField128b::new(match_row.map_or(0, |i| 1u128 << i));
        let mut elapsed = Vec::with_capacity(SAMPLES);
        for trial in 0..=SAMPLES {
            let shares = create_array_sharing(&mut fixture_rng, &bits);
            let sender1 = tokio::spawn(sender_product(p1.clone(), shares.p1));
            let sender2 = tokio::spawn(sender_product(p2.clone(), shares.p2));

            let start = Instant::now();
            let mask = dealer_rng.gen_range(1..=u128::MAX);
            let message = NetworkValue::Bytes(Bytes::copy_from_slice(&mask.to_le_bytes()));
            dealer
                .network_session
                .send_to(message.clone(), &Role::new(1))
                .await?;
            dealer
                .network_session
                .send_to(message, &Role::new(2))
                .await?;

            let (sender1, sender2) = timeout(Duration::from_secs(5), async {
                tokio::try_join!(sender1, sender2)
            })
            .await
            .wrap_err("timed out waiting for sender products")??;
            let (left, end1) = sender1?;
            let (right, end2) = sender2?;
            if trial > 0 {
                elapsed.push(end1.max(end2) - start);
            }
            ensure!(
                (left == right) == match_row.is_none(),
                "wrong verdict for {match_row:?}"
            );
            ensure!(
                left + right == BinaryField128b::new(mask) * expected,
                "wrong masked row bit for {match_row:?}"
            );
        }
        elapsed.sort_unstable();
        eprintln!(
            "{ROWS} rows, match_row={match_row:?}, dealer sampling to last product: median {:?} ({SAMPLES} trials)",
            elapsed[SAMPLES / 2]
        );
    }
    Ok(())
}
