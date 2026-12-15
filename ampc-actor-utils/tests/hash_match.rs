//! Local three-party gallery check. The harness acts as signup and compares two 32-byte tags.
#[path = "or_tree/benchmark.rs"]
mod benchmark;
#[path = "binary_tower/tower.rs"]
mod tower;

use ampc_actor_utils::{
    execution::{
        local::{generate_local_identities, LocalRuntime},
        session::Session,
    },
    protocol::{prf::Prf, test_utils::create_array_sharing},
};
use ampc_secret_sharing::{
    shares::{bit::Bit, VecShare},
    Share,
};
use binius_field::BinaryField128b as Limb;
use eyre::{bail, ensure, Result};
use rand::{rngs::StdRng, RngCore, SeedableRng};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Instant};

struct HashSender {
    combine_shares: bool,
    key: [u8; 32],
}

impl HashSender {
    // Reserve one draw from the shared P1-P2 PRF at session setup. Per-check
    // masks then depend only on the key and ID, independent of task ordering.
    fn from_session(session: &mut Session) -> Result<Self> {
        let (combine_shares, rng) = match session.network_session.own_role.index() {
            1 => (true, session.prf.get_my_prf()),
            2 => (false, session.prf.get_prev_prf()),
            _ => bail!("only P1 and P2 compute hash tags"),
        };
        let mut key = [0; 32];
        rng.fill_bytes(&mut key);
        Ok(Self {
            combine_shares,
            key,
        })
    }

    fn hash_operand(&self, rows: Vec<Share<Bit>>) -> [u8; 32] {
        // u64 LE row count, then one bit per row, LSB first, last byte zero-padded.
        let mut hash = Sha256::new();
        let mut bytes_left = rows.len().div_ceil(8);
        hash.update((rows.len() as u64).to_le_bytes());
        for word in VecShare::new_vec(rows).pack::<u128>() {
            let operand = if self.combine_shares {
                word.a ^ word.b
            } else {
                word.a
            };
            let bytes = operand.convert().to_le_bytes();
            let count = bytes_left.min(bytes.len());
            hash.update(&bytes[..count]);
            bytes_left -= count;
        }
        hash.finalize().into()
    }

    fn masked_hash_tag(&self, comparison_id: u64, rows: Vec<Share<Bit>>) -> [u8; 32] {
        let digest = self.hash_operand(rows);
        let (a, b) = derive_hash_masks(&self.key, comparison_id);
        affine_hash_tag(digest, a, b)
    }
}

fn derive_hash_masks(key: &[u8; 32], comparison_id: u64) -> ([u8; 32], [u8; 32]) {
    let mut base = blake3::Hasher::new_keyed(key);
    base.update(b"ampc/or-tree/sha256/v1");
    base.update(&comparison_id.to_le_bytes());
    let mut candidates = base.clone().update(b"/multiplier").finalize_xof();
    let mut a = [0; 32];
    loop {
        candidates.fill(&mut a);
        if a != [0; 32] {
            break;
        }
    }
    let b = *base.update(b"/offset").finalize().as_bytes();
    (a, b)
}

fn affine_hash_tag(digest: [u8; 32], a: [u8; 32], b: [u8; 32]) -> [u8; 32] {
    // One GF(2^256) element is exactly two little-endian tower limbs, low limb first.
    fn limbs(bytes: &[u8; 32]) -> [Limb; 2] {
        let (words, _) = bytes.as_chunks::<16>();
        [words[0], words[1]].map(|word| Limb::new(u128::from_le_bytes(word)))
    }
    let product = tower::multiply(&limbs(&a), &limbs(&digest));
    let mut tag = b;
    for (chunk, limb) in tag.chunks_exact_mut(16).zip(product) {
        for (byte, product_byte) in chunk.iter_mut().zip(limb.val().to_le_bytes()) {
            *byte ^= product_byte;
        }
    }
    tag
}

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

#[test]
fn hash_mask_domains_and_affine_offset() {
    let key = [0x42; 32];
    let (a, b) = derive_hash_masks(&key, 7);
    let (next_a, next_b) = derive_hash_masks(&key, 8);
    assert_ne!(a, [0; 32]);
    assert_ne!(a, b);
    assert_ne!(a, next_a);
    assert_ne!(b, next_b);
    assert_eq!(affine_hash_tag([0; 32], a, b), b);
    let mut one = [0; 32];
    one[0] = 1;
    assert_eq!(
        affine_hash_tag(one, a, b),
        std::array::from_fn(|i| a[i] ^ b[i])
    );
}

#[test]
fn hash_operand_canonical_encoding() {
    use ampc_secret_sharing::shares::ring_impl::RingElement;

    // 129 rows cross a packing-limb boundary. P2 uses a, while P1 uses a XOR b.
    let rows: Vec<_> = (0..129)
        .map(|i| {
            Share::new(
                RingElement(Bit::new(matches!(i, 0 | 7 | 128))),
                RingElement(Bit::new(i == 1)),
            )
        })
        .collect();
    for (combine_shares, first_byte) in [(false, 0x81), (true, 0x83)] {
        let sender = HashSender {
            combine_shares,
            key: [0; 32],
        };
        let mut expected = 129u64.to_le_bytes().to_vec();
        expected.push(first_byte);
        expected.extend([0u8; 15]);
        expected.push(1);
        assert_eq!(
            sender.hash_operand(rows.clone()),
            <[u8; 32]>::from(Sha256::digest(expected))
        );
    }
}
