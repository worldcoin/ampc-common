use ampc_secret_sharing::{IntRing2k, RingElement, Share};
use num_traits::Zero;
use rand::{Rng, RngCore};
use rand_distr::{Distribution, Standard};

fn create_single_sharing<R: RngCore, T: IntRing2k>(
    rng: &mut R,
    input: T,
) -> (Share<T>, Share<T>, Share<T>)
where
    Standard: Distribution<T>,
{
    let a = RingElement(rng.gen::<T>());
    let b = RingElement(rng.gen::<T>());
    let c = RingElement(input) - a - b;

    let share1 = Share::new(a, c);
    let share2 = Share::new(b, a);
    let share3 = Share::new(c, b);
    (share1, share2, share3)
}
pub struct LocalShares1D<T: IntRing2k> {
    pub p0: Vec<Share<T>>,
    pub p1: Vec<Share<T>>,
    pub p2: Vec<Share<T>>,
}

impl<T: IntRing2k> LocalShares1D<T> {
    pub fn of_party(&self, party_id: usize) -> &Vec<Share<T>> {
        match party_id {
            0 => &self.p0,
            1 => &self.p1,
            2 => &self.p2,
            _ => panic!("Invalid party id"),
        }
    }
}

pub fn create_array_sharing<R: RngCore, T: IntRing2k>(
    rng: &mut R,
    input: &Vec<T>,
) -> LocalShares1D<T>
where
    Standard: Distribution<T>,
{
    let mut player0 = Vec::new();
    let mut player1 = Vec::new();
    let mut player2 = Vec::new();

    for entry in input {
        let (a, b, c) = create_single_sharing(rng, *entry);
        player0.push(a);
        player1.push(b);
        player2.push(c);
    }
    LocalShares1D {
        p0: player0,
        p1: player1,
        p2: player2,
    }
}

/// Splits `input` into a 5-of-5 additive sharing: five uniformly random
/// ring elements that sum (mod 2^k) to `input`.
pub fn create_single_sharing_additive_5party<R: RngCore, T: IntRing2k>(
    rng: &mut R,
    input: T,
) -> [RingElement<T>; 5]
where
    Standard: Distribution<T>,
{
    let a = RingElement(rng.gen::<T>());
    let b = RingElement(rng.gen::<T>());
    let c = RingElement(rng.gen::<T>());
    let d = RingElement(rng.gen::<T>());
    let e = RingElement(input) - a - b - c - d;
    [a, b, c, d, e]
}

pub struct LocalShares1DAdditive5<T: IntRing2k> {
    shares: [Vec<RingElement<T>>; 5],
}

impl<T: IntRing2k> LocalShares1DAdditive5<T> {
    pub fn of_party(&self, party_id: usize) -> &Vec<RingElement<T>> {
        &self.shares[party_id]
    }
}

pub fn create_array_sharing_additive_5party<R: RngCore, T: IntRing2k>(
    rng: &mut R,
    input: &[T],
) -> LocalShares1DAdditive5<T>
where
    Standard: Distribution<T>,
{
    let mut shares: [Vec<RingElement<T>>; 5] = std::array::from_fn(|_| Vec::new());
    for entry in input {
        let split = create_single_sharing_additive_5party(rng, *entry);
        for (party_shares, share) in shares.iter_mut().zip(split) {
            party_shares.push(share);
        }
    }
    LocalShares1DAdditive5 { shares }
}

/// Locally reconstructs the plaintext value from an n-of-n additive sharing
/// held together (e.g. gathered in a test). Works for any party count, so
/// the same helper covers both a 3-of-3 and a 5-of-5 additive sharing.
pub fn reconstruct_additive_shares<T: IntRing2k>(shares: &[RingElement<T>]) -> T {
    shares
        .iter()
        .fold(RingElement::zero(), |acc, share| acc + *share)
        .convert()
}

#[cfg(test)]
mod rss5_mask;

#[cfg(test)]
pub(crate) mod rss5_boolean {
    use ampc_secret_sharing::shares::rss5::{slot_pair, RssShare};
    use ampc_secret_sharing::RingElement;
    use rand::Rng;
    use std::collections::BTreeMap;

    /// One sender's contribution to 64 packed match bits. Each component is
    /// assigned to the first of P0, P1, P2 that holds it.
    pub fn aggregation_word(sender: usize, share: &RssShare<u64>) -> u64 {
        assert!(
            sender < 3,
            "only P0, P1 and P2 contribute aggregation words"
        );
        let mut word = 0;
        for (slot, component) in share.slots.iter().enumerate() {
            // slot_pair returns the two excluded roles in ascending order.
            let owner = match slot_pair(sender, slot) {
                (0, 1) => 2,
                (0, _) => 1,
                _ => 0,
            };
            if sender == owner {
                word ^= component.0;
            }
        }
        word
    }

    pub fn share(rng: &mut impl Rng, values: &[u64]) -> [Vec<RssShare<u64>>; 5] {
        let mut result: [Vec<RssShare<u64>>; 5] = std::array::from_fn(|_| Vec::new());
        for &value in values {
            // Nine random components and one correction, indexed by excluded pair.
            let mut components = BTreeMap::new();
            let mut correction = value;
            for i in 0..5 {
                for j in i + 1..5 {
                    let component = if (i, j) == (3, 4) {
                        correction
                    } else {
                        rng.gen()
                    };
                    correction ^= component;
                    components.insert((i, j), component);
                }
            }
            for (role, shares) in result.iter_mut().enumerate() {
                shares.push(RssShare {
                    slots: std::array::from_fn(|slot| {
                        RingElement(components[&slot_pair(role, slot)])
                    }),
                });
            }
        }
        result
    }

    pub fn reconstruct(parties: [&[RssShare<u64>]; 5]) -> Vec<u64> {
        let len = parties[0].len();
        assert!(parties.iter().all(|shares| shares.len() == len));
        (0..len)
            .map(|index| {
                let mut components = BTreeMap::new();
                for (role, shares) in parties.iter().enumerate() {
                    for (slot, component) in shares[index].slots.iter().enumerate() {
                        let entry = components
                            .entry(slot_pair(role, slot))
                            .or_insert((component.0, 0));
                        assert_eq!(entry.0, component.0, "inconsistent RSS replicas");
                        entry.1 += 1;
                    }
                }
                assert_eq!(components.len(), 10);
                // XOR each distinct component once, after checking all three replicas.
                components.values().fold(0, |acc, &(value, count)| {
                    assert_eq!(count, 3);
                    acc ^ value
                })
            })
            .collect()
    }

    #[test]
    fn aggregation_assigns_each_component_once() {
        use rand::{rngs::StdRng, SeedableRng};

        // Activate one component at a time. Check each sender separately:
        // XORing all three replicas by mistake would also reconstruct the bit.
        let components_by_sender: [&[(usize, usize)]; 3] = [
            &[(1, 2), (1, 3), (1, 4), (2, 3), (2, 4), (3, 4)],
            &[(0, 2), (0, 3), (0, 4)],
            &[(0, 1)],
        ];
        for (owner, pairs) in components_by_sender.iter().enumerate() {
            for &pair in *pairs {
                for sender in 0..3 {
                    let view = RssShare {
                        slots: std::array::from_fn(|slot| {
                            RingElement(u64::from(slot_pair(sender, slot) == pair))
                        }),
                    };
                    assert_eq!(
                        aggregation_word(sender, &view),
                        u64::from(sender == owner),
                        "component {pair:?}, sender P{sender}"
                    );
                }
            }
        }

        // 65 rows, with matches at rows 63 and 64 (zero-based). Share all
        // 128 bits so the 63 padding bits are freshly shared zeros.
        let expected = [1u64 << 63, 1];
        let views = share(&mut StdRng::seed_from_u64(42), &expected);
        for (i, expected_word) in expected.into_iter().enumerate() {
            let [a, b, c] =
                std::array::from_fn(|sender| aggregation_word(sender, &views[sender][i]));
            assert_eq!(a ^ b ^ c, expected_word, "packed word {i}");
        }
    }
}
