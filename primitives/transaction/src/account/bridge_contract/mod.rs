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
pub mod structs;

// Re-export everything from core and structs
pub use self::{core::*, structs::*};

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
        } else if transaction.flags.contains(TransactionFlags::SIGNALING) {
            // Signaling transactions are not allowed for incoming to bridge
            warn!(?transaction, "Signaling transactions are not allowed");
            return Err(TransactionError::InvalidForRecipient);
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
        // keep the hash, and every history node would store those bytes. It must be empty.
        if !transaction.proof.is_empty() {
            warn!(
                proof_len = transaction.proof.len(),
                "A release is signed in its sender data, its proof must be empty",
            );
            return Err(TransactionError::InvalidProof);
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
