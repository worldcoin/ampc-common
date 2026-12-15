//! Local three-party gallery check. The harness acts as signup and compares two 32-byte tags.
#[path = "or_tree/benchmark.rs"]
mod benchmark;

use ampc_actor_utils::{
    execution::local::{generate_local_identities, LocalRuntime},
    protocol::{hash_match::HashSender, prf::Prf, test_utils::create_array_sharing},
};
use ampc_secret_sharing::shares::bit::Bit;
use eyre::{bail, ensure, Result};
use rand::{rngs::StdRng, SeedableRng};
use std::{sync::Arc, time::Instant};

async fn hash_senders() -> Result<(HashSender, HashSender)> {
    let seeds = (0..3).map(|_| Prf::gen_seed()).collect();
    let mut runtime = LocalRuntime::new(generate_local_identities(), seeds).await?;
    let [_, p1, p2] = runtime.sessions.as_mut_slice() else {
        bail!("expected three operator sessions");
    };
    Ok((HashSender::from_session(p1)?, HashSender::from_session(p2)?))
}

#[tokio::test]
async fn three_operator_hash_masking() -> Result<()> {
    let (p1, p2) = hash_senders().await?;
    let mut rng = StdRng::seed_from_u64(42);
    let cases: &[(usize, &[usize])] = &[
        (0, &[]),
        (1, &[]),
        (129, &[]),
        (129, &[0]),
        (129, &[128]),
        (129, &[0, 128]),
    ];
    for (id, &(rows, matches)) in cases.iter().enumerate() {
        let mut bits = vec![Bit::new(false); rows];
        for &row in matches {
            bits[row] = Bit::new(true);
        }
        let shares = create_array_sharing(&mut rng, &bits);
        let left = p1.masked_hash_tag(id as u64, shares.p1);
        let right = p2.masked_hash_tag(id as u64, shares.p2);
        assert_eq!(
            left == right,
            matches.is_empty(),
            "rows={rows}, matches={matches:?}"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "run with scripts/bench-or-tree.sh"]
async fn benchmark_hash_gallery() -> Result<()> {
    let (sizes, samples) = benchmark::gallery_settings()?;
    let mut rng = StdRng::seed_from_u64(42);
    println!("SHA-256 local no-match median over {samples} samples after one warmup.");
    println!("| Rows | End-to-end (ms) |");
    println!("|---:|---:|");
    for rows in sizes {
        let (p1, p2) = hash_senders().await?;
        let p1 = Arc::new(p1);
        let bits = vec![Bit::new(false); rows];
        let mut timings = Vec::new();
        timings.try_reserve_exact(samples)?;
        for trial in 0..=samples {
            let shares = create_array_sharing(&mut rng, &bits);
            let id = trial as u64; // Each gallery size starts a fresh session.
            let p1 = Arc::clone(&p1);
            let start = Instant::now();
            let left = tokio::task::spawn_blocking(move || p1.masked_hash_tag(id, shares.p1));
            let right = p2.masked_hash_tag(id, shares.p2);
            ensure!(
                left.await? == right,
                "wrong no-match verdict for {rows} rows"
            );
            if trial > 0 {
                timings.push(start.elapsed());
            }
        }
        timings.sort_unstable();
        let median = (timings[(samples - 1) / 2] + timings[samples / 2]) / 2;
        println!("| {rows} | {:.6} |", median.as_secs_f64() * 1000.0);
    }
    Ok(())
}
