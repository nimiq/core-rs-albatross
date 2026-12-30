use std::{cmp::Ordering, hash::Hasher, io, mem, ops::Range};

use nimiq_bls::{AggregatePublicKey, AggregateSignature, LazyAggregateSignature};
use nimiq_collections::BitSet;
use nimiq_hash::{Blake2bHash, Blake2sHash, Hash as _, HashOutput, SerializeContent};
use nimiq_keys::{
    Address, Ed25519PublicKey as SchnorrPublicKey, Ed25519Signature as SchnorrSignature,
};
use nimiq_primitives::{
    networks::NetworkId,
    policy::{upgrades, Policy},
    slots_allocation::{Validator, Validators},
    TendermintIdentifier, TendermintProposal, TendermintStep, TendermintVote,
};
use nimiq_serde::{Deserialize, Serialize, SerializedMaxSize};
use nimiq_transaction::{
    DoubleProposalLocator, DoubleVoteLocator, EquivocationLocator, ForkLocator,
};
use thiserror::Error;

use crate::{multisig::checked_signer_slots, MacroHeader, MicroHeader, MultiSignature};

/// An equivocation proof proves that a validator misbehaved.
///
/// This can come in several forms, but e.g. producing two blocks in a single slot or voting twice
/// in the same round.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, SerializedMaxSize)]
pub enum EquivocationProof {
    Fork(ForkProof),
    DoubleProposal(DoubleProposalProof),
    DoubleVote(DoubleVoteProof),
}

fn get_validator<'a>(
    validators: &'a Validators,
    address: &Address,
) -> Result<&'a Validator, EquivocationProofError> {
    validators
        .get_validator_by_address(address)
        .ok_or(EquivocationProofError::InvalidValidatorAddress)
}

fn uncompress_signature(
    signature: &LazyAggregateSignature,
) -> Result<&AggregateSignature, EquivocationProofError> {
    signature
        .uncompress()
        .ok_or(EquivocationProofError::InvalidJustification)
}

impl EquivocationProof {
    /// Locator of this proof.
    ///
    /// It is used to check that only one proof of an equivocation can be
    /// included for a given equivocation locator.
    pub fn locator(&self) -> EquivocationLocator {
        use self::EquivocationProof::*;
        match self {
            Fork(proof) => proof.locator().into(),
            DoubleProposal(proof) => proof.locator().into(),
            DoubleVote(proof) => proof.locator().into(),
        }
    }

    /// Network ID this equivocation happened on. This assumes that the equivocation proof is valid.
    pub fn network(&self) -> NetworkId {
        use self::EquivocationProof::*;
        match self {
            Fork(proof) => proof.network(),
            DoubleProposal(proof) => proof.network(),
            DoubleVote(proof) => proof.network(),
        }
    }

    /// Address of the offending validator.
    pub fn validator_address(&self) -> &Address {
        use self::EquivocationProof::*;
        match self {
            Fork(proof) => proof.validator_address(),
            DoubleProposal(proof) => proof.validator_address(),
            DoubleVote(proof) => proof.validator_address(),
        }
    }

    /// Returns the block number of an equivocation proof. This assumes that the equivocation proof
    /// is valid.
    pub fn block_number(&self) -> u32 {
        use self::EquivocationProof::*;
        match self {
            Fork(proof) => proof.block_number(),
            DoubleProposal(proof) => proof.block_number(),
            DoubleVote(proof) => proof.block_number(),
        }
    }

    /// Check if an equivocation proof contains a valid offense.
    ///
    /// The parameter `validators` must be the historic validators at the time of the offense.
    pub fn verify(
        &self,
        network: NetworkId,
        validators: &Validators,
    ) -> Result<(), EquivocationProofError> {
        if network != self.network() {
            return Err(EquivocationProofError::NetworkMismatch);
        }
        self.verify_excluding_address_and_network(
            validators,
            get_validator(validators, self.validator_address())?,
        )
    }

    /// Check if an equivocation proof contains a valid offense, but do not check attribution to
    /// the `validator_address`.
    pub fn verify_excluding_address_and_network(
        &self,
        validators: &Validators,
        validator: &Validator,
    ) -> Result<(), EquivocationProofError> {
        use self::EquivocationProof::*;
        match self {
            Fork(proof) => proof.verify_excluding_address_and_network(&validator.signing_key),
            DoubleProposal(proof) => {
                proof.verify_excluding_address_and_network(&validator.signing_key)
            }
            DoubleVote(proof) => {
                proof.verify_excluding_address_and_network(validators, validator.slots.clone())
            }
        }
    }

    /// Check if an equivocation proof is valid at a given block height, given the protocol
    /// `version` of the reporting block. From `upgrades::v2::EQUIVOCATION_REPORTING_WINDOW` onward
    /// proofs are valid only until the end of the equivocation reporting window (bounded by the
    /// transaction validity window) so a proof can never be re-included after it has aged out of the
    /// validity-store dedup; before that version the legacy one-epoch window applies.
    pub fn is_valid_at(&self, block_number: u32, version: u16) -> bool {
        // From the v2 fork onward the equivocation reporting window is bounded by the transaction
        // validity window; before that it was a full epoch. Gating on the reporting block's version
        // makes the consensus change activate atomically at the upgrade.
        let last_reportable_block = if version >= upgrades::v2::EQUIVOCATION_REPORTING_WINDOW {
            Policy::last_block_of_equivocation_reporting_window(self.block_number())
        } else {
            Policy::last_block_of_collateral_lockup(self.block_number())
        };
        block_number <= last_reportable_block
            && Policy::batch_at(block_number) >= Policy::batch_at(self.block_number())
    }

    /// Returns the key by which equivocation proofs are supposed to be sorted.
    pub fn sort_key(&self) -> Blake2bHash {
        self.hash()
    }
}

impl From<ForkProof> for EquivocationProof {
    fn from(proof: ForkProof) -> EquivocationProof {
        EquivocationProof::Fork(proof)
    }
}

impl From<DoubleProposalProof> for EquivocationProof {
    fn from(proof: DoubleProposalProof) -> EquivocationProof {
        EquivocationProof::DoubleProposal(proof)
    }
}

impl From<DoubleVoteProof> for EquivocationProof {
    fn from(proof: DoubleVoteProof) -> EquivocationProof {
        EquivocationProof::DoubleVote(proof)
    }
}

impl std::hash::Hash for EquivocationProof {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.locator(), state)
    }
}

impl SerializeContent for EquivocationProof {
    fn serialize_content<W: io::Write, H: HashOutput>(&self, writer: &mut W) -> io::Result<()> {
        self.locator().serialize_content::<_, H>(writer)
    }
}

/// Struct representing a fork proof. A fork proof proves that a given validator created or
/// continued a fork. For this it is enough to provide two different headers, with the same block
/// number, signed by the same validator.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, SerializedMaxSize)]
pub struct ForkProof {
    /// Address of the offending validator.
    validator_address: Address,
    /// Header number 1.
    header1: MicroHeader,
    /// Header number 2.
    header2: MicroHeader,
    /// Justification for header number 1.
    justification1: SchnorrSignature,
    /// Justification for header number 2.
    justification2: SchnorrSignature,
}

impl ForkProof {
    pub fn new(
        validator_address: Address,
        mut header1: MicroHeader,
        mut justification1: SchnorrSignature,
        mut header2: MicroHeader,
        mut justification2: SchnorrSignature,
    ) -> ForkProof {
        let hash1: Blake2bHash = header1.hash();
        let hash2: Blake2bHash = header2.hash();
        if hash1 > hash2 {
            mem::swap(&mut header1, &mut header2);
            mem::swap(&mut justification1, &mut justification2);
        }
        ForkProof {
            validator_address,
            header1,
            header2,
            justification1,
            justification2,
        }
    }

    /// Locator of this proof.
    ///
    /// It is used to check that only one fork proof can be included for a
    /// given block height.
    pub fn locator(&self) -> ForkLocator {
        ForkLocator {
            validator_address: self.validator_address().clone(),
            block_number: self.block_number(),
        }
    }

    /// Network ID this equivocation happened on.
    pub fn network(&self) -> NetworkId {
        self.header1.network
    }
    /// Address of the offending validator.
    pub fn validator_address(&self) -> &Address {
        &self.validator_address
    }
    /// Block number at which the offense occurred.
    pub fn block_number(&self) -> u32 {
        self.header1.block_number
    }
    /// Header number 1.
    pub fn header1(&self) -> &MicroHeader {
        &self.header1
    }
    /// Header number 2.
    pub fn header2(&self) -> &MicroHeader {
        &self.header2
    }
    /// Justification for header number 1.
    pub fn justification1(&self) -> &SchnorrSignature {
        &self.justification1
    }
    /// Justification for header number 2.
    pub fn justification2(&self) -> &SchnorrSignature {
        &self.justification2
    }
    /// Hash of header number 1.
    pub fn header1_hash(&self) -> Blake2bHash {
        self.header1.hash()
    }
    /// Hash of header number 2.
    pub fn header2_hash(&self) -> Blake2bHash {
        self.header2.hash()
    }

    /// Verify the validity of a fork proof.
    ///
    /// Does not verify the validator address.
    pub fn verify_excluding_address_and_network(
        &self,
        signing_key: &SchnorrPublicKey,
    ) -> Result<(), EquivocationProofError> {
        let hash1: Blake2bHash = self.header1.hash();
        let hash2: Blake2bHash = self.header2.hash();

        // Check that the headers are not equal and in the right order:
        match hash1.cmp(&hash2) {
            Ordering::Less => {}
            Ordering::Equal => return Err(EquivocationProofError::SameHeader),
            Ordering::Greater => return Err(EquivocationProofError::WrongOrder),
        }

        // Check that the headers have equal network IDs.
        if self.header1.network != self.header2.network {
            return Err(EquivocationProofError::NetworkMismatch);
        }

        // Check that the justifications are valid.
        if !signing_key.verify(&self.justification1, hash1.as_slice())
            || !signing_key.verify(&self.justification2, hash2.as_slice())
        {
            return Err(EquivocationProofError::InvalidJustification);
        }

        // Check that the headers have equal block numbers and seeds.
        if self.header1.block_number != self.header2.block_number
            || self
                .header1
                .seed
                .try_entropy()
                .zip(self.header2.seed.try_entropy())
                .is_none_or(|(entropy1, entropy2)| entropy1 != entropy2)
        {
            return Err(EquivocationProofError::SlotMismatch);
        }

        Ok(())
    }
}

impl std::hash::Hash for ForkProof {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.locator(), state)
    }
}

impl SerializeContent for ForkProof {
    fn serialize_content<W: io::Write, H: HashOutput>(&self, writer: &mut W) -> io::Result<()> {
        self.locator().serialize_content::<_, H>(writer)
    }
}

/// Possible equivocation proof validation errors.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum EquivocationProofError {
    #[error("Mismatch between network IDs")]
    NetworkMismatch,
    #[error("Slot mismatch")]
    SlotMismatch,
    #[error("No overlap between signer sets")]
    NoOverlap,
    #[error("Invalid justification")]
    InvalidJustification,
    #[error("Invalid validator address")]
    InvalidValidatorAddress,
    #[error("Same header")]
    SameHeader,
    #[error("Wrong order")]
    WrongOrder,
}

/// Struct representing a double proposal proof. A double proposal proof proves that a given
/// validator created two macro block proposals at the same height, in the same round.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, SerializedMaxSize)]
pub struct DoubleProposalProof {
    /// Address of the offending validator.
    validator_address: Address,
    /// Header number 1.
    proposal1: TendermintProposal<MacroHeader>,
    /// Header number 2.
    proposal2: TendermintProposal<MacroHeader>,
    /// Justification for header number 1.
    justification1: SchnorrSignature,
    /// Justification for header number 2.
    justification2: SchnorrSignature,
}

impl DoubleProposalProof {
    pub fn new(
        validator_address: Address,
        mut proposal1: TendermintProposal<MacroHeader>,
        mut justification1: SchnorrSignature,
        mut proposal2: TendermintProposal<MacroHeader>,
        mut justification2: SchnorrSignature,
    ) -> DoubleProposalProof {
        let hash1: Blake2sHash = proposal1.hash();
        let hash2: Blake2sHash = proposal2.hash();
        if hash1 > hash2 {
            mem::swap(&mut proposal1, &mut proposal2);
            mem::swap(&mut justification1, &mut justification2);
        }
        DoubleProposalProof {
            validator_address,
            proposal1,
            proposal2,
            justification1,
            justification2,
        }
    }

    /// Locator of this proof.
    ///
    /// It is used to check that only one double proposal proof can be included
    /// for a given block height and round.
    pub fn locator(&self) -> DoubleProposalLocator {
        DoubleProposalLocator {
            validator_address: self.validator_address().clone(),
            block_number: self.block_number(),
            round: self.round(),
        }
    }

    /// Network ID this equivocation happened on.
    pub fn network(&self) -> NetworkId {
        self.proposal1.proposal.network
    }
    /// Address of the offending validator.
    pub fn validator_address(&self) -> &Address {
        &self.validator_address
    }
    /// Block number at which the offense occurred.
    pub fn block_number(&self) -> u32 {
        self.proposal1.proposal.block_number
    }
    /// Round of the proposals.
    pub fn round(&self) -> u32 {
        self.proposal1.round
    }
    /// Proposal number 1.
    pub fn proposal1(&self) -> &TendermintProposal<MacroHeader> {
        &self.proposal1
    }
    /// Proposal number 2.
    pub fn proposal2(&self) -> &TendermintProposal<MacroHeader> {
        &self.proposal2
    }
    /// Justification for proposal number 1.
    pub fn justification1(&self) -> &SchnorrSignature {
        &self.justification1
    }
    /// Justification for proposal number 2.
    pub fn justification2(&self) -> &SchnorrSignature {
        &self.justification2
    }
    /// Hash of header number 1.
    pub fn header1_hash(&self) -> Blake2bHash {
        self.proposal1.proposal.hash()
    }
    /// Hash of header number 2.
    pub fn header2_hash(&self) -> Blake2bHash {
        self.proposal2.proposal.hash()
    }

    /// Verify the validity of a double proposal proof.
    pub fn verify_excluding_address_and_network(
        &self,
        signing_key: &SchnorrPublicKey,
    ) -> Result<(), EquivocationProofError> {
        let hash1: Blake2sHash = self.proposal1.hash();
        let hash2: Blake2sHash = self.proposal2.hash();

        // Check that the headers are not equal and in the right order:
        match hash1.cmp(&hash2) {
            Ordering::Less => {}
            Ordering::Equal => return Err(EquivocationProofError::SameHeader),
            Ordering::Greater => return Err(EquivocationProofError::WrongOrder),
        }

        // Check that the headers have equal network IDs.
        if self.proposal1.proposal.network != self.proposal2.proposal.network {
            return Err(EquivocationProofError::NetworkMismatch);
        }

        if self.proposal1.proposal.block_number != self.proposal2.proposal.block_number
            || self.proposal1.round != self.proposal2.round
        {
            return Err(EquivocationProofError::SlotMismatch);
        }

        // Check that the justifications are valid.
        if !signing_key.verify(&self.justification1, hash1.as_slice())
            || !signing_key.verify(&self.justification2, hash2.as_slice())
        {
            return Err(EquivocationProofError::InvalidJustification);
        }

        Ok(())
    }
}

impl std::hash::Hash for DoubleProposalProof {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.locator(), state)
    }
}

impl SerializeContent for DoubleProposalProof {
    fn serialize_content<W: io::Write, H: HashOutput>(&self, writer: &mut W) -> io::Result<()> {
        self.locator().serialize_content::<_, H>(writer)
    }
}

/// Struct representing a double vote proof. A double vote proof proves that a given
/// validator voted twice at same height, in the same round.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, SerializedMaxSize)]
pub struct DoubleVoteProof {
    /// Address of the offending validator.
    validator_address: Address,
    /// Round and block height information.
    tendermint_id: TendermintIdentifier,
    /// Hash of proposal number 1.
    proposal_hash1: Option<Blake2sHash>,
    /// Hash of proposal number 2.
    proposal_hash2: Option<Blake2sHash>,
    /// Aggregate signature for proposal 1. Kept compressed so that deserializing
    /// a proof stays cheap, it is only decompressed during verification.
    signature1: LazyAggregateSignature,
    /// Aggregate signature for proposal 2. See `signature1`.
    signature2: LazyAggregateSignature,
    /// Signers for proposal 1.
    #[serialize_size(bitset_max_elem = Policy::SLOTS as usize)]
    signers1: BitSet,
    /// Signers for proposal 2.
    #[serialize_size(bitset_max_elem = Policy::SLOTS as usize)]
    signers2: BitSet,
}

impl DoubleVoteProof {
    pub fn new(
        tendermint_id: TendermintIdentifier,
        validator_address: Address,
        mut proposal_hash1: Option<Blake2sHash>,
        mut signature1: AggregateSignature,
        mut signers1: BitSet,
        mut proposal_hash2: Option<Blake2sHash>,
        mut signature2: AggregateSignature,
        mut signers2: BitSet,
    ) -> DoubleVoteProof {
        if proposal_hash1 > proposal_hash2 {
            mem::swap(&mut proposal_hash1, &mut proposal_hash2);
            mem::swap(&mut signature1, &mut signature2);
            mem::swap(&mut signers1, &mut signers2);
        }
        DoubleVoteProof {
            tendermint_id,
            validator_address,
            proposal_hash1,
            proposal_hash2,
            signature1: signature1.into(),
            signature2: signature2.into(),
            signers1,
            signers2,
        }
    }

    /// Locator of this proof.
    ///
    /// It is used to check that only one double vote proof can be included for
    /// a given block height and round.
    pub fn locator(&self) -> DoubleVoteLocator {
        DoubleVoteLocator {
            validator_address: self.validator_address().clone(),
            block_number: self.block_number(),
            round: self.round(),
            step: self.step(),
        }
    }

    /// Network ID this equivocation happened on.
    pub fn network(&self) -> NetworkId {
        self.tendermint_id.network
    }
    /// Address of the offending validator.
    pub fn validator_address(&self) -> &Address {
        &self.validator_address
    }
    /// Block number at which the offense occurred.
    pub fn block_number(&self) -> u32 {
        self.tendermint_id.block_number
    }
    /// Round number in which the offense occurred.
    pub fn round(&self) -> u32 {
        self.tendermint_id.round_number
    }
    /// Tendermint step in which the offense occurred.
    pub fn step(&self) -> TendermintStep {
        self.tendermint_id.step
    }
    /// Hash of proposal number 1.
    pub fn proposal_hash1(&self) -> Option<&Blake2sHash> {
        self.proposal_hash1.as_ref()
    }
    /// Hash of proposal number 2.
    pub fn proposal_hash2(&self) -> Option<&Blake2sHash> {
        self.proposal_hash2.as_ref()
    }
    /// Aggregate signature and signers for proposal 1.
    pub fn multisig1(&self) -> MultiSignature {
        MultiSignature {
            signature: self.signature1.clone(),
            signers: self.signers1.clone(),
        }
    }
    /// Aggregate signature and signers for proposal 2.
    pub fn multisig2(&self) -> MultiSignature {
        MultiSignature {
            signature: self.signature2.clone(),
            signers: self.signers2.clone(),
        }
    }

    /// Verify the validity of a double vote proof.
    ///
    /// The parameter `validators` must be the historic validators of that
    /// macro block production.
    pub fn verify_excluding_address_and_network(
        &self,
        validators: &Validators,
        validator_slots: Range<u16>,
    ) -> Result<(), EquivocationProofError> {
        let checked_signers1 = checked_signer_slots(&self.signers1)
            .ok_or(EquivocationProofError::InvalidJustification)?;
        let checked_signers2 = checked_signer_slots(&self.signers2)
            .ok_or(EquivocationProofError::InvalidJustification)?;

        // Check that the proposals are not equal and in the right order:
        match self.proposal_hash1.cmp(&self.proposal_hash2) {
            Ordering::Less => {}
            Ordering::Equal => return Err(EquivocationProofError::SameHeader),
            Ordering::Greater => return Err(EquivocationProofError::WrongOrder),
        }

        // Check that at least one of the validator's slots is actually contained in both signer sets.
        #[allow(clippy::redundant_clone)]
        if !validator_slots
            .clone()
            .any(|s| checked_signers1.contains(&s) && checked_signers2.contains(&s))
        {
            return Err(EquivocationProofError::NoOverlap);
        }

        // Only decompress the signatures once the cheap checks have passed.
        let signature1 = uncompress_signature(&self.signature1)?;
        let signature2 = uncompress_signature(&self.signature2)?;

        let verify =
            |proposal_hash, signers: &[u16], signature| -> Result<(), EquivocationProofError> {
                // Calculate the message that was actually signed by the validators.
                let message = TendermintVote {
                    proposal_hash,
                    id: self.tendermint_id.clone(),
                };
                // Verify the signatures.
                let mut agg_pk = AggregatePublicKey::new();
                for slot in signers {
                    if let Some(pk) = validators
                        .get_validator_by_slot_number(*slot)
                        .voting_key
                        .uncompress()
                    {
                        agg_pk.aggregate(pk);
                    } else {
                        return Err(EquivocationProofError::InvalidJustification);
                    }
                }
                if !agg_pk.verify(&message, signature) {
                    return Err(EquivocationProofError::InvalidJustification);
                }
                Ok(())
            };

        verify(self.proposal_hash1.clone(), &checked_signers1, signature1)?;
        verify(self.proposal_hash2.clone(), &checked_signers2, signature2)?;
        Ok(())
    }
}

impl std::hash::Hash for DoubleVoteProof {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.locator(), state)
    }
}

impl SerializeContent for DoubleVoteProof {
    fn serialize_content<W: io::Write, H: HashOutput>(&self, writer: &mut W) -> io::Result<()> {
        self.locator().serialize_content::<_, H>(writer)
    }
}

#[cfg(test)]
mod test {
    use nimiq_bls::{AggregateSignature, SecretKey};
    use nimiq_collections::BitSet;
    use nimiq_hash::{Blake2bHash, Blake2sHash, Hash, HashOutput};
    use nimiq_keys::{Address, KeyPair, PrivateKey};
    use nimiq_primitives::{
        networks::NetworkId, policy::Policy, slots_allocation::Validators, TendermintIdentifier,
        TendermintProposal, TendermintStep, TendermintVote,
    };
    use nimiq_serde::{Deserialize, Serialize, SerializedMaxSize};
    use nimiq_test_log::test;
    use nimiq_test_utils::bls::signature_not_on_curve;
    use nimiq_vrf::VrfSeed;

    use crate::{
        DoubleProposalProof, DoubleVoteProof, EquivocationProof, ForkProof, MacroHeader,
        MicroHeader,
    };

    #[test]
    fn fork_proof_sort_key() {
        let key = KeyPair::from(
            PrivateKey::from_bytes(
                &hex::decode("8a535c4be49186007503231c8569f873eb512eae308d9be7e7de20af1ddc1663")
                    .unwrap(),
            )
            .unwrap(),
        );

        let header1 = MicroHeader {
            network: NetworkId::UnitAlbatross,
            version: Policy::max_supported_version(),
            block_number: Policy::genesis_block_number(),
            timestamp: 0,
            parent_hash: Blake2bHash::default(),
            seed: VrfSeed::default(),
            extra_data: vec![],
            state_root: Blake2bHash::default(),
            body_root: Blake2sHash::default(),
            diff_root: Blake2bHash::default(),
            history_root: Blake2bHash::default(),
            ..Default::default()
        };
        let header2 = MicroHeader {
            network: NetworkId::UnitAlbatross,
            version: 1234,
            block_number: Policy::genesis_block_number(),
            timestamp: 1,
            parent_hash: "".hash(),
            seed: VrfSeed::default().sign_next(&key, Policy::genesis_block_number()),
            extra_data: vec![1],
            state_root: "".hash(),
            body_root: "".hash(),
            diff_root: "".hash(),
            history_root: "".hash(),
            ..Default::default()
        };
        let header3 = MicroHeader {
            network: NetworkId::UnitAlbatross,
            version: 4321,
            block_number: Policy::genesis_block_number(),
            timestamp: 2,
            parent_hash: "1".hash(),
            seed: VrfSeed::default()
                .sign_next(&key, Policy::genesis_block_number())
                .sign_next(&key, Policy::genesis_block_number()),
            extra_data: vec![2],
            state_root: "1".hash(),
            body_root: "1".hash(),
            diff_root: "1".hash(),
            history_root: "1".hash(),
            ..Default::default()
        };

        // Headers from a different block height.
        let mut header4 = header1.clone();
        header4.block_number += 1;
        let mut header5 = header2.clone();
        header5.block_number += 1;

        let justification1 = key.sign(header1.hash().as_bytes());
        let justification2 = key.sign(header2.hash().as_bytes());
        let justification3 = key.sign(header3.hash().as_bytes());
        let justification4 = key.sign(header4.hash().as_bytes());
        let justification5 = key.sign(header5.hash().as_bytes());

        let proof1: EquivocationProof = ForkProof::new(
            Address::burn_address(),
            header1.clone(),
            justification1.clone(),
            header2.clone(),
            justification2.clone(),
        )
        .into();
        let proof2: EquivocationProof = ForkProof::new(
            Address::burn_address(),
            header2.clone(),
            justification2.clone(),
            header3.clone(),
            justification3.clone(),
        )
        .into();
        let proof3: EquivocationProof = ForkProof::new(
            Address::burn_address(),
            header3.clone(),
            justification3.clone(),
            header1.clone(),
            justification1.clone(),
        )
        .into();
        // Different block height.
        let proof4: EquivocationProof = ForkProof::new(
            Address::burn_address(),
            header4.clone(),
            justification4.clone(),
            header5.clone(),
            justification5.clone(),
        )
        .into();

        assert_eq!(proof1.sort_key(), proof2.sort_key());
        assert_eq!(proof1.sort_key(), proof3.sort_key());
        assert_ne!(proof1.sort_key(), proof4.sort_key());
    }

    #[test]
    fn is_valid_at_is_version_gated() {
        let key = KeyPair::from(
            PrivateKey::from_bytes(
                &hex::decode("8a535c4be49186007503231c8569f873eb512eae308d9be7e7de20af1ddc1663")
                    .unwrap(),
            )
            .unwrap(),
        );

        let offense_block = Policy::genesis_block_number();
        let header1 = MicroHeader {
            network: NetworkId::UnitAlbatross,
            version: 1,
            block_number: offense_block,
            timestamp: 0,
            parent_hash: Blake2bHash::default(),
            seed: VrfSeed::default(),
            extra_data: vec![],
            state_root: Blake2bHash::default(),
            body_root: Blake2sHash::default(),
            diff_root: Blake2bHash::default(),
            history_root: Blake2bHash::default(),
            ..Default::default()
        };
        let mut header2 = header1.clone();
        header2.timestamp = 1;

        let justification1 = key.sign(header1.hash().as_bytes());
        let justification2 = key.sign(header2.hash().as_bytes());
        let proof: EquivocationProof = ForkProof::new(
            Address::burn_address(),
            header1,
            justification1,
            header2,
            justification2,
        )
        .into();
        assert_eq!(proof.block_number(), offense_block);

        // A block past the (short) equivocation window but still within the legacy one-epoch window.
        let block = Policy::last_block_of_equivocation_reporting_window(offense_block) + 1;
        assert!(block <= Policy::last_block_of_collateral_lockup(offense_block));

        // Legacy versions still accept it; from version 2 on it is rejected.
        assert!(proof.is_valid_at(block, 1));
        assert!(!proof.is_valid_at(block, 2));

        // At the equivocation window edge it remains valid under the new rules.
        let edge = Policy::last_block_of_equivocation_reporting_window(offense_block);
        assert!(proof.is_valid_at(edge, 2));
    }

    #[test]
    fn fork_proof_invalid_seed_returns_slot_mismatch() {
        let key = KeyPair::from(
            PrivateKey::from_bytes(
                &hex::decode("8a535c4be49186007503231c8569f873eb512eae308d9be7e7de20af1ddc1663")
                    .unwrap(),
            )
            .unwrap(),
        );

        let valid_seed = VrfSeed::default().sign_next(&key, Policy::genesis_block_number());
        let mut invalid_seed = None;

        for i in 0..32 {
            for byte in u8::MIN..=u8::MAX {
                let mut invalid_seed_bytes = valid_seed.serialize_to_vec();
                if invalid_seed_bytes[i] == byte {
                    continue;
                }
                invalid_seed_bytes[i] = byte;

                let candidate = VrfSeed::deserialize_all(&invalid_seed_bytes).unwrap();
                if candidate.try_entropy().is_none() {
                    invalid_seed = Some(candidate);
                    break;
                }
            }

            if invalid_seed.is_some() {
                break;
            }
        }

        let invalid_seed = invalid_seed.expect("could not construct invalid VRF seed");

        let header1 = MicroHeader {
            network: NetworkId::UnitAlbatross,
            version: Policy::max_supported_version(),
            block_number: Policy::genesis_block_number(),
            timestamp: 0,
            parent_hash: Blake2bHash::default(),
            seed: invalid_seed,
            extra_data: vec![],
            state_root: Blake2bHash::default(),
            body_root: Blake2sHash::default(),
            diff_root: Blake2bHash::default(),
            history_root: Blake2bHash::default(),
            ..Default::default()
        };
        let header2 = MicroHeader {
            network: NetworkId::UnitAlbatross,
            version: Policy::max_supported_version(),
            block_number: Policy::genesis_block_number(),
            timestamp: 1,
            parent_hash: "".hash(),
            seed: valid_seed,
            extra_data: vec![],
            state_root: "".hash(),
            body_root: Blake2sHash::default(),
            diff_root: "".hash(),
            history_root: "".hash(),
            ..Default::default()
        };

        let justification1 = key.sign(header1.hash().as_bytes());
        let justification2 = key.sign(header2.hash().as_bytes());
        let proof = ForkProof::new(
            Address::burn_address(),
            header1,
            justification1,
            header2,
            justification2,
        );

        assert_eq!(
            proof.verify_excluding_address_and_network(&key.public),
            Err(crate::EquivocationProofError::SlotMismatch)
        );
    }

    #[test]
    fn double_proposal_proof_sort_key() {
        let key = KeyPair::from(
            PrivateKey::from_bytes(
                &hex::decode("8a535c4be49186007503231c8569f873eb512eae308d9be7e7de20af1ddc1663")
                    .unwrap(),
            )
            .unwrap(),
        );

        let header1 = MacroHeader {
            network: NetworkId::UnitAlbatross,
            version: Policy::max_supported_version(),
            block_number: Policy::genesis_block_number(),
            round: 0,
            timestamp: 0,
            parent_hash: Blake2bHash::default(),
            parent_election_hash: Blake2bHash::default(),
            interlink: None,
            seed: VrfSeed::default(),
            extra_data: vec![],
            state_root: Blake2bHash::default(),
            body_root: Blake2sHash::default(),
            diff_root: Blake2bHash::default(),
            history_root: Blake2bHash::default(),
            validators: None,
            next_batch_initial_punished_set: BitSet::default(),
            ..Default::default()
        };
        let header2 = MacroHeader {
            network: NetworkId::UnitAlbatross,
            version: 1234,
            block_number: Policy::genesis_block_number(),
            round: 0,
            timestamp: 1,
            parent_hash: "".hash(),
            parent_election_hash: "".hash(),
            interlink: Some(vec![]),
            seed: VrfSeed::default().sign_next(&key, Policy::genesis_block_number()),
            extra_data: vec![1],
            state_root: "".hash(),
            body_root: "".hash(),
            diff_root: "".hash(),
            history_root: "".hash(),
            validators: None,
            next_batch_initial_punished_set: BitSet::default(),
            ..Default::default()
        };
        let header3 = MacroHeader {
            network: NetworkId::UnitAlbatross,
            version: 4321,
            block_number: Policy::genesis_block_number(),
            round: 0,
            timestamp: 2,
            parent_hash: "1".hash(),
            parent_election_hash: "1".hash(),
            interlink: Some(vec![Blake2bHash::default()]),
            seed: VrfSeed::default()
                .sign_next(&key, Policy::genesis_block_number())
                .sign_next(&key, Policy::genesis_block_number()),
            extra_data: vec![2],
            state_root: "1".hash(),
            body_root: "1".hash(),
            diff_root: "1".hash(),
            history_root: "1".hash(),
            validators: None,
            next_batch_initial_punished_set: BitSet::default(),
            ..Default::default()
        };

        // Headers from a different block height.
        let mut header4 = header1.clone();
        header4.block_number += 1;
        let mut header5 = header2.clone();
        header5.block_number += 1;

        // Headers from a different round.
        let mut header6 = header1.clone();
        header6.round += 1;
        let mut header7 = header2.clone();
        header7.round += 1;

        let headers = vec![
            Default::default(), // keep indices
            header1,
            header2,
            header3,
            header4,
            header5,
            header6,
            header7,
        ];

        let proposals: Vec<_> = headers
            .into_iter()
            .map(|header| TendermintProposal {
                round: header.round,
                proposal: header,
                valid_round: None,
            })
            .collect();

        let justifications: Vec<_> = proposals
            .iter()
            .map(|proposal| key.sign(proposal.hash().as_bytes()))
            .collect();

        let proof1: EquivocationProof = DoubleProposalProof::new(
            Address::burn_address(),
            proposals[1].clone(),
            justifications[1].clone(),
            proposals[2].clone(),
            justifications[2].clone(),
        )
        .into();
        let proof2: EquivocationProof = DoubleProposalProof::new(
            Address::burn_address(),
            proposals[2].clone(),
            justifications[2].clone(),
            proposals[3].clone(),
            justifications[3].clone(),
        )
        .into();
        let proof3: EquivocationProof = DoubleProposalProof::new(
            Address::burn_address(),
            proposals[3].clone(),
            justifications[3].clone(),
            proposals[1].clone(),
            justifications[1].clone(),
        )
        .into();
        // Different block height.
        let proof4: EquivocationProof = DoubleProposalProof::new(
            Address::burn_address(),
            proposals[4].clone(),
            justifications[4].clone(),
            proposals[5].clone(),
            justifications[5].clone(),
        )
        .into();
        // Different round.
        let proof5: EquivocationProof = DoubleProposalProof::new(
            Address::burn_address(),
            proposals[6].clone(),
            justifications[6].clone(),
            proposals[7].clone(),
            justifications[7].clone(),
        )
        .into();

        assert_eq!(proof1.sort_key(), proof2.sort_key());
        assert_eq!(proof1.sort_key(), proof3.sort_key());
        assert_ne!(proof1.sort_key(), proof4.sort_key());
        assert_ne!(proof1.sort_key(), proof5.sort_key());
        assert_ne!(proof4.sort_key(), proof5.sort_key());
    }

    #[test]
    fn double_vote_proof_sort_key() {
        let key = bls_key();

        let signers: BitSet = [0].into_iter().collect();

        let proposal1 = None;
        let proposal2 = Some(Blake2sHash::default());
        let proposal3 = Some("".hash());

        let id = TendermintIdentifier {
            network: NetworkId::UnitAlbatross,
            block_number: 1,
            round_number: 2,
            step: TendermintStep::PreVote,
        };

        let other_id1 = TendermintIdentifier {
            network: NetworkId::UnitAlbatross,
            block_number: 2,
            round_number: 2,
            step: TendermintStep::PreVote,
        };

        let other_id2 = TendermintIdentifier {
            network: NetworkId::UnitAlbatross,
            block_number: 1,
            round_number: 3,
            step: TendermintStep::PreVote,
        };

        let other_id3 = TendermintIdentifier {
            network: NetworkId::UnitAlbatross,
            block_number: 1,
            round_number: 2,
            step: TendermintStep::PreCommit,
        };

        let other_id4 = TendermintIdentifier {
            network: NetworkId::UnitAlbatross,
            block_number: 1,
            round_number: 2,
            step: TendermintStep::Propose,
        };

        let signature1 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal1.clone(),
            id: id.clone(),
        })]);
        let signature2 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal2.clone(),
            id: id.clone(),
        })]);
        let signature3 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal3.clone(),
            id: id.clone(),
        })]);
        let signature4 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal1.clone(),
            id: other_id1.clone(),
        })]);
        let signature5 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal2.clone(),
            id: other_id1.clone(),
        })]);
        let signature6 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal1.clone(),
            id: other_id2.clone(),
        })]);
        let signature7 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal2.clone(),
            id: other_id2.clone(),
        })]);
        let signature8 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal1.clone(),
            id: other_id3.clone(),
        })]);
        let signature9 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal2.clone(),
            id: other_id3.clone(),
        })]);
        let signature10 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal1.clone(),
            id: other_id4.clone(),
        })]);
        let signature11 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: proposal2.clone(),
            id: other_id4.clone(),
        })]);

        let proof1: EquivocationProof = DoubleVoteProof::new(
            id.clone(),
            Address::burn_address(),
            proposal1.clone(),
            signature1,
            signers.clone(),
            proposal2.clone(),
            signature2,
            signers.clone(),
        )
        .into();
        let proof2: EquivocationProof = DoubleVoteProof::new(
            id.clone(),
            Address::burn_address(),
            proposal2.clone(),
            signature2,
            signers.clone(),
            proposal3.clone(),
            signature3,
            signers.clone(),
        )
        .into();
        let proof3: EquivocationProof = DoubleVoteProof::new(
            id.clone(),
            Address::burn_address(),
            proposal3.clone(),
            signature3,
            signers.clone(),
            proposal1.clone(),
            signature1,
            signers.clone(),
        )
        .into();
        // Different block height.
        let proof4: EquivocationProof = DoubleVoteProof::new(
            other_id1,
            Address::burn_address(),
            proposal1.clone(),
            signature4,
            signers.clone(),
            proposal2.clone(),
            signature5,
            signers.clone(),
        )
        .into();
        // Different round.
        let proof5: EquivocationProof = DoubleVoteProof::new(
            other_id2,
            Address::burn_address(),
            proposal1.clone(),
            signature6,
            signers.clone(),
            proposal2.clone(),
            signature7,
            signers.clone(),
        )
        .into();
        // Different step, 1.
        let proof6: EquivocationProof = DoubleVoteProof::new(
            other_id3,
            Address::burn_address(),
            proposal1.clone(),
            signature8,
            signers.clone(),
            proposal2.clone(),
            signature9,
            signers.clone(),
        )
        .into();
        // Different step, 2.
        let proof7: EquivocationProof = DoubleVoteProof::new(
            other_id4,
            Address::burn_address(),
            proposal1.clone(),
            signature10,
            signers.clone(),
            proposal2.clone(),
            signature11,
            signers.clone(),
        )
        .into();

        assert_eq!(proof1.sort_key(), proof2.sort_key());
        assert_eq!(proof1.sort_key(), proof3.sort_key());
        assert_ne!(proof1.sort_key(), proof4.sort_key());
        assert_ne!(proof1.sort_key(), proof5.sort_key());
        assert_ne!(proof1.sort_key(), proof6.sort_key());
        assert_ne!(proof1.sort_key(), proof7.sort_key());

        let mut different = vec![proof4, proof5, proof6, proof7];
        let num_different = different.len();
        different.sort_by_key(|p1| p1.sort_key());
        different.dedup_by(|p1, p2| p1.sort_key() == p2.sort_key());
        assert_eq!(different.len(), num_different);
    }

    fn bls_key() -> SecretKey {
        SecretKey::deserialize_from_vec(&hex::decode("f82ec9bb46d94c6bd6272d55e08fa5bfb911257136d205d7ee41c4f8fd839cf7a38e156c23d03c10597a4faa52a28a638756cdd83355db3eaafe37c5a94cc5c062f6de73890a6387175e579ef0083e3fe516dc61c2fab73e2183ea58a0b700").unwrap()).unwrap()
    }

    fn double_vote_proof() -> DoubleVoteProof {
        let key = bls_key();
        let id = TendermintIdentifier {
            network: NetworkId::UnitAlbatross,
            block_number: 1,
            round_number: 2,
            step: TendermintStep::PreVote,
        };
        let signature1 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: None,
            id: id.clone(),
        })]);
        let signature2 = AggregateSignature::from_signatures(&[key.sign(&TendermintVote {
            proposal_hash: Some(Blake2sHash::default()),
            id: id.clone(),
        })]);
        let signers: BitSet = [0, 5].into_iter().collect();
        DoubleVoteProof::new(
            id,
            Address::burn_address(),
            None,
            signature1,
            signers.clone(),
            Some(Blake2sHash::default()),
            signature2,
            signers,
        )
    }

    /// Storing the signatures compressed must not change the wire format.
    #[test]
    fn double_vote_proof_serialization_is_unchanged() {
        // Captured before `DoubleVoteProof` stored its signatures compressed.
        const EXPECTED: &str = "020000000000000000000000000000000000000000070102030001000000000000000000000000000000000000000000000000000000000000000093e47df00fcb827d884447a156cb8322849852549be03f6fd8c280fc514e7e32607c1a14e4794219896b65cef2048d87db5c172a18596f6df839e3d075b1d0bb99dd1f7ea339c95ca2b381025c90c09d590f8aa966764dec16d0f15c37bc00485ae09ef67a10aa590e3cc75cf512086e7accf7d76d88010ae7139b4d9c9c479875556e6a77687ee7ce268e2798fa260481ab54944b036d80fb54991a3f6004ff6c7b5a64afe4934ede372f514589d49c593fb73e70cee368a0e36e8e918101210121";

        let proof: EquivocationProof = double_vote_proof().into();
        let bytes = proof.serialize_to_vec();
        assert_eq!(hex::encode(&bytes), EXPECTED);
        assert_eq!(DoubleVoteProof::MAX_SIZE, 448);

        let decoded = EquivocationProof::deserialize_from_vec(&bytes).unwrap();
        assert_eq!(decoded, proof);
        assert_eq!(decoded.serialize_to_vec(), bytes);
    }

    /// Deserializing a double vote proof must not decompress its signatures.
    /// An invalid signature is only detected when the proof is verified.
    #[test]
    fn double_vote_proof_signatures_are_decompressed_lazily() {
        let mut proof = double_vote_proof();
        proof.signature1 = signature_not_on_curve().into();

        let decoded = DoubleVoteProof::deserialize_from_vec(&proof.serialize_to_vec()).unwrap();
        assert!(!decoded.signature1.has_uncompressed());

        assert_eq!(
            decoded.verify_excluding_address_and_network(&Validators::new(vec![]), 0..1),
            Err(crate::EquivocationProofError::InvalidJustification),
        );
    }
}
