use std::sync::Arc;

use lh_types::{ForkName, ForkVersionDecode};
use rand::Rng;
use serde::{Deserialize, Serialize};
use silver_crypto_simd::kzg::{
    BYTES_PER_CELL, CELLS_PER_EXT_BLOB, CellBatchVerifier, CellExtender,
};
use ssz::DecodeError;
use ssz_derive::{Decode, Encode};

use crate::{
    BlobsError, BlockValidationError, ExecutionPayload, SignedBeaconBlock, TestRandom,
    fields::{KzgCommitment, KzgCommitments, KzgProof, KzgProofs},
};

pub type Blob = Arc<alloy_consensus::Blob>;
pub type Blobs = Vec<Arc<alloy_consensus::Blob>>;

#[derive(Default)]
pub struct BlobVerifier {
    extender: CellExtender,
    verifier: CellBatchVerifier,
    cells: Vec<[u8; BYTES_PER_CELL]>,
    commitments: Vec<[u8; 48]>,
    proofs: Vec<[u8; 48]>,
    indices: Vec<u64>,
}

impl BlobVerifier {
    pub fn verify(&mut self, blob: &Blob, commitment: &KzgCommitment, proofs: &[KzgProof]) -> bool {
        self.cells.resize(CELLS_PER_EXT_BLOB, [0; BYTES_PER_CELL]);
        let Some(cells) = self.cells.first_chunk_mut() else { return false };
        if !self.extender.compute(&blob.0, cells) {
            return false;
        }
        self.commitments.clear();
        self.commitments.resize(CELLS_PER_EXT_BLOB, commitment.0);
        self.proofs.clear();
        self.proofs.extend(proofs.iter().map(|proof| proof.0));
        self.indices.clear();
        self.indices.extend(0..CELLS_PER_EXT_BLOB as u64);
        self.verifier.verify(&self.commitments, &self.indices, &self.cells, &self.proofs)
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, ssz_derive::Encode)]
pub struct BlobsBundle {
    pub commitments: KzgCommitments,
    pub proofs: KzgProofs,
    pub blobs: Blobs,
}

impl<'de> serde::Deserialize<'de> for BlobsBundle {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct BlobsBundleRaw {
            commitments: KzgCommitments,
            proofs: KzgProofs,
            blobs: Blobs,
        }
        let raw = BlobsBundleRaw::deserialize(deserializer)?;

        let expected_proofs = raw.blobs.len() * CELLS_PER_EXT_BLOB;
        let proofs_valid = raw.proofs.len() == expected_proofs;
        let commitments_valid = raw.commitments.len() == raw.blobs.len();

        if proofs_valid && commitments_valid {
            Ok(Self { commitments: raw.commitments, proofs: raw.proofs, blobs: raw.blobs })
        } else {
            Err(serde::de::Error::custom(format!(
                "BlobsBundle validation failed: expected {} proofs for {} blobs, got {}",
                expected_proofs,
                raw.blobs.len(),
                raw.proofs.len()
            )))
        }
    }
}

impl ssz::Decode for BlobsBundle {
    fn is_ssz_fixed_len() -> bool {
        false
    }

    fn from_ssz_bytes(bytes: &[u8]) -> Result<Self, ssz::DecodeError> {
        #[derive(ssz_derive::Decode)]
        struct BlobsBundleRaw {
            commitments: KzgCommitments,
            proofs: KzgProofs,
            blobs: Blobs,
        }

        let raw = BlobsBundleRaw::from_ssz_bytes(bytes)?;

        if raw.proofs.len() == raw.blobs.len() * CELLS_PER_EXT_BLOB &&
            raw.commitments.len() == raw.blobs.len()
        {
            Ok(Self { commitments: raw.commitments, proofs: raw.proofs, blobs: raw.blobs })
        } else {
            Err(ssz::DecodeError::BytesInvalid(format!(
                "Invalid BlobsBundle: expected {} proofs and {} commitments for {} blobs, got {} proofs and {} commitments",
                raw.blobs.len() * CELLS_PER_EXT_BLOB,
                raw.blobs.len(),
                raw.blobs.len(),
                raw.proofs.len(),
                raw.commitments.len()
            )))
        }
    }
}

impl TestRandom for BlobsBundle {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        let n = rng.random_range(0..=6) as usize;

        let mut bundle = Self::with_capacity(n);

        for _ in 0..n {
            bundle.commitments.push(KzgCommitment::random()).unwrap();
            bundle.proofs.push(KzgProof::random());
            bundle.blobs.push(Arc::new(alloy_consensus::Blob::random()));
        }

        bundle
    }
}

impl BlobsBundle {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            commitments: KzgCommitments::new(Vec::with_capacity(capacity)).unwrap(),
            proofs: Vec::with_capacity(capacity * CELLS_PER_EXT_BLOB),
            blobs: Vec::with_capacity(capacity),
        }
    }

    pub fn validate_ssz_lengths(
        &self,
        max_blobs_per_block: usize,
    ) -> Result<(), BlockValidationError> {
        if self.commitments.len() != self.blobs.len() ||
            self.proofs.len() != self.blobs.len() * CELLS_PER_EXT_BLOB
        {
            return Err(BlockValidationError::BlobsError(BlobsError::BundleMismatch {
                proofs: self.proofs.len(),
                commitments: self.commitments.len(),
                blobs: self.blobs.len(),
            }));
        }

        if self.commitments.len() > max_blobs_per_block {
            return Err(BlockValidationError::BlobsError(BlobsError::BundleTooLarge {
                got: self.commitments.len(),
                max: max_blobs_per_block,
            }));
        }

        Ok(())
    }
    pub fn push_blob(
        &mut self,
        commitment: KzgCommitment,
        proofs: &[KzgProof],
        blob: Blob,
        max_blobs_per_block: usize,
    ) -> Result<(), BlobsError> {
        self.commitments.push(commitment).map_err(|_| BlobsError::BundleTooLarge {
            got: self.blobs.len() + 1,
            max: max_blobs_per_block,
        })?;
        self.proofs.extend_from_slice(proofs);
        self.blobs.push(blob);
        Ok(())
    }

    pub fn iter_blobs(
        &self,
    ) -> Box<dyn Iterator<Item = (&Blob, &KzgCommitment, &[KzgProof])> + '_> {
        // V2: 128 proofs per blob
        Box::new(self.blobs.iter().zip(self.commitments.iter()).enumerate().map(
            |(i, (blob, commitment))| {
                let start = i * CELLS_PER_EXT_BLOB;
                let end = start + CELLS_PER_EXT_BLOB;
                let proofs_slice = &self.proofs[start..end];
                (blob, commitment, proofs_slice)
            },
        ))
    }
}

/// Similar to lighthouse but using our BlobsBundleV1
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Decode, Encode)]
pub struct PayloadAndBlobs {
    pub execution_payload: Arc<ExecutionPayload>,
    pub blobs_bundle: Arc<BlobsBundle>,
}

// From lighthouse
impl ForkVersionDecode for PayloadAndBlobs {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork_name: ForkName) -> Result<Self, DecodeError> {
        let mut builder = ssz::SszDecoderBuilder::new(bytes);
        builder.register_anonymous_variable_length_item()?;
        builder.register_type::<BlobsBundle>()?;
        let mut decoder = builder.build()?;

        if fork_name.deneb_enabled() {
            let execution_payload = Arc::new(decoder.decode_next_with(|bytes| {
                ExecutionPayload::from_ssz_bytes_by_fork(bytes, fork_name)
            })?);
            let blobs_bundle = Arc::new(decoder.decode_next()?);
            Ok(Self { execution_payload, blobs_bundle })
        } else {
            Err(DecodeError::BytesInvalid(format!(
                "ExecutionPayloadAndBlobs decoding for {fork_name} not implemented"
            )))
        }
    }
}

// From lighthouse, replacing the blobs and kzg proofs
#[derive(Debug, Clone, Serialize, Deserialize, Encode)]
pub struct SignedBlockContents {
    pub signed_block: Arc<SignedBeaconBlock>,
    pub kzg_proofs: KzgProofs,
    pub blobs: Blobs,
}

#[cfg(test)]
mod tests {
    use lh_eth2::types::BlobsBundle as LhBlobsBundle;
    use lh_types::{KzgCommitment as LhKzgCommitment, KzgProof as LhKzgProof, MainnetEthSpec};
    use rand::SeedableRng;
    use rand_xorshift::XorShiftRng;
    use ssz::Encode;

    use super::*;
    use crate::{SignedBidSubmissionFulu, TestRandom, test_encode_decode_json};

    #[test]
    fn test_blobs_bundle_() {
        let mut rng = XorShiftRng::from_seed([42; 16]);

        let our_bundle = BlobsBundle::random_for_test(&mut rng);

        let mut lh_bundle = LhBlobsBundle::<MainnetEthSpec>::default();

        for c in our_bundle.commitments.iter() {
            lh_bundle.commitments.push(LhKzgCommitment(c.0)).unwrap();
        }

        for p in &our_bundle.proofs {
            lh_bundle.proofs.push(LhKzgProof(p.0)).unwrap();
        }

        for b in &our_bundle.blobs {
            let blob_bytes: Vec<u8> = b.as_ref().to_vec();
            lh_bundle.blobs.push(blob_bytes.try_into().unwrap()).unwrap();
        }

        assert_eq!(our_bundle.as_ssz_bytes(), lh_bundle.as_ssz_bytes());
    }

    #[test]
    #[ignore = "known bug: stale fixture doesn't satisfy BlobsBundle's 256-proofs-per-blob validation, see gattaca-com/helix#485"]
    fn test_payload_and_blobs_equivalence() {
        let data_json = include_str!("testdata/signed-bid-submission-fulu.json");
        let signed_bid = test_encode_decode_json::<SignedBidSubmissionFulu>(data_json);
        let ex = signed_bid.payload_and_blobs();

        let data_ssz = ex.as_ssz_bytes();

        let ex_test = PayloadAndBlobs::from_ssz_bytes_by_fork(&data_ssz, ForkName::Fulu).unwrap();

        assert_eq!(ex, ex_test)
    }
}
