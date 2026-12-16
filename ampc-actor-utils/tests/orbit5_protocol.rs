//! Exercise the complete five-party comparison primitive without service actors.

use ampc_actor_utils::{
    execution::{
        local::{generate_local_identities_orbit5, LocalRuntime},
        player::Role,
    },
    protocol::{
        ops::{setup_pairwise_prf_keys, setup_threshold_prf_keys},
        rss5_binary::{binary_add_2_get_msb, full_adder_reduce},
        rss5_ops::{
            dealer_three_party_additive_as_boolean_rss5_batches, open,
            reshare_five_to_three_party_additive, FiveToThreeRoles,
        },
    },
};
use ampc_secret_sharing::{
    iris_vector::{IrisVector, IRIS_VECTOR_SIZE},
    shares::{rss5::ORBIT5_PARTY_COUNT, vecshare_bittranspose::transpose_rss5_u16},
    RingElement,
};
use rand::{rngs::StdRng, SeedableRng};
use std::time::Duration;
use tokio::task::JoinSet;

#[tokio::test]
async fn shared_inner_products_to_opened_msb() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut rng = StdRng::seed_from_u64(0xc2);
        let mut inputs: [Vec<Vec<RingElement<u16>>>; ORBIT5_PARTY_COUNT] =
            std::array::from_fn(|_| Vec::new());
        let mut expected = Vec::new();
        // Reuse both PRF configurations across partial/full packed words and
        // rotated additive recipients; a stream/order mismatch affects later cases.
        for len in [1, 63, 64, 65, 129] {
            let mut party_batches: [Vec<RingElement<u16>>; ORBIT5_PARTY_COUNT] =
                std::array::from_fn(|_| Vec::with_capacity(len));
            let mut expected_batch = Vec::with_capacity(len);
            for comparison in 0..len {
                let (left, right) = match comparison % 8 {
                    0 => (
                        IrisVector::new([0; IRIS_VECTOR_SIZE]),
                        IrisVector::random(&mut rng),
                    ),
                    1 => (
                        IrisVector::new([7; IRIS_VECTOR_SIZE]),
                        IrisVector::new([7; IRIS_VECTOR_SIZE]),
                    ),
                    2 => (
                        IrisVector::new([-8; IRIS_VECTOR_SIZE]),
                        IrisVector::new([7; IRIS_VECTOR_SIZE]),
                    ),
                    _ => (IrisVector::random(&mut rng), IrisVector::random(&mut rng)),
                };
                // Public offsets cover the signed boundary and ring wraparound.
                // Add the offset exactly once to the five-of-five additive sharing.
                let offset = [0u16, 1, 0x7fff, 0x8000, 0xffff][comparison % 5];
                expected_batch.push((left.dot(&right) as u16).wrapping_add(offset) >> 15);
                let mut left_shares = left.secret_share_5_parties(&mut rng).unwrap();
                let right_shares = right.secret_share_5_parties(&mut rng).unwrap();
                for (party, (left, right)) in left_shares.iter_mut().zip(&right_shares).enumerate()
                {
                    left.multiply_lagrange_coeffs_5_parties(party).unwrap();
                    let dot = left
                        .0
                        .iter()
                        .zip(&right.0)
                        .fold(0u16, |sum, (a, b)| sum.wrapping_add(a.wrapping_mul(*b)));
                    party_batches[party].push(RingElement(dot.wrapping_add(if party == 0 {
                        offset
                    } else {
                        0
                    })));
                }
            }
            for (batches, batch) in inputs.iter_mut().zip(party_batches) {
                batches.push(batch);
            }
            expected.push(expected_batch);
        }

        let runtime = LocalRuntime::new(
            generate_local_identities_orbit5(),
            (0..ORBIT5_PARTY_COUNT).map(|i| [i as u8; 16]).collect(),
        )
        .await
        .unwrap();
        let mut jobs = JoinSet::new();
        for (session, inputs) in runtime.sessions.into_iter().zip(inputs) {
            let expected = expected.clone();
            jobs.spawn(async move {
                let mut network = session.network_session;
                let mut pairwise = setup_pairwise_prf_keys(&mut network).await.unwrap();
                let mut threshold = setup_threshold_prf_keys(&mut network).await.unwrap();
                for (case, (input, expected)) in inputs.into_iter().zip(expected).enumerate() {
                    let roles = FiveToThreeRoles {
                        receivers: std::array::from_fn(|i| {
                            Role::new((i + case) % ORBIT5_PARTY_COUNT)
                        }),
                        senders: std::array::from_fn(|i| {
                            Role::new((i + 3 + case) % ORBIT5_PARTY_COUNT)
                        }),
                    };
                    let additive = reshare_five_to_three_party_additive(
                        &mut network,
                        &mut pairwise,
                        &roles,
                        input,
                    )
                    .await
                    .unwrap();
                    let summands = dealer_three_party_additive_as_boolean_rss5_batches(
                        &mut network,
                        &mut threshold,
                        &roles,
                        additive,
                        expected.len(),
                    )
                    .await
                    .unwrap();
                    let planes = summands.map(|summand| transpose_rss5_u16(&summand));
                    let (a, b) = full_adder_reduce(&mut network, &mut threshold, &planes)
                        .await
                        .unwrap();
                    let msb = binary_add_2_get_msb(&mut network, &mut threshold, &a, &b)
                        .await
                        .unwrap();
                    let opened = open(&mut network, &msb).await.unwrap();
                    assert_eq!(opened.len(), expected.len().div_ceil(64));
                    for lane in 0..opened.len() * 64 {
                        assert_eq!(
                            (opened[lane / 64] >> (lane % 64)) & 1,
                            u64::from(expected.get(lane).copied().unwrap_or(0)),
                            "batch {case}, lane {lane} (including zero padding)",
                        );
                    }
                }
            });
        }
        jobs.join_all().await;
    })
    .await
    .expect("five-party protocol chain timed out");
}
