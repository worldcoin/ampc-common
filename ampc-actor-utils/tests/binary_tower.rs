//! OR_TREE_ROWS accepts comma-separated gallery sizes. OR_TREE_SAMPLES sets the measured
//! no-match trials per size. The table reports local wall-clock medians in milliseconds.
#[path = "binary_tower/tower.rs"]
mod tower;

use ampc_actor_utils::{
    execution::{local::LocalRuntime, player::Role, session::Session},
    network::mpc::NetworkValue,
    protocol::test_utils::create_array_sharing,
};
use ampc_secret_sharing::{
    shares::{bit::Bit, VecShare},
    Share,
};
use binius_field::{BinaryField128b as Limb, Field};
use bytes::Bytes;
use eyre::{bail, ensure, eyre, Result, WrapErr};
use rand::{rngs::StdRng, RngCore, SeedableRng};
use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, time::timeout};
use tower::multiply;

fn field_limbs(rows: usize) -> Result<usize> {
    let width = rows
        .max(128)
        .checked_next_power_of_two()
        .ok_or_else(|| eyre!("padded gallery width overflows usize"))?;
    let limbs = width / 128;
    // The existing NetworkValue::Bytes framing has a u32 byte length.
    ensure!(
        limbs <= u32::MAX as usize / 16,
        "gallery exceeds the mask message size limit"
    );
    Ok(limbs)
}

fn decode(bytes: &[u8]) -> Vec<Limb> {
    let (chunks, tail) = bytes.as_chunks::<16>();
    assert!(tail.is_empty());
    chunks
        .iter()
        .map(|&word| Limb::new(u128::from_le_bytes(word)))
        .collect()
}

fn sample_mask(rng: &mut StdRng, bytes: &mut [u8]) {
    loop {
        rng.fill_bytes(bytes);
        if bytes.iter().any(|&b| b != 0) {
            return;
        }
    }
}

fn toggle_bit(element: &mut [Limb], index: usize) {
    element[index / 128] += Limb::new(1u128 << (index % 128));
}

#[test]
fn canonical_tower_multiplication() -> Result<()> {
    // At every level t² = 1 + s*t. At the first level s = 1, so 0b10² = 0b11.
    for level in 0..=9 {
        let t_bit = 1usize << level;
        let mut t = vec![Limb::ZERO; field_limbs(t_bit + 1)?];
        toggle_bit(&mut t, t_bit);
        let mut expected = vec![Limb::ZERO; t.len()];
        toggle_bit(&mut expected, 0);
        toggle_bit(&mut expected, t_bit + t_bit / 2);
        assert_eq!(multiply(&t, &t), expected);

        let mut one_plus_t = t.clone();
        toggle_bit(&mut one_plus_t, 0);
        toggle_bit(&mut expected, t_bit);
        assert_eq!(multiply(&one_plus_t, &t), expected);
        assert_eq!(multiply(&t, &one_plus_t), expected);
    }
    // Known product from the four-subproduct Wiedemann recurrence, in low-limb-first order.
    let left = [1, 2, 3, 4].map(Limb::new);
    let right = [5, 6, 7, 8].map(Limb::new);
    let expected = [
        14,
        (5 << 64) | 13,
        (14 << 64) | 4,
        (14 << 96) | (12 << 64) | 15,
    ]
    .map(Limb::new);
    assert_eq!(multiply(&left, &right), expected);
    Ok(())
}

struct SenderResult {
    product: Vec<Limb>,
    multiplication: Duration,
    finished: Instant,
}

async fn sender_product(
    session: Arc<Mutex<Session>>,
    rows: Vec<Share<Bit>>,
) -> Result<SenderResult> {
    let mut session = session.lock().await;
    let network = &mut session.network_session;
    let message = timeout(Duration::from_secs(5), network.receive_from(&Role::new(0)))
        .await
        .wrap_err("timed out waiting for the dealer mask")??;
    let NetworkValue::Bytes(bytes) = message else {
        bail!("expected a binary field mask from P0");
    };
    let limbs = field_limbs(rows.len())?;
    ensure!(
        bytes.len() == 16 * limbs,
        "mask width disagrees with gallery size"
    );
    ensure!(bytes.iter().any(|&b| b != 0), "dealer sent a zero mask");
    let mask = decode(&bytes);

    // pack zero-fills the last partial limb. The remaining whole limbs are zero shares too.
    let packed = VecShare::new_vec(rows).pack::<u128>();
    let mut operand = vec![Limb::ZERO; limbs];
    for (limb, word) in operand.iter_mut().zip(packed) {
        let component = match network.own_role.index() {
            1 => word.a ^ word.b, // P1 holds (c1, c0)
            2 => word.a,          // P2 holds (c2, c1)
            _ => bail!("only P1 and P2 compute a masked product"),
        };
        *limb = Limb::new(component.convert());
    }
    let multiply_started = Instant::now();
    let product = black_box(multiply(&mask, &operand));
    let finished = Instant::now();
    Ok(SenderResult {
        product,
        multiplication: finished - multiply_started,
        finished,
    })
}

struct TrialTiming {
    sampling: Duration,
    multiplication: [Duration; 2],
    end_to_end: Duration,
}

fn print_timing_row(rows: usize, padded_bits: usize, timings: &mut [TrialTiming]) {
    let n = timings.len();
    let mut median_ms = |stage: fn(&TrialTiming) -> Duration| {
        timings.sort_unstable_by_key(stage);
        let median = (stage(&timings[(n - 1) / 2]) + stage(&timings[n / 2])) / 2;
        median.as_secs_f64() * 1_000.0
    };
    println!(
        "| {rows} | {padded_bits} | {:.6} | {:.6} | {:.6} | {:.6} |",
        median_ms(|t| t.sampling),
        median_ms(|t| t.multiplication[0]),
        median_ms(|t| t.multiplication[1]),
        median_ms(|t| t.end_to_end)
    );
}

fn setting(name: &str, default: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).wrap_err_with(|| format!("cannot read {name}")),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_operator_masking() -> Result<()> {
    let sizes = setting("OR_TREE_ROWS", "0,100,128,129,257")?
        .split(',')
        .map(|n| n.trim().parse::<usize>())
        .collect::<Result<Vec<_>, _>>()
        .wrap_err("OR_TREE_ROWS must be a comma-separated list of nonnegative integers")?;
    let samples: usize = setting("OR_TREE_SAMPLES", "101")?
        .parse()
        .wrap_err("OR_TREE_SAMPLES must be a positive integer")?;
    ensure!(samples > 0, "OR_TREE_SAMPLES must be positive");
    println!("\nEncoding: binius-wiedemann (Binius BinaryField128b limbs in a Wiedemann tower, one bit per row, least-significant bit first, zero-padded shares).");
    println!("No-match gallery, median milliseconds over {samples} trials after one warmup (in-process channels).\n");
    println!("| Rows | Padded bits | P0 sample (ms) | P1 multiply (ms) | P2 multiply (ms) | End-to-end (ms) |");
    println!("|---:|---:|---:|---:|---:|---:|");
    for rows in sizes {
        measure_gallery(rows, samples).await?;
    }
    Ok(())
}

async fn measure_gallery(rows: usize, samples: usize) -> Result<()> {
    let limbs = field_limbs(rows)?;
    let sessions = LocalRuntime::mock_sessions_with_channel().await?;
    let [p0, p1, p2] = sessions.as_slice() else {
        bail!("expected three operator sessions");
    };
    let mut dealer = p0.lock().await;
    let mut dealer_rng = StdRng::from_entropy();
    let mut fixture_rng = StdRng::seed_from_u64(42);

    // Exercise each side of the top-level split, including a match in both halves.
    let mid = limbs * 64;
    let mut patterns = vec![
        vec![],
        vec![0],
        vec![rows.saturating_sub(1)],
        vec![mid - 1],
        vec![mid],
        vec![mid - 1, mid],
    ];
    patterns.retain(|p| p.iter().all(|&i| i < rows));
    patterns.sort_unstable();
    patterns.dedup();
    let mut timings = Vec::new();
    timings
        .try_reserve_exact(samples)
        .wrap_err("cannot allocate timing samples")?;
    for matches in patterns {
        let mut bits = vec![Bit::new(false); rows];
        let mut expected = vec![Limb::ZERO; limbs];
        for &i in &matches {
            bits[i] = Bit::new(true);
            toggle_bit(&mut expected, i);
        }
        // Use the same no-match workload at every size; also verify each nonempty pattern once.
        let measured_trials = if matches.is_empty() { samples } else { 0 };
        for trial in 0..=measured_trials {
            let shares = create_array_sharing(&mut fixture_rng, &bits);
            let sender1 = tokio::spawn(sender_product(p1.clone(), shares.p1));
            let sender2 = tokio::spawn(sender_product(p2.clone(), shares.p2));

            let start = Instant::now();
            let mut mask = vec![0u8; limbs * 16];
            let sampling_started = Instant::now();
            sample_mask(&mut dealer_rng, &mut mask);
            let sampled = Instant::now();
            let mask = Bytes::from(mask);
            let message = NetworkValue::Bytes(mask.clone());
            dealer
                .network_session
                .send_to(message.clone(), &Role::new(1))
                .await?;
            dealer
                .network_session
                .send_to(message, &Role::new(2))
                .await?;

            let (sender1, sender2) = tokio::try_join!(sender1, sender2)?;
            let left = sender1?;
            let right = sender2?;
            if trial > 0 {
                timings.push(TrialTiming {
                    sampling: sampled - sampling_started,
                    multiplication: [left.multiplication, right.multiplication],
                    end_to_end: left.finished.max(right.finished) - start,
                });
            }
            ensure!(
                (left.product == right.product) == matches.is_empty(),
                "wrong verdict for rows={rows}, matches={matches:?}"
            );
            ensure!(
                left.product
                    .iter()
                    .zip(&right.product)
                    .map(|(&a, &b)| a + b)
                    .eq(multiply(&decode(&mask), &expected)),
                "wrong masked vector for rows={rows}, matches={matches:?}"
            );
        }
    }
    print_timing_row(rows, limbs * 128, &mut timings);
    Ok(())
}
