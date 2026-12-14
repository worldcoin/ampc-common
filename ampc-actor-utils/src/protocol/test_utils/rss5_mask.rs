#[path = "../../../tests/binary_tower/tower.rs"]
mod tower;

use super::rss5_boolean::{aggregation_word, share};
use crate::execution::{player::Role, session::NetworkSession};
use crate::network::mpc::NetworkValue;
use ampc_secret_sharing::shares::rss5::RssShare;
use binius_field::{BinaryField128b as Limb, Field};
use bytes::Bytes;
use eyre::{bail, ensure, eyre, Result, WrapErr};
use rand::{
    rngs::{OsRng, StdRng},
    RngCore, SeedableRng,
};
use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, task::JoinSet, time::timeout};

const DEALER: usize = 3;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(5);

fn mask_byte_len(rows: usize) -> Result<usize> {
    let bits = rows
        .max(128)
        .checked_next_power_of_two()
        .ok_or_else(|| eyre!("padded gallery width overflows usize"))?;
    let bytes = bits / 8;
    ensure!(
        u32::try_from(bytes).is_ok(),
        "mask exceeds the u32 network byte length"
    );
    Ok(bytes)
}

async fn deal_mask(
    session: &mut NetworkSession,
    rows: usize,
    rng: &mut StdRng,
) -> Result<(Bytes, Instant, Duration)> {
    ensure!(
        session.own_role.index() == DEALER,
        "expected P3 as mask dealer"
    );
    let bytes = mask_byte_len(rows)?;
    let started = Instant::now();
    let mut mask = vec![0; bytes];
    let sampling_started = Instant::now();
    loop {
        rng.fill_bytes(&mut mask);
        if mask.iter().any(|&byte| byte != 0) {
            break;
        }
    }
    let sampling = sampling_started.elapsed();
    let mask = Bytes::from(mask);
    for sender in 0..3 {
        session
            .send_to(NetworkValue::Bytes(mask.clone()), &Role::new(sender))
            .await
            .wrap_err_with(|| format!("sending P3 mask to P{sender}"))?;
    }
    Ok((mask, started, sampling))
}

async fn receive_mask(session: &mut NetworkSession, rows: usize) -> Result<Bytes> {
    let sender = session.own_role.index();
    ensure!(sender < 3, "only P0, P1 and P2 receive the mask");
    let expected = mask_byte_len(rows)?;
    let message = session
        .receive_from(&Role::new(DEALER))
        .await
        .wrap_err_with(|| format!("P{sender} receiving mask from P3"))?;
    let NetworkValue::Bytes(mask) = message else {
        bail!("expected a byte mask from P3");
    };
    ensure!(
        mask.len() == expected,
        "expected {expected} mask bytes from P3, got {}",
        mask.len()
    );
    ensure!(mask.iter().any(|&byte| byte != 0), "P3 sent a zero mask");
    Ok(mask)
}

fn decode_mask(bytes: &[u8]) -> Vec<Limb> {
    let (words, tail) = bytes.as_chunks::<16>();
    assert!(
        tail.is_empty(),
        "validated mask must contain whole 128-bit limbs"
    );
    words
        .iter()
        .map(|&word| Limb::new(u128::from_le_bytes(word)))
        .collect()
}

struct SenderProduct {
    role: usize,
    received: Bytes,
    product: Vec<Limb>,
    multiplication: Duration,
    finished: Instant,
}

async fn sender_product(
    session: Arc<Mutex<NetworkSession>>,
    rows: usize,
    shares: Vec<RssShare<u64>>,
) -> Result<SenderProduct> {
    let mut session = session.lock().await;
    let sender = session.own_role.index();
    let received = timeout(NETWORK_TIMEOUT, receive_mask(&mut session, rows))
        .await
        .wrap_err_with(|| format!("P{sender} timed out waiting for P3's mask"))??;
    drop(session);
    let mask = decode_mask(&received);
    let (pairs, tail) = shares.as_chunks::<2>();
    ensure!(
        tail.is_empty() && pairs.len() == mask.len(),
        "P{sender} shares and mask have different field widths"
    );
    // Consecutive packed RSS5 words encode the low and high halves of one limb.
    let operand: Vec<_> = pairs
        .iter()
        .map(|[low, high]| {
            let low = u128::from(aggregation_word(sender, low));
            let high = u128::from(aggregation_word(sender, high));
            Limb::new(low | (high << 64))
        })
        .collect();
    let started = Instant::now();
    let product = black_box(tower::multiply(&mask, &operand));
    let finished = Instant::now();
    Ok(SenderProduct {
        role: sender,
        received,
        product,
        multiplication: finished - started,
        finished,
    })
}

struct TrialTiming {
    sampling: Duration,
    multiplication: [Duration; 3],
    end_to_end: Duration,
}

async fn run_trial(
    senders: &[Arc<Mutex<NetworkSession>>; 3],
    dealer: &mut NetworkSession,
    dealer_rng: &mut StdRng,
    fixture_rng: &mut StdRng,
    rows: usize,
    matches: &[usize],
) -> Result<TrialTiming> {
    let bytes = mask_byte_len(rows)?;
    // Share the whole padded gallery before starting the dealer clock.
    let mut clear_words = vec![0u64; bytes / 8];
    let mut expected = vec![Limb::ZERO; bytes / 16];
    for &row in matches {
        assert!(row < rows);
        clear_words[row / 64] |= 1u64 << (row % 64);
        expected[row / 128] += Limb::new(1u128 << (row % 128));
    }
    let [shares0, shares1, shares2, _, _] = share(fixture_rng, &clear_words);
    let mut tasks = JoinSet::new();
    for (session, shares) in senders.iter().zip([shares0, shares1, shares2]) {
        tasks.spawn(sender_product(Arc::clone(session), rows, shares));
    }
    let (dealt, started, sampling) = timeout(NETWORK_TIMEOUT, deal_mask(dealer, rows, dealer_rng))
        .await
        .wrap_err("P3 timed out distributing the mask")??;

    // Collect all three completion timestamps before doing any receiver checks.
    let mut results = Vec::with_capacity(3);
    while let Some(result) = tasks.join_next().await {
        results.push(result.wrap_err("5PC sender task failed")??);
    }
    assert_eq!(results.len(), 3);
    let mut multiplication = [Duration::ZERO; 3];
    let mut last_finished = started;
    let mut sum = vec![Limb::ZERO; expected.len()];
    for result in results {
        multiplication[result.role] = result.multiplication;
        last_finished = last_finished.max(result.finished);
        assert!(
            result.received == dealt,
            "P{} mask differs from P3",
            result.role
        );
        assert_eq!(result.product.len(), sum.len());
        for (limb, part) in sum.iter_mut().zip(result.product) {
            *limb += part;
        }
    }
    assert_eq!(
        sum.iter().all(|&limb| limb == Limb::ZERO),
        matches.is_empty(),
        "wrong verdict for {rows} rows, matches={matches:?}"
    );
    if !matches.is_empty() {
        assert!(
            sum == tower::multiply(&decode_mask(&dealt), &expected),
            "wrong masked sum for {rows} rows, matches={matches:?}"
        );
    }
    Ok(TrialTiming {
        sampling,
        multiplication,
        end_to_end: last_finished - started,
    })
}

fn setting(name: &str, default: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).wrap_err_with(|| format!("cannot read {name}")),
    }
}

fn print_timing_row(rows: usize, padded_bits: usize, timings: &mut [TrialTiming]) {
    let n = timings.len();
    let mut median_ms = |stage: fn(&TrialTiming) -> Duration| {
        timings.sort_unstable_by_key(stage);
        let low = stage(&timings[(n - 1) / 2]).as_secs_f64();
        let high = stage(&timings[n / 2]).as_secs_f64();
        (low + high) / 2.0 * 1_000.0
    };
    println!(
        "| {rows} | {padded_bits} | {:.6} | {:.6} | {:.6} | {:.6} | {:.6} |",
        median_ms(|t| t.sampling),
        median_ms(|t| t.multiplication[0]),
        median_ms(|t| t.multiplication[1]),
        median_ms(|t| t.multiplication[2]),
        median_ms(|t| t.end_to_end),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn three_masked_products_sum_to_the_masked_gallery() -> Result<()> {
    use crate::execution::local::{generate_local_identities_orbit5, LocalRuntime};
    use futures::FutureExt;

    let sizes = setting("OR_TREE_ROWS", "128,129")?
        .split(',')
        .map(|n| n.trim().parse::<usize>())
        .collect::<Result<Vec<_>, _>>()
        .wrap_err("OR_TREE_ROWS must be a comma-separated list of nonnegative integers")?;
    let samples: usize = setting("OR_TREE_SAMPLES", "11")?
        .parse()
        .wrap_err("OR_TREE_SAMPLES must be a positive integer")?;
    ensure!(samples > 0, "OR_TREE_SAMPLES must be positive");

    let runtime = timeout(
        NETWORK_TIMEOUT,
        LocalRuntime::new(
            generate_local_identities_orbit5(),
            (0..5).map(|role| [role; 16]).collect(),
        ),
    )
    .await
    .wrap_err("five-party session setup timed out")??;
    let [p0, p1, p2, mut p3, mut p4]: [_; 5] = runtime
        .sessions
        .try_into()
        .map_err(|_| eyre!("expected five local sessions"))?;
    let senders = [p0, p1, p2].map(|p| Arc::new(Mutex::new(p.network_session)));
    let mut dealer_rng = StdRng::from_rng(OsRng).wrap_err("seeding the P3 mask RNG")?;
    let mut fixture_rng = StdRng::seed_from_u64(42);
    let cases: &[(usize, usize, &[usize])] = &[
        (0, 16, &[]),
        (128, 16, &[]),
        (128, 16, &[0]),
        (129, 32, &[]),
        (129, 32, &[128]),
        (10_000, 2_048, &[63, 64, 127, 128, 9_999]),
    ];
    for &(rows, expected_bytes, matches) in cases {
        assert_eq!(mask_byte_len(rows)?, expected_bytes);
        run_trial(
            &senders,
            &mut p3.network_session,
            &mut dealer_rng,
            &mut fixture_rng,
            rows,
            matches,
        )
        .await?;
    }

    println!("\n5PC binius-wiedemann (Binius BinaryField128b limbs, freshly shared zero padding)");
    println!("No-match gallery, three local worker threads, median of {samples} trials after one warmup per size.\n");
    println!("| Rows | Padded bits | P3 sample (ms) | P0 multiply (ms) | P1 multiply (ms) | P2 multiply (ms) | End-to-end (ms) |");
    println!("|---:|---:|---:|---:|---:|---:|---:|");
    for rows in sizes {
        let bytes = mask_byte_len(rows)?;
        let mut timings = Vec::new();
        timings
            .try_reserve_exact(samples)
            .wrap_err("cannot allocate timing samples")?;
        for trial in 0..=samples {
            let timing = run_trial(
                &senders,
                &mut p3.network_session,
                &mut dealer_rng,
                &mut fixture_rng,
                rows,
                &[],
            )
            .await?;
            if trial > 0 {
                timings.push(timing);
            }
        }
        print_timing_row(rows, bytes * 8, &mut timings);
    }
    // All local sends have completed; P4's channel from P3 must be empty.
    assert!(p4
        .network_session
        .receive_from(&Role::new(DEALER))
        .now_or_never()
        .is_none());
    Ok(())
}
