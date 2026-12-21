//! Iris embedding vector types for secret sharing.
//! This is for the "Deep Identifier" use case, where we want to secret-share iris embedding vectors
//! instead of iriscodes.
//!
//! This module provides [IrisVector] and [IrisSecretSharedVector] types for
//! iris embedding vectors (512 elements).

use crate::galois::degree4::{basis, GaloisRingElement, ShamirGaloisRingShare};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use eyre::bail;
use rand::{CryptoRng, Rng};
use rand_distr::{Distribution, StandardNormal};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::Range;

/// Size of iris embedding vectors (512 elements).
pub const IRIS_VECTOR_SIZE: usize = 512;

/// A plaintext iris embedding vector of 512 i8 values that can be secret-shared.
///
/// This is the input type for iris embedding secret sharing operations.
#[derive(Clone)]
pub struct IrisVector(pub [i8; IRIS_VECTOR_SIZE]);

/// A secret-shared iris embedding vector containing 512 u16 values.
///
/// This represents one share of a secret-shared iris embedding vector.
#[derive(Clone, Debug)]
pub struct IrisSecretSharedVector(pub [u16; IRIS_VECTOR_SIZE]);

impl Default for IrisSecretSharedVector {
    fn default() -> Self {
        IrisSecretSharedVector([0u16; IRIS_VECTOR_SIZE])
    }
}

impl IrisSecretSharedVector {
    /// Preprocess a query share for a five-party inner product. Multiplying two
    /// degree-2 Shamir sharings gives degree 4, so all five evaluation points
    /// contribute. The resulting local dot products sum to the plaintext dot
    /// product modulo 2^16. `party_index` is zero-based.
    pub fn multiply_lagrange_coeffs_5_parties(&mut self, party_index: usize) -> eyre::Result<()> {
        let coefficients = ShamirGaloisRingShare::deg_4_lagrange_polys_at_zero();
        let coefficient = coefficients
            .get(party_index)
            .ok_or_else(|| eyre::eyre!("Invalid ORBIT5 party index {party_index}"))?;
        for chunk in self.0.chunks_exact_mut(4) {
            let element = GaloisRingElement::<basis::Monomial>::from_coefs(
                chunk.try_into().expect("four-element chunk"),
            );
            chunk.copy_from_slice(&(element * *coefficient).to_basis_B().coefs);
        }
        Ok(())
    }

    pub fn from_protobuf_share(pb_share: Vec<u32>) -> eyre::Result<Self> {
        let mut arr = [0u16; IRIS_VECTOR_SIZE];
        if pb_share.len() != IRIS_VECTOR_SIZE {
            return Err(eyre::eyre!(
                "Expected {} elements, got {}",
                IRIS_VECTOR_SIZE,
                pb_share.len()
            ));
        }
        for (i, chunk) in pb_share.iter().enumerate() {
            arr[i] = u16::try_from(*chunk)?;
        }
        Ok(IrisSecretSharedVector(arr))
    }
}

impl IrisVector {
    /// Create a new [IrisVector] from an array of 512 i8 values.
    pub fn new(data: [i8; IRIS_VECTOR_SIZE]) -> Self {
        IrisVector(data)
    }

    /// Create a random [IrisVector] with values in the range [-7, 7].
    ///
    /// This is useful for testing and database initialization.
    pub fn random<R: CryptoRng + Rng>(rng: &mut R) -> Self {
        let mut vec = [0i8; IRIS_VECTOR_SIZE];
        for element in &mut vec {
            *element = rng.gen_range(-7..=7);
        }
        IrisVector(vec)
    }

    /// Compute the dot product with another iris embedding vector.
    pub fn dot(&self, other: &IrisVector) -> i16 {
        self.0
            .iter()
            .zip(other.0.iter())
            .map(|(&a, &b)| (a as i16) * (b as i16))
            .sum()
    }

    /// Create a random normalized iris embedding vector.
    ///
    /// This generates a vector with values sampled from a standard normal distribution,
    /// normalized to unit length, and then quantized to i8 values.
    ///
    /// Rejection sampling is used to ensure that the resulting vector has a dot product with itself
    /// that is in the range [2000, 3000].
    ///
    /// This is useful for testing and generating realistic embedding vectors.
    pub fn random_normalized<R: CryptoRng + Rng>(rng: &mut R) -> Self {
        loop {
            let mut v: Vec<f64> = (0..IRIS_VECTOR_SIZE)
                .map(|_| StandardNormal.sample(rng))
                .collect();
            let norm = (v.iter().map(|x| x * x).sum::<f64>()).sqrt();
            v.iter_mut().for_each(|x| *x /= norm);
            let v = Self::quantize(v);
            let v_dot_v = v.dot(&v);
            if (2000..=3000).contains(&v_dot_v) {
                return v;
            }
        }
    }

    /// Quantize a floating-point vector to i8 values.
    ///
    /// This is a private helper method that converts a normalized f64 vector
    /// to an i8 array by scaling values to the range [-7, 7].
    fn quantize(vector: Vec<f64>) -> Self {
        let max = vector.iter().map(|x| x.abs()).fold(f64::MIN, f64::max);
        let vec: [i8; IRIS_VECTOR_SIZE] = vector
            .iter()
            .map(|&x| (x / max * 7.0).round() as i8)
            .collect::<Vec<i8>>()
            .try_into()
            .unwrap();
        IrisVector(vec)
    }

    /// Generate a random iris embedding vector with a dot product within the specified range.
    ///
    /// This method generates a random vector `v2` such that `self.dot(&v2)` is within
    /// the range `[dot + eps.start, dot + eps.end)`.
    ///
    /// # Arguments
    /// * `dot` - Target dot product value
    /// * `eps` - Range for the dot product (relative to `dot`)
    /// * `rng` - Random number generator
    ///
    /// # Panics
    /// Panics if `eps.start >= eps.end`
    ///
    /// # Returns
    /// A random iris embedding vector with dot product in the specified range.
    /// If it fails to find a suitable vector after max_attempts number of attempts
    /// it returns None. It is up to the caller to give another input.
    pub fn random_with_dot<R: CryptoRng + Rng>(
        &self,
        dot: i16,
        eps: Range<i16>,
        rng: &mut R,
    ) -> Option<Self> {
        assert!(
            eps.start < eps.end,
            "Invalid range: start must be less than end"
        );

        let dot_float = (dot as f64 / self.dot(self) as f64).clamp(-1.0, 1.0);
        let max_attempts = 2000;

        // Dequantize
        let mut v1: Vec<f64> = self.0.iter().map(|&x| x as f64).collect();
        let norm = (v1.iter().map(|x| x * x).sum::<f64>()).sqrt();
        v1.iter_mut().for_each(|x| *x /= norm);

        // Rejection sampling
        let mut attempt_counter = 0;

        loop {
            if attempt_counter > max_attempts {
                return None;
            }

            let mut z: Vec<f64> = (0..IRIS_VECTOR_SIZE)
                .map(|_| StandardNormal.sample(rng))
                .collect();

            let dot_z_v1: f64 = z.iter().zip(&v1).map(|(a, b)| a * b).sum();
            z.iter_mut()
                .zip(&v1)
                .for_each(|(z_val, &v_val)| *z_val -= dot_z_v1 * v_val);
            let z_norm = (z.iter().map(|x| x * x).sum::<f64>()).sqrt();
            z.iter_mut().for_each(|x| *x /= z_norm);

            let v2: Vec<f64> = v1
                .iter()
                .zip(z)
                .map(|(&v, z)| dot_float * v + (1.0 - dot_float * dot_float).sqrt() * z)
                .collect();

            let v2 = Self::quantize(v2);
            let actual = self.dot(&v2);

            if actual >= (dot + eps.start) && actual < (dot + eps.end) {
                return Some(v2);
            }
            attempt_counter += 1;
        }
    }

    /// Generate Shamir secret shares from this iris embedding vector.
    ///
    /// This function creates 3 secret shares, each containing 512 u16 values.
    /// The vector is processed in chunks of 4, where each chunk is converted to
    /// a [GaloisRingElement] and then secret-shared.
    ///
    /// # Errors
    /// Returns an error if vector size is not divisible by 4 (should never happen for 512)
    pub fn secret_share<R: CryptoRng + Rng>(
        &self,
        rng: &mut R,
    ) -> eyre::Result<[IrisSecretSharedVector; 3]> {
        #[allow(clippy::manual_is_multiple_of)]
        if IRIS_VECTOR_SIZE % 4 != 0 {
            bail!(
                "Vector size must be divisible by 4, got {}",
                IRIS_VECTOR_SIZE
            );
        }

        let mut shares = [
            IrisSecretSharedVector::default(),
            IrisSecretSharedVector::default(),
            IrisSecretSharedVector::default(),
        ];

        for i in (0..IRIS_VECTOR_SIZE).step_by(4) {
            let element = GaloisRingElement::<basis::A>::from_coefs([
                self.0[i] as u16,
                self.0[i + 1] as u16,
                self.0[i + 2] as u16,
                self.0[i + 3] as u16,
            ]);
            let element = element.to_monomial();
            let share = ShamirGaloisRingShare::encode_3_mat(&element.coefs, rng);
            for j in 0..3 {
                shares[j].0[i] = share[j].y.coefs[0];
                shares[j].0[i + 1] = share[j].y.coefs[1];
                shares[j].0[i + 2] = share[j].y.coefs[2];
                shares[j].0[i + 3] = share[j].y.coefs[3];
            }
        }

        Ok(shares)
    }

    /// Generate Shamir secret shares of this iris embedding vector for the
    /// ORBIT5 (5-party) configuration: one share per party, each containing
    /// 512 u16 values.
    ///
    /// The ORBIT5 counterpart of [`secret_share`](Self::secret_share): the
    /// vector is processed in chunks of 4, each converted to a
    /// [GaloisRingElement] and shared with a degree-2 polynomial evaluated at
    /// 5 points, so any 3 of the 5 shares reconstruct the secret.
    pub fn secret_share_5_parties<R: CryptoRng + Rng>(
        &self,
        rng: &mut R,
    ) -> eyre::Result<[IrisSecretSharedVector; 5]> {
        #[allow(clippy::manual_is_multiple_of)]
        if IRIS_VECTOR_SIZE % 4 != 0 {
            bail!(
                "Vector size must be divisible by 4, got {}",
                IRIS_VECTOR_SIZE
            );
        }

        let mut shares = [
            IrisSecretSharedVector::default(),
            IrisSecretSharedVector::default(),
            IrisSecretSharedVector::default(),
            IrisSecretSharedVector::default(),
            IrisSecretSharedVector::default(),
        ];

        for i in (0..IRIS_VECTOR_SIZE).step_by(4) {
            let element = GaloisRingElement::<basis::A>::from_coefs([
                self.0[i] as u16,
                self.0[i + 1] as u16,
                self.0[i + 2] as u16,
                self.0[i + 3] as u16,
            ]);
            let element = element.to_monomial();
            let share = ShamirGaloisRingShare::encode_5_mat(&element.coefs, rng);
            for j in 0..5 {
                shares[j].0[i] = share[j].y.coefs[0];
                shares[j].0[i + 1] = share[j].y.coefs[1];
                shares[j].0[i + 2] = share[j].y.coefs[2];
                shares[j].0[i + 3] = share[j].y.coefs[3];
            }
        }

        Ok(shares)
    }

    /// Base64-encode the plaintext `i8` vector as standard base64 (with padding).
    /// Mainly useful for tests, dev tooling, and PCP fixture generation.
    pub fn to_base64(&self) -> String {
        let bytes: [u8; IRIS_VECTOR_SIZE] = self.0.map(|v| v as u8);
        STANDARD.encode(bytes)
    }

    pub fn from_base64(s: &str) -> eyre::Result<Self> {
        let bytes = STANDARD
            .decode(s.as_bytes())
            .map_err(|e| eyre::eyre!("IrisVector base64 decode failed: {}", e))?;
        if bytes.len() != IRIS_VECTOR_SIZE {
            bail!(
                "Invalid IrisVector base64 length: expected {} bytes, got {}",
                IRIS_VECTOR_SIZE,
                bytes.len()
            );
        }
        let mut arr = [0i8; IRIS_VECTOR_SIZE];
        for (i, b) in bytes.iter().enumerate() {
            arr[i] = *b as i8;
        }
        Ok(IrisVector(arr))
    }
}

impl fmt::Display for IrisVector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[")?;
        for (i, value) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", value)?;
        }
        write!(f, "]")
    }
}

impl IrisSecretSharedVector {
    /// Get the underlying array of u16 values.
    pub fn as_array(&self) -> &[u16; IRIS_VECTOR_SIZE] {
        &self.0
    }

    /// Get a mutable reference to the underlying array.
    pub fn as_array_mut(&mut self) -> &mut [u16; IRIS_VECTOR_SIZE] {
        &mut self.0
    }

    /// Convert the share to a Vec<u16>.
    pub fn to_vec(&self) -> Vec<u16> {
        self.0.to_vec()
    }

    /// Base64-encode the share as standard base64 (with padding). The byte layout
    /// is the little-endian representation of the underlying `[u16; IRIS_VECTOR_SIZE]`,
    /// producing `IRIS_VECTOR_SIZE * 2` bytes (1024 for the current 512-element layout).
    ///
    /// This is the on-the-wire form orb/mobile encrypt and backend nodes decrypt;
    /// keep encoder and decoder symmetric by using these helpers on both sides.
    pub fn to_base64(&self) -> String {
        let mut bytes = Vec::with_capacity(IRIS_VECTOR_SIZE * 2);
        for value in &self.0 {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        STANDARD.encode(bytes)
    }

    pub fn from_base64(s: &str) -> eyre::Result<Self> {
        let bytes = STANDARD
            .decode(s.as_bytes())
            .map_err(|e| eyre::eyre!("IrisSecretSharedVector base64 decode failed: {}", e))?;
        if bytes.len() != IRIS_VECTOR_SIZE * 2 {
            bail!(
                "Invalid IrisSecretSharedVector base64 length: expected {} bytes ({} u16 elements), got {}",
                IRIS_VECTOR_SIZE * 2,
                IRIS_VECTOR_SIZE,
                bytes.len()
            );
        }
        let mut arr = [0u16; IRIS_VECTOR_SIZE];
        for (i, chunk) in bytes.chunks_exact(2).enumerate() {
            arr[i] = u16::from_le_bytes([chunk[0], chunk[1]]);
        }
        Ok(IrisSecretSharedVector(arr))
    }

    /// Multiply this share by Lagrange coefficients for the given party ID.
    ///
    /// This is used in the reconstruction process.
    pub fn multiply_lagrange_coeffs(&mut self, id: usize) {
        let lagrange_coeffs = ShamirGaloisRingShare::deg_2_lagrange_polys_at_zero();
        for i in (0..self.0.len()).step_by(4) {
            let element = GaloisRingElement::<basis::Monomial>::from_coefs([
                self.0[i],
                self.0[i + 1],
                self.0[i + 2],
                self.0[i + 3],
            ]);
            let element: GaloisRingElement<basis::Monomial> = element * lagrange_coeffs[id - 1];
            let element = element.to_basis_B();
            self.0[i] = element.coefs[0];
            self.0[i + 1] = element.coefs[1];
            self.0[i + 2] = element.coefs[2];
            self.0[i + 3] = element.coefs[3];
        }
    }
}

// Manual Serialize/Deserialize implementation for large arrays
impl Serialize for IrisSecretSharedVector {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0[..].serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for IrisSecretSharedVector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let vec: Vec<u16> = Deserialize::deserialize(deserializer)?;
        if vec.len() != IRIS_VECTOR_SIZE {
            return Err(serde::de::Error::custom(format!(
                "Expected {} elements, got {}",
                IRIS_VECTOR_SIZE,
                vec.len()
            )));
        }
        let mut arr = [0u16; IRIS_VECTOR_SIZE];
        arr.copy_from_slice(&vec);
        Ok(IrisSecretSharedVector(arr))
    }
}

#[cfg(test)]
mod tests {
    use super::IrisSecretSharedVector;
    use super::IrisVector;
    use super::IRIS_VECTOR_SIZE;
    use crate::basis;
    use crate::GaloisRingElement;
    use crate::PartyID;
    use crate::ShamirGaloisRingShare;
    use base64::Engine as _;
    use rand::{rngs::StdRng, thread_rng, SeedableRng};

    /// Reconstruct an iris embedding from all five raw ORBIT5 shares, in the
    /// original party order returned by [`IrisVector::secret_share_5_parties`].
    /// Each chunk is interpolated at zero and converted back from the monomial
    /// basis to the embedding's basis A.
    ///
    /// This is local reconstruction for a caller that already holds every share.
    /// Shares must belong to the same embedding and must not have been
    /// preprocessed for comparison. This does not authenticate shares or detect
    /// every inconsistent sharing.
    ///
    /// # Errors
    /// Returns an error if a reconstructed coefficient is outside the signed
    /// `i8` range, rather than truncating it.
    fn reconstruct_5_parties(shares: &[IrisSecretSharedVector; 5]) -> eyre::Result<IrisVector> {
        let coefficients = ShamirGaloisRingShare::deg_4_lagrange_polys_at_zero();
        let mut result = [0i8; IRIS_VECTOR_SIZE];
        for (chunk_index, chunk) in result.chunks_exact_mut(4).enumerate() {
            let start = chunk_index * 4;
            let mut element = GaloisRingElement::<basis::Monomial>::ZERO;
            for (share, coefficient) in shares.iter().zip(&coefficients) {
                let share_element = GaloisRingElement::from_coefs([
                    share.0[start],
                    share.0[start + 1],
                    share.0[start + 2],
                    share.0[start + 3],
                ]);
                element = element + share_element * *coefficient;
            }
            for (offset, coefficient) in element.to_basis_A().coefs.into_iter().enumerate() {
                chunk[offset] = i8::try_from(coefficient as i16).map_err(|_| {
                    eyre::eyre!(
                        "Reconstructed coefficient at index {} is outside the i8 range",
                        start + offset
                    )
                })?;
            }
        }
        Ok(IrisVector(result))
    }

    #[test]
    fn test_random_normalized() {
        for _ in 0..1000 {
            let mut rng = thread_rng();
            let v = IrisVector::random_normalized(&mut rng);
            let v_dot_v = v.dot(&v);
            assert!((2000..=3000).contains(&v_dot_v));
        }
    }

    #[test]
    fn test_random_normalized_with_dot() {
        for i in 0..1000 {
            if i % 100 == 0 {
                println!("Test iteration: {}", i);
            }
            let mut rng = thread_rng();

            loop {
                // loop until we find a random vector that satisfies this

                let v1 = IrisVector::random_normalized(&mut rng);
                if let Some(v2) = v1.random_with_dot(1000, -10..10, &mut rng) {
                    let dot = v1.dot(&v2);
                    assert!(
                        (990..1010).contains(&dot),
                        "Dot product {} not in range",
                        dot
                    );
                    break;
                }
            }
        }
    }

    #[test]
    fn test_secret_sharing_correctness() {
        let mut rng = thread_rng();
        let original = IrisVector::random_normalized(&mut rng);
        let shares = original.secret_share(&mut rng).unwrap();

        // Simulate reconstruction by using the first two shares.
        let lagrange_coeffs = [
            ShamirGaloisRingShare::deg_1_lagrange_polys_at_zero(PartyID::ID0, PartyID::ID1),
            ShamirGaloisRingShare::deg_1_lagrange_polys_at_zero(PartyID::ID1, PartyID::ID0),
        ];

        let mut reconstructed = [0u16; IRIS_VECTOR_SIZE];
        for (id, share) in shares[0..2].iter().enumerate() {
            let mut share_copy = share.clone();

            for i in (0..share_copy.0.len()).step_by(4) {
                let element = GaloisRingElement::<basis::Monomial>::from_coefs([
                    share_copy.0[i],
                    share_copy.0[i + 1],
                    share_copy.0[i + 2],
                    share_copy.0[i + 3],
                ]);
                let element: GaloisRingElement<basis::Monomial> = element * lagrange_coeffs[id];
                let element = element.to_basis_A();
                share_copy.0[i] = element.coefs[0];
                share_copy.0[i + 1] = element.coefs[1];
                share_copy.0[i + 2] = element.coefs[2];
                share_copy.0[i + 3] = element.coefs[3];
            }
            for (j, entry) in reconstructed.iter_mut().enumerate() {
                *entry = entry.wrapping_add(share_copy.0[j]);
            }
        }

        // Convert reconstructed to i8 and compare with original.
        let reconstructed_i8: Vec<i8> = reconstructed
            .iter()
            .map(|&x| (x as i16) as i8) // Convert back from u16 to i8
            .collect();

        assert_eq!(original.0.to_vec(), reconstructed_i8);
    }

    #[test]
    fn test_5pc_inner_product_preprocessing() {
        let mut rng = StdRng::seed_from_u64(56);
        let mut pairs = vec![
            (IrisVector::new([7; 512]), IrisVector::new([7; 512])),
            (IrisVector::new([7; 512]), IrisVector::new([-7; 512])),
        ];
        pairs.extend((0..10).map(|_| (IrisVector::random(&mut rng), IrisVector::random(&mut rng))));
        for (left, right) in pairs {
            let mut left_shares = left.secret_share_5_parties(&mut rng).unwrap();
            let right_shares = right.secret_share_5_parties(&mut rng).unwrap();
            let mut actual = 0u16;
            for (party, (left, right)) in left_shares.iter_mut().zip(&right_shares).enumerate() {
                left.multiply_lagrange_coeffs_5_parties(party).unwrap();
                for (a, b) in left.0.iter().zip(right.0) {
                    actual = actual.wrapping_add(a.wrapping_mul(b));
                }
            }
            assert_eq!(actual, left.dot(&right) as u16);
        }
        assert!(IrisSecretSharedVector::default()
            .multiply_lagrange_coeffs_5_parties(5)
            .is_err());
    }

    #[test]
    fn test_5pc_embedding_round_trip() {
        let mut rng = StdRng::seed_from_u64(5);
        let mut inputs = vec![
            IrisVector::new([0; IRIS_VECTOR_SIZE]),
            IrisVector::new([-8; IRIS_VECTOR_SIZE]),
            IrisVector::new([7; IRIS_VECTOR_SIZE]),
            // Preserve the entire i8 input range, including sign extension to u16.
            IrisVector::new(std::array::from_fn(|i| i as u8 as i8)),
        ];
        for _ in 0..10 {
            inputs.push(IrisVector::random(&mut rng));
            inputs.push(IrisVector::random_normalized(&mut rng));
        }
        for original in inputs {
            let shares = original.secret_share_5_parties(&mut rng).unwrap();
            let reconstructed = reconstruct_5_parties(&shares).unwrap();
            assert_eq!(reconstructed.0, original.0);

            let decoded = shares
                .map(|share| IrisSecretSharedVector::from_base64(&share.to_base64()).unwrap());
            assert_eq!(reconstruct_5_parties(&decoded).unwrap().0, original.0);
        }
    }

    #[test]
    fn test_5pc_embedding_sharing_uses_fresh_randomness() {
        let mut rng = StdRng::seed_from_u64(6);
        let original = IrisVector::random(&mut rng);
        let first = original.secret_share_5_parties(&mut rng).unwrap();
        let second = original.secret_share_5_parties(&mut rng).unwrap();
        for (a, b) in first.iter().zip(&second) {
            assert_ne!(a.0, b.0);
        }
        assert_eq!(reconstruct_5_parties(&first).unwrap().0, original.0);
        assert_eq!(reconstruct_5_parties(&second).unwrap().0, original.0);
    }

    #[test]
    fn test_5pc_embedding_reconstruction_rejects_out_of_range_coefficients() {
        for invalid in [128u16, (-129i16) as u16] {
            // A constant polynomial with an out-of-range plaintext coefficient.
            let element =
                GaloisRingElement::<basis::A>::from_coefs([invalid, 0, 0, 0]).to_monomial();
            let shares = std::array::from_fn(|_| {
                let mut share = IrisSecretSharedVector::default();
                share.0[..4].copy_from_slice(&element.coefs);
                share
            });
            let error = reconstruct_5_parties(&shares).err().unwrap();
            assert!(error
                .to_string()
                .contains("index 0 is outside the i8 range"));
        }
    }

    #[test]
    fn test_iris_vector_base64_round_trip() {
        let mut rng = thread_rng();
        for _ in 0..50 {
            let original = IrisVector::random_normalized(&mut rng);
            let encoded = original.to_base64();
            let decoded = IrisVector::from_base64(&encoded).expect("decode must succeed");
            assert_eq!(original.0, decoded.0);
        }
    }

    #[test]
    fn test_iris_secret_shared_vector_base64_round_trip() {
        let mut rng = thread_rng();
        for _ in 0..50 {
            let original = IrisVector::random_normalized(&mut rng);
            let shares = original.secret_share(&mut rng).expect("secret_share");
            for share in &shares {
                let encoded = share.to_base64();
                let decoded =
                    IrisSecretSharedVector::from_base64(&encoded).expect("decode must succeed");
                assert_eq!(share.0, decoded.0);
            }
        }
    }

    #[test]
    fn test_iris_vector_from_base64_rejects_wrong_length() {
        let bad = base64::engine::general_purpose::STANDARD.encode([0u8; 100]);
        assert!(IrisVector::from_base64(&bad).is_err());
    }

    #[test]
    fn test_iris_secret_shared_vector_from_base64_rejects_wrong_length() {
        let bad = base64::engine::general_purpose::STANDARD.encode([0u8; 100]);
        assert!(IrisSecretSharedVector::from_base64(&bad).is_err());
    }

    #[test]
    fn test_iris_secret_shared_vector_byte_layout_is_little_endian() {
        // Pin the wire format: encoding [0x0001, 0x0203, ...] produces the exact
        // bytes [0x01, 0x00, 0x03, 0x02, ...]. Regression guard against an
        // accidental endianness flip on either side of the protocol.
        let mut arr = [0u16; IRIS_VECTOR_SIZE];
        arr[0] = 0x0001;
        arr[1] = 0x0203;
        let share = IrisSecretSharedVector(arr);
        let encoded = share.to_base64();
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .unwrap();
        assert_eq!(decoded_bytes[0..4], [0x01, 0x00, 0x03, 0x02]);
    }
}
