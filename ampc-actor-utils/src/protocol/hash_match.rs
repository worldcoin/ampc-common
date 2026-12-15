use super::tower;
use crate::execution::session::Session;
use ampc_secret_sharing::{
    shares::{bit::Bit, VecShare},
    Share,
};
use binius_field::BinaryField128b as Limb;
use eyre::{bail, Result};
use rand::RngCore;
use sha2::{Digest, Sha256};

/// One of the two senders in a three-party all-zero check on replicated bit shares.
pub struct HashSender {
    combine_shares: bool,
    key: [u8; 32],
}

impl HashSender {
    /// P1 and P2 must reserve the same draw from their shared PRF on the same
    /// session, before scheduling concurrent checks. P0 has no tag to send.
    pub fn from_session(session: &mut Session) -> Result<Self> {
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

    /// Both senders must supply the same ordered set of positions and the same
    /// comparison ID. Never reuse an ID with this key. Equal tags indicate
    /// an all-zero vector, subject to SHA-256 collision resistance.
    pub fn masked_hash_tag(&self, comparison_id: u64, rows: Vec<Share<Bit>>) -> [u8; 32] {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
