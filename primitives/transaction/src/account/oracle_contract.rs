use nimiq_keys::Address;
use nimiq_primitives::{
    account::AccountType,
    coin::Coin,
    policy::{upgrades, Policy},
};
use nimiq_serde::{Deserialize, DeserializeError, Serialize};

use crate::{
    account::{
        htlc_contract::{AnyHash, HashType},
        AccountTransactionVerification,
    },
    SignatureProof, Transaction, TransactionError, TransactionFlags,
};

/// The verifier trait for an oracle contract. This only uses data available in the transaction.
pub struct OracleContractVerifier {}

impl AccountTransactionVerification for OracleContractVerifier {
    fn verify_incoming_transaction(
        transaction: &Transaction,
        protocol_version: u16,
    ) -> Result<(), TransactionError> {
        assert_eq!(transaction.recipient_type, AccountType::Oracle);

        // Oracle contracts only activate with the v3 fork.
        if protocol_version < upgrades::v3::BRIDGE_ORACLE_CONTRACTS {
            warn!(
                "Oracle contracts are not enabled in this protocol version. The offending transaction is the following:\n{:?}",
                transaction
            );
            return Err(TransactionError::InvalidForRecipient);
        }

        if transaction
            .flags
            .contains(TransactionFlags::CONTRACT_CREATION)
        {
            // Contract creation transaction. A signaling one would have value 0 and make an empty
            // oracle, which can't be stored.
            if transaction.flags.contains(TransactionFlags::SIGNALING) {
                warn!(
                    "Signaling not allowed on creation for the following transaction:\n{:?}",
                    transaction
                );
                return Err(TransactionError::InvalidForRecipient);
            }
            if transaction.recipient != transaction.contract_creation_address() {
                warn!(
                    "Recipient address must match contract creation address for the following transaction:\n{:?}",
                    transaction
                );
                return Err(TransactionError::InvalidForRecipient);
            }

            let data = CreationTransactionData::parse(transaction)?;
            data.verify()?;

            if transaction.value < data.deposit() {
                warn!(
                    "Oracle deposit below {} Luna per slot. The offending transaction is the following:\n{:?}",
                    Policy::ORACLE_SLOT_DEPOSIT,
                    transaction
                );
                return Err(TransactionError::InvalidValue);
            }
        } else if transaction.flags.contains(TransactionFlags::SIGNALING) {
            // Signaling transaction for updates or owner changes
            let data = IncomingOracleTransactionData::parse(transaction)?;
            data.verify(transaction)?;
        } else {
            warn!(
                "Only contract creation or signaling transactions are allowed for the following transaction:\n{:?}",
                transaction
            );
            return Err(TransactionError::InvalidForRecipient);
        }

        Ok(())
    }

    fn verify_outgoing_transaction(
        transaction: &Transaction,
        protocol_version: u16,
    ) -> Result<(), TransactionError> {
        assert_eq!(transaction.sender_type, AccountType::Oracle);

        // Oracle contracts only activate with the v3 fork.
        if protocol_version < upgrades::v3::BRIDGE_ORACLE_CONTRACTS {
            warn!(
                "Oracle contracts are not enabled in this protocol version. The offending transaction is the following:\n{:?}",
                transaction
            );
            return Err(TransactionError::InvalidForSender);
        }

        if !transaction.sender_data.is_empty() {
            warn!(
                "The following transaction can't have sender data:\n{:?}",
                transaction
            );
            return Err(TransactionError::Overflow);
        }

        // Verify signature.
        let signature_proof = SignatureProof::deserialize_all(&transaction.proof)?;

        if !signature_proof.verify(&transaction.serialize_content()) {
            warn!("Invalid signature for this transaction:\n{:?}", transaction);
            return Err(TransactionError::InvalidProof);
        }

        Ok(())
    }
}

/// Data used to create oracle contracts.
///
/// Used in [`Transaction::recipient_data`].
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CreationTransactionData {
    /// The owner of the contract, the only address that can interact with it.
    pub owner: Address,
    /// The number of slots of the ring buffer, from 1 to `Policy::ORACLE_MAX_HASH_COUNT`. The
    /// creation must deposit `hash_count` times `Policy::ORACLE_SLOT_DEPOSIT`.
    pub hash_count: u16,
    /// The hash algorithm of every value the contract stores. It is fixed at creation so that
    /// a contract relying on the oracle, such as a bridge, can check it before the first update.
    pub hash_algorithm: HashType,
}

impl CreationTransactionData {
    pub fn parse_data(data: &[u8]) -> Result<Self, TransactionError> {
        Ok(Self::deserialize_all(data)?)
    }

    pub fn parse(transaction: &Transaction) -> Result<Self, TransactionError> {
        Self::parse_data(&transaction.recipient_data)
    }

    /// The deposit the creation must make, at least.
    pub fn deposit(&self) -> Coin {
        Coin::from_u64_unchecked(u64::from(self.hash_count) * Policy::ORACLE_SLOT_DEPOSIT)
    }

    pub fn verify(&self) -> Result<(), TransactionError> {
        if self.hash_count == 0 {
            warn!("Invalid creation data: hash_count may not be zero");
            return Err(TransactionError::InvalidData);
        }
        if self.hash_count > Policy::ORACLE_MAX_HASH_COUNT {
            warn!(
                "Invalid creation data: hash_count {} is above the maximum of {}",
                self.hash_count,
                Policy::ORACLE_MAX_HASH_COUNT
            );
            return Err(TransactionError::InvalidData);
        }
        Ok(())
    }
}

/// Data used for incoming transactions to oracle contracts (updates and owner changes).
///
/// Used in [`Transaction::recipient_data`] for signaling transactions.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[repr(u8)]
pub enum IncomingOracleTransactionData {
    /// Update operation to store hashes
    Update {
        /// The hashes to store. The number of hashes must not exceed the contract's hash_count.
        hashes: Vec<AnyHash>,
        /// Signature proof signed by the owner
        proof: SignatureProof,
    },
    /// Change the owner of the contract
    ChangeOwner {
        /// The new owner address
        new_owner: Address,
        /// Signature proof signed by the current owner
        proof: SignatureProof,
    },
}

impl IncomingOracleTransactionData {
    pub fn parse(transaction: &Transaction) -> Result<Self, TransactionError> {
        Ok(Self::deserialize_all(&transaction.recipient_data)?)
    }

    pub fn set_signature(&mut self, signature_proof: SignatureProof) {
        match self {
            IncomingOracleTransactionData::Update { proof, .. }
            | IncomingOracleTransactionData::ChangeOwner { proof, .. } => {
                *proof = signature_proof;
            }
        }
    }

    pub fn set_signature_on_data(
        data: &[u8],
        signature_proof: SignatureProof,
    ) -> Result<Vec<u8>, DeserializeError> {
        let mut data = IncomingOracleTransactionData::deserialize_from_vec(data)?;
        data.set_signature(signature_proof);
        Ok(data.serialize_to_vec())
    }

    pub fn verify(&self, transaction: &Transaction) -> Result<(), TransactionError> {
        // The owner's signature is checked over a re-serialization of the data, while the chain
        // refuses a transaction it has already included by the hash of the bytes as sent. Only
        // the canonical encoding is valid, so that an owner-signed update or owner change has one
        // hash: re-encoded, an applied one would pass as a transaction the chain has not seen.
        if self.serialize_to_vec() != transaction.recipient_data {
            warn!(
                "Oracle data is not canonically encoded. The offending transaction is the following:\n{:?}",
                transaction
            );
            return Err(TransactionError::InvalidData);
        }

        match self {
            IncomingOracleTransactionData::Update { proof, .. } => {
                // Verify signature by creating a transaction without the signature first
                verify_transaction_signature(transaction, proof)?;
            }
            IncomingOracleTransactionData::ChangeOwner { proof, .. } => {
                // Verify signature by creating a transaction without the signature first
                verify_transaction_signature(transaction, proof)?;
            }
        }
        Ok(())
    }
}

fn verify_transaction_signature(
    transaction: &Transaction,
    sig_proof: &SignatureProof,
) -> Result<(), TransactionError> {
    // If we are verifying the signature on an incoming transaction, then we need to reset the
    // signature field first.
    let tx = {
        let mut tx_without_sig = transaction.clone();

        tx_without_sig.recipient_data = IncomingOracleTransactionData::set_signature_on_data(
            &tx_without_sig.recipient_data,
            SignatureProof::default(),
        )
        .map_err(|_| TransactionError::InvalidData)?;

        tx_without_sig.serialize_content()
    };

    if !sig_proof.verify(&tx) {
        warn!(
            "Invalid proof. The offending transaction is the following:\n{:?}",
            transaction
        );
        return Err(TransactionError::InvalidProof);
    }

    Ok(())
}
