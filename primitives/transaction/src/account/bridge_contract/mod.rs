// Bridge contract module
//
// This module contains all bridge contract functionality for cross-chain asset transfers.
// The main implementation is in bridge_contract.rs, with transaction data structures in structs.rs

use nimiq_primitives::{account::AccountType, policy::upgrades};

use crate::{
    account::AccountTransactionVerification, Transaction, TransactionError, TransactionFlags,
};

// Module declarations
mod core;
pub mod decode_arithmetic;
mod program_check;
pub mod structs;

// Re-export everything from core, program_check and structs
pub use self::{core::*, program_check::*, structs::*};

/// The verifier trait for a bridge contract. This only uses data available in the transaction.
pub struct BridgeContractVerifier {}

impl AccountTransactionVerification for BridgeContractVerifier {
    fn verify_incoming_transaction(
        transaction: &Transaction,
        protocol_version: u16,
    ) -> Result<(), TransactionError> {
        assert_eq!(transaction.recipient_type, AccountType::Bridge);

        // Bridge contracts only activate with the v3 fork.
        if protocol_version < upgrades::v3::BRIDGE_ORACLE_CONTRACTS {
            warn!(
                ?transaction,
                "Bridge contracts are not enabled in this protocol version",
            );
            return Err(TransactionError::InvalidForRecipient);
        }

        // Nothing signals a bridge. A signaling creation would have value 0 and make an empty
        // bridge.
        if transaction.flags.contains(TransactionFlags::SIGNALING) {
            warn!(?transaction, "Signaling transactions are not allowed");
            return Err(TransactionError::InvalidForRecipient);
        }

        if transaction
            .flags
            .contains(TransactionFlags::CONTRACT_CREATION)
        {
            // Contract creation transaction
            if transaction.recipient != transaction.contract_creation_address() {
                warn!(
                    ?transaction,
                    "Recipient address must match contract creation address",
                );
                return Err(TransactionError::InvalidForRecipient);
            }

            let data = CreationTransactionData::parse(transaction)?;
            data.verify()?;
        } else {
            // Regular incoming transaction (user locking funds)
            // No special validation needed - standard transaction rules apply
        }

        Ok(())
    }

    fn verify_outgoing_transaction(
        transaction: &Transaction,
        protocol_version: u16,
    ) -> Result<(), TransactionError> {
        assert_eq!(transaction.sender_type, AccountType::Bridge);

        // Bridge contracts only activate with the v3 fork.
        if protocol_version < upgrades::v3::BRIDGE_ORACLE_CONTRACTS {
            warn!(
                ?transaction,
                "Bridge contracts are not enabled in this protocol version",
            );
            return Err(TransactionError::InvalidForSender);
        }

        // Parse and verify the outgoing data from sender_data
        let data = OutgoingBridgeTransactionData::parse(transaction)?;

        // The target signs its release inside `sender_data`. The transaction's own `proof` is
        // left out of the hash and signed by nobody, so whoever relays a release could fill it and
        // keep the hash, and every history node would store those bytes. It must be empty. This
        // comes first and logs only the length, so that no padding reaches a log.
        if !transaction.proof.is_empty() {
            warn!(
                proof_len = transaction.proof.len(),
                "A release is signed in its sender data, its proof must be empty",
            );
            return Err(TransactionError::InvalidProof);
        }

        // A release that fails makes its block invalid, and the mempool checks only the bridge's
        // side of a release, so nothing on the recipient's side may be able to refuse it. The
        // target signs, so its address is a key's and holds a basic account or none, which takes
        // any value. A release naming any other recipient type could never be applied. The record
        // says everything a release does, so it carries neither flags nor recipient data.
        if transaction.recipient_type != AccountType::Basic
            || !transaction.flags.is_empty()
            || !transaction.recipient_data.is_empty()
        {
            warn!(
                recipient_type = ?transaction.recipient_type,
                flags = ?transaction.flags,
                recipient_data_len = transaction.recipient_data.len(),
                "A release must pay a basic account, without flags or recipient data",
            );
            return Err(TransactionError::InvalidForRecipient);
        }

        data.verify(transaction)?;

        // Value must be non-zero (releasing funds)
        if transaction.value.is_zero() {
            warn!(
                ?transaction,
                "Outgoing bridge transactions must have non-zero value",
            );
            return Err(TransactionError::InvalidValue);
        }

        Ok(())
    }
}
