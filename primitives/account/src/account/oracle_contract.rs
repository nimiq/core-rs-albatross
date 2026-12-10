use nimiq_keys::Address;
#[cfg(feature = "interaction-traits")]
use nimiq_primitives::{
    account::{AccountError, AccountType},
    transaction::TransactionError,
    trie::error::IncompleteTrie,
};
use nimiq_primitives::{coin::Coin, key_nibbles::KeyNibbles, policy::Policy};
use nimiq_serde::{Deserialize, Serialize};
use nimiq_transaction::account::htlc_contract::HashType;
#[cfg(feature = "interaction-traits")]
use nimiq_transaction::account::{
    htlc_contract::AnyHash,
    oracle_contract::{CreationTransactionData, IncomingOracleTransactionData},
};
#[cfg(feature = "interaction-traits")]
use nimiq_transaction::{inherent::Inherent, SignatureProof, Transaction};

#[cfg(feature = "interaction-traits")]
use crate::{
    convert_receipt,
    data_store::{DataStoreRead, DataStoreWrite},
    interaction_traits::{
        AccountInherentInteraction, AccountPruningInteraction, AccountTransactionInteraction,
    },
    reserved_balance::ReservedBalance,
    Account, AccountReceipt, BlockState, InherentLogger, Log, TransactionLog,
};

/// The Oracle contract, a ring buffer of `hash_count` slots that only its owner writes.
///
/// The slots live in the contract's data store, one leaf per slot written so far, the way the
/// bridge keeps its nonces:
/// ```text
/// ORACLE_ADDRESS: OracleContract
///     |--> PREFIX_SLOT || slot (u16, big endian): AnyHash
/// ```
/// A slot that was never written holds the zero hash and has no leaf. The account leaf and the
/// state an update writes therefore stay small whatever `hash_count` is.
///
/// Writing `value` at global index `i` replaces slot `i % hash_count` with `H(slot ++ value)`, a
/// Merkle node over the slot's previous value and the new one, so each slot commits to every value
/// ever written to it.
///
/// The deposit pays for the slots: the oracle is open, taking updates and backing its bridges'
/// releases, while its balance covers `hash_count` slots at `Policy::ORACLE_SLOT_DEPOSIT` each.
/// The owner withdraws it in steps. A withdrawal that leaves fewer slots paid for closes the
/// oracle for good and deletes the written slots it no longer pays for, at most
/// `Policy::ORACLE_SLOTS_PER_WITHDRAWAL`, keeping their values in its receipt. At zero balance no
/// slot is left, and the oracle is pruned. A bridge that names a closed or pruned oracle releases
/// nothing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OracleContract {
    /// The owner of the contract, the only address that can interact with it.
    pub owner: Address,

    /// The creation deposit, at least `hash_count` times `Policy::ORACLE_SLOT_DEPOSIT`.
    pub balance: Coin,

    /// The number of slots, fixed at creation.
    pub hash_count: u16,

    /// The hash algorithm of every stored value, fixed at creation. Updates in any other
    /// algorithm are rejected, so the algorithm is known before the first write.
    pub hash_algorithm: HashType,

    /// The latest written global index. It never wraps.
    /// `None` means no hashes have been written yet.
    pub latest_index: Option<u64>,
}

/// The keys of an oracle's data store.
pub struct OracleContractStore {}

impl OracleContractStore {
    const PREFIX_SLOT: u8 = 0;

    /// The key of `slot` in the oracle's data store.
    pub fn slot_key(slot: u16) -> KeyNibbles {
        let [high, low] = slot.to_be_bytes();
        KeyNibbles::from(&[Self::PREFIX_SLOT, high, low][..])
    }

    /// The key of `slot` of the oracle at `oracle` in the accounts tree.
    pub fn global_slot_key(oracle: &Address, slot: u16) -> KeyNibbles {
        &KeyNibbles::from(oracle) + &Self::slot_key(slot)
    }
}

#[cfg(feature = "interaction-traits")]
impl OracleContract {
    /// Checks that `transaction`, sent from the oracle, is signed by the owner.
    fn check_owner_signed(&self, transaction: &Transaction) -> Result<(), AccountError> {
        let signature_proof = SignatureProof::deserialize_all(&transaction.proof)?;
        if !signature_proof.is_signed_by(&self.owner) {
            return Err(AccountError::InvalidSignature);
        }
        Ok(())
    }

    /// Checks `transaction`, a withdrawal that takes the oracle's balance from `from` to `to`:
    /// signed by the owner, with no fee, and deleting at most `Policy::ORACLE_SLOTS_PER_WITHDRAWAL`
    /// slots. Returns the slots it deletes.
    fn check_withdrawal(
        &self,
        transaction: &Transaction,
        from: Coin,
        to: Coin,
    ) -> Result<std::ops::Range<u16>, AccountError> {
        self.check_owner_signed(transaction)?;
        // With no fee, a failed withdrawal changes nothing.
        if !transaction.fee.is_zero() {
            return Err(AccountError::InvalidForSender);
        }
        let deleted = self.deleted_slots(from, to);
        if deleted.len() > usize::from(Policy::ORACLE_SLOTS_PER_WITHDRAWAL) {
            return Err(AccountError::InvalidForSender);
        }
        Ok(deleted)
    }

    /// Validates that all hashes in the provided vector use the contract's hash algorithm.
    fn validate_hash_types(&self, new_hashes: &[AnyHash]) -> Result<(), AccountError> {
        if new_hashes
            .iter()
            .all(|hash| HashType::from_any_hash(hash) == self.hash_algorithm)
        {
            Ok(())
        } else {
            Err(AccountError::InvalidTransaction(
                TransactionError::InvalidData,
            ))
        }
    }

    /// The slot that global index `index` is written to.
    fn position(&self, index: u64) -> u16 {
        (index % u64::from(self.hash_count)) as u16
    }

    /// The current value of `slot`, from the oracle's own data store. Fails if the node has not
    /// synced that part of the accounts tree yet.
    pub fn slot(&self, data_store: &DataStoreRead, slot: u16) -> Result<AnyHash, IncompleteTrie> {
        let value = data_store.try_get(&OracleContractStore::slot_key(slot))?;
        Ok(value.unwrap_or_else(|| self.hash_algorithm.zero()))
    }

    fn read_slot(&self, data_store: &DataStoreWrite, slot: u16) -> AnyHash {
        data_store
            .get(&OracleContractStore::slot_key(slot))
            .unwrap_or_else(|| self.hash_algorithm.zero())
    }

    /// Stores `value` in `slot`. The zero hash is stored as no leaf.
    fn write_slot(&self, data_store: &mut DataStoreWrite, slot: u16, value: AnyHash) {
        let key = OracleContractStore::slot_key(slot);
        if value == self.hash_algorithm.zero() {
            data_store.remove(&key);
        } else {
            data_store.put(&key, value);
        }
    }
}

#[cfg(feature = "interaction-traits")]
impl AccountTransactionInteraction for OracleContract {
    fn create_new_contract(
        transaction: &Transaction,
        initial_balance: Coin,
        _block_state: &BlockState,
        _data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<Account, AccountError> {
        let data = CreationTransactionData::parse(transaction)
            .map_err(AccountError::InvalidTransaction)?;

        // Verify the creation data
        data.verify().map_err(AccountError::InvalidTransaction)?;

        // The deposit is the transaction value
        let deposit = transaction.value;

        tx_logger.push_log(Log::OracleCreate {
            contract_address: transaction.recipient.clone(),
            owner: data.owner.clone(),
            hash_count: data.hash_count,
            deposit,
        });

        Ok(Account::Oracle(OracleContract {
            balance: initial_balance + deposit,
            owner: data.owner,
            hash_count: data.hash_count,
            hash_algorithm: data.hash_algorithm,
            latest_index: None,
        }))
    }

    fn revert_new_contract(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        _data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<(), AccountError> {
        self.balance -= transaction.value;

        tx_logger.push_log(Log::OracleCreate {
            contract_address: transaction.recipient.clone(),
            owner: self.owner.clone(),
            hash_count: self.hash_count,
            deposit: transaction.value,
        });

        Ok(())
    }

    fn commit_incoming_transaction(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        mut data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<Option<AccountReceipt>, AccountError> {
        // Check if this is a signaling transaction for updates or owner changes
        if transaction
            .flags
            .contains(nimiq_transaction::TransactionFlags::SIGNALING)
        {
            let data = IncomingOracleTransactionData::parse(transaction)
                .map_err(AccountError::InvalidTransaction)?;

            match data {
                IncomingOracleTransactionData::Update { hashes, proof } => {
                    // Verify signature
                    if !proof.is_signed_by(&self.owner) {
                        return Err(AccountError::InvalidSignature);
                    }

                    // A withdrawal has closed the oracle for good.
                    if !self.is_open() {
                        return Err(AccountError::InvalidForRecipient);
                    }

                    // Validate that all new hashes match the contract's hash type
                    self.validate_hash_types(&hashes)?;

                    // No update may write more hashes than the ring buffer holds, the first
                    // one included. Each slot is then written at most once per update, so
                    // `removed_hashes` captures every overwritten slot's pre-transaction
                    // value, and the revert restores exactly that. With more hashes the
                    // update would fold into a slot it already wrote in the same update,
                    // and the receipt would no longer describe the state before it.
                    if hashes.len() > self.hash_count as usize {
                        return Err(AccountError::InvalidTransaction(
                            TransactionError::InvalidData,
                        ));
                    }

                    // Empty update: no state change, no log
                    if hashes.is_empty() {
                        return Ok(None);
                    }

                    let start_index = self.latest_index.map(|i| i + 1).unwrap_or(0);
                    let mut removed_hashes = Vec::new();
                    let mut first_removed_pos = None;

                    for (offset, new_hash) in hashes.iter().enumerate() {
                        let index = start_index + offset as u64;
                        let pos = self.position(index);
                        let old = self.read_slot(&data_store, pos);

                        if index >= self.hash_count as u64 {
                            first_removed_pos.get_or_insert(pos);
                            removed_hashes.push(old.clone());
                        }

                        // slot[i mod n] = H(slot[i mod n] || state_i): a Merkle node over the
                        // slot's previous value (left) and the written value (right).
                        self.write_slot(&mut data_store, pos, old.digest(new_hash));
                    }

                    self.latest_index = Some(start_index + hashes.len() as u64 - 1);

                    tx_logger.push_log(Log::OracleUpdate {
                        contract_address: transaction.recipient.clone(),
                        hashes,
                    });

                    // Return receipt with removed hashes for proper revert (ring buffer)
                    if removed_hashes.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(
                            UpdateReceipt {
                                removed_hashes,
                                first_removed_pos: first_removed_pos
                                    .expect("evictions must record their first position"),
                            }
                            .into(),
                        ))
                    }
                }
                IncomingOracleTransactionData::ChangeOwner { new_owner, proof } => {
                    // Verify signature
                    if !proof.is_signed_by(&self.owner) {
                        return Err(AccountError::InvalidSignature);
                    }

                    let old_owner = self.owner.clone();
                    self.owner = new_owner.clone();

                    tx_logger.push_log(Log::OracleChangeOwner {
                        contract_address: transaction.recipient.clone(),
                        old_owner: old_owner.clone(),
                        new_owner: new_owner.clone(),
                    });

                    // Return receipt with old owner for proper revert
                    Ok(Some(ChangeOwnerReceipt { old_owner }.into()))
                }
            }
        } else {
            // Regular incoming transactions are not allowed
            Err(AccountError::InvalidForRecipient)
        }
    }

    fn revert_incoming_transaction(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        receipt: Option<AccountReceipt>,
        mut data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<(), AccountError> {
        // Revert signaling transactions
        if transaction
            .flags
            .contains(nimiq_transaction::TransactionFlags::SIGNALING)
        {
            let data = IncomingOracleTransactionData::parse(transaction)
                .map_err(AccountError::InvalidTransaction)?;

            match data {
                IncomingOracleTransactionData::Update { hashes, .. } => {
                    let num_hashes = hashes.len() as u64;

                    // An empty update changed nothing and logged nothing, on an oracle never
                    // written to as well, so its revert does neither.
                    if num_hashes == 0 {
                        return Ok(());
                    }

                    if let Some(current_latest) = self.latest_index {
                        let hash_count = u64::from(self.hash_count);
                        let start_index = (current_latest + 1)
                            .checked_sub(num_hashes)
                            .ok_or(AccountError::InvalidReceipt)?;
                        let num_evicted = if start_index >= hash_count {
                            num_hashes
                        } else {
                            start_index
                                .saturating_add(num_hashes)
                                .saturating_sub(hash_count)
                        };

                        if num_evicted > 0 {
                            let update_receipt = UpdateReceipt::try_from(
                                receipt.ok_or(AccountError::InvalidReceipt)?,
                            )?;

                            if update_receipt.removed_hashes.len() != num_evicted as usize {
                                return Err(AccountError::InvalidReceipt);
                            }

                            for (i, old_hash) in
                                update_receipt.removed_hashes.into_iter().enumerate()
                            {
                                let index = u64::from(update_receipt.first_removed_pos) + i as u64;
                                self.write_slot(&mut data_store, self.position(index), old_hash);
                            }
                        }

                        // Slots first used by the reverted update held the zero hash before it.
                        let num_without_eviction =
                            hash_count.saturating_sub(start_index).min(num_hashes);
                        for offset in 0..num_without_eviction {
                            let pos = self.position(start_index + offset);
                            data_store.remove(&OracleContractStore::slot_key(pos));
                        }

                        // Only the first update started at index 0: back to the fresh state.
                        self.latest_index = start_index.checked_sub(1);
                    }

                    tx_logger.push_log(Log::OracleUpdate {
                        contract_address: transaction.recipient.clone(),
                        hashes,
                    });
                }
                IncomingOracleTransactionData::ChangeOwner { new_owner, .. } => {
                    // Revert owner change using receipt
                    if let Some(receipt) = receipt {
                        let change_owner_receipt = ChangeOwnerReceipt::try_from(receipt)?;
                        self.owner = change_owner_receipt.old_owner.clone();

                        tx_logger.push_log(Log::OracleChangeOwner {
                            contract_address: transaction.recipient.clone(),
                            old_owner: change_owner_receipt.old_owner.clone(),
                            new_owner: new_owner.clone(),
                        });
                    } else {
                        return Err(AccountError::InvalidReceipt);
                    }
                }
            }
        }

        Ok(())
    }

    /// Withdraws part or all of the deposit, deleting the written slots it no longer pays for.
    fn commit_outgoing_transaction(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        mut data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<Option<AccountReceipt>, AccountError> {
        let new_balance = self.balance.safe_sub(transaction.total_value())?;
        let deleted = self.check_withdrawal(transaction, self.balance, new_balance)?;
        let first_slot = deleted.start;
        let slots: Vec<AnyHash> = deleted
            .map(|slot| {
                let value = self.read_slot(&data_store, slot);
                data_store.remove(&OracleContractStore::slot_key(slot));
                value
            })
            .collect();
        self.balance = new_balance;

        tx_logger.push_log(Log::pay_fee_log(transaction));
        tx_logger.push_log(Log::transfer_log(transaction));

        if slots.is_empty() {
            Ok(None)
        } else {
            Ok(Some(WithdrawReceipt { first_slot, slots }.into()))
        }
    }

    fn revert_outgoing_transaction(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        receipt: Option<AccountReceipt>,
        mut data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<(), AccountError> {
        if let Some(receipt) = receipt {
            let receipt = WithdrawReceipt::try_from(receipt)?;
            for (offset, value) in receipt.slots.into_iter().enumerate() {
                let slot = u16::try_from(usize::from(receipt.first_slot) + offset)
                    .map_err(|_| AccountError::InvalidReceipt)?;
                self.write_slot(&mut data_store, slot, value);
            }
        }
        self.balance += transaction.total_value();

        tx_logger.push_log(Log::transfer_log(transaction));
        tx_logger.push_log(Log::pay_fee_log(transaction));

        Ok(())
    }

    fn commit_failed_transaction(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        _data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<Option<AccountReceipt>, AccountError> {
        // A withdrawal has no fee, so a failed one changes nothing.
        self.check_owner_signed(transaction)?;
        if !transaction.fee.is_zero() {
            return Err(AccountError::InvalidForSender);
        }

        tx_logger.push_log(Log::pay_fee_log(transaction));

        Ok(None)
    }

    fn revert_failed_transaction(
        &mut self,
        transaction: &Transaction,
        _block_state: &BlockState,
        _receipt: Option<AccountReceipt>,
        _data_store: DataStoreWrite,
        tx_logger: &mut TransactionLog,
    ) -> Result<(), AccountError> {
        self.balance += transaction.fee;

        tx_logger.push_log(Log::pay_fee_log(transaction));

        Ok(())
    }

    fn reserve_balance(
        &self,
        transaction: &Transaction,
        reserved_balance: &mut ReservedBalance,
        _block_state: &BlockState,
        _data_store: DataStoreRead,
    ) -> Result<(), AccountError> {
        // Pending withdrawals apply in turn, each from what the ones before it leave.
        let from = self.balance.safe_sub(reserved_balance.balance())?;
        let to = from.safe_sub(transaction.total_value())?;
        self.check_withdrawal(transaction, from, to)?;
        reserved_balance.reserve(self.balance, transaction.total_value())
    }

    fn release_balance(
        &self,
        transaction: &Transaction,
        reserved_balance: &mut ReservedBalance,
        _data_store: DataStoreRead,
    ) -> Result<(), AccountError> {
        reserved_balance.release(transaction.total_value());
        Ok(())
    }
}

#[cfg(feature = "interaction-traits")]
impl AccountInherentInteraction for OracleContract {
    fn commit_inherent(
        &mut self,
        _inherent: &Inherent,
        _block_state: &BlockState,
        _data_store: DataStoreWrite,
        _inherent_logger: &mut InherentLogger,
    ) -> Result<Option<AccountReceipt>, AccountError> {
        Err(AccountError::InvalidForTarget)
    }

    fn revert_inherent(
        &mut self,
        _inherent: &Inherent,
        _block_state: &BlockState,
        _receipt: Option<AccountReceipt>,
        _data_store: DataStoreWrite,
        _inherent_logger: &mut InherentLogger,
    ) -> Result<(), AccountError> {
        Err(AccountError::InvalidForTarget)
    }
}

/// An oracle is pruned at zero balance, which only its last withdrawal reaches. Its withdrawals have
/// deleted its slots by then, so the account is all there is to prune.
#[cfg(feature = "interaction-traits")]
impl AccountPruningInteraction for OracleContract {
    fn can_be_pruned(&self) -> bool {
        self.balance.is_zero()
    }

    fn prune(self, _data_store: DataStoreRead) -> Option<AccountReceipt> {
        Some(PrunedOracleContract::from(self).into())
    }

    fn restore(
        _ty: AccountType,
        pruned_account: Option<&AccountReceipt>,
        _data_store: DataStoreWrite,
    ) -> Result<Account, AccountError> {
        let receipt = pruned_account.ok_or(AccountError::InvalidReceipt)?;
        let pruned_account = PrunedOracleContract::try_from(receipt)?;
        Ok(Account::Oracle(OracleContract::from(pruned_account)))
    }
}

/// A pruned oracle: its account fields. Its slots are in the receipt of the withdrawal.
#[cfg(feature = "interaction-traits")]
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct PrunedOracleContract {
    pub owner: Address,
    pub hash_count: u16,
    pub hash_algorithm: HashType,
    pub latest_index: Option<u64>,
}

#[cfg(feature = "interaction-traits")]
impl From<OracleContract> for PrunedOracleContract {
    fn from(contract: OracleContract) -> Self {
        PrunedOracleContract {
            owner: contract.owner,
            hash_count: contract.hash_count,
            hash_algorithm: contract.hash_algorithm,
            latest_index: contract.latest_index,
        }
    }
}

#[cfg(feature = "interaction-traits")]
impl From<PrunedOracleContract> for OracleContract {
    fn from(receipt: PrunedOracleContract) -> Self {
        OracleContract {
            balance: Coin::ZERO,
            owner: receipt.owner,
            hash_count: receipt.hash_count,
            hash_algorithm: receipt.hash_algorithm,
            latest_index: receipt.latest_index,
        }
    }
}

#[cfg(feature = "interaction-traits")]
convert_receipt!(PrunedOracleContract);

/// Receipt for a withdrawal: the values of the slots it deleted, from `first_slot` on.
#[cfg(feature = "interaction-traits")]
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct WithdrawReceipt {
    pub first_slot: u16,
    pub slots: Vec<AnyHash>,
}

#[cfg(feature = "interaction-traits")]
convert_receipt!(WithdrawReceipt);

#[cfg(feature = "interaction-traits")]
/// Receipt for update transactions. This is necessary to be able to revert
/// these transactions once they overwrite slots that already held a value: a slot's
/// new value is a hash over its old one, which cannot be recovered from it.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct UpdateReceipt {
    /// The previous values of the slots written at indices `>= hash_count`, in write order.
    /// Slots written at a lower index held the zero hash before.
    pub removed_hashes: Vec<AnyHash>,

    /// The ring-buffer position of `removed_hashes[0]`.
    pub first_removed_pos: u16,
}

#[cfg(feature = "interaction-traits")]
convert_receipt!(UpdateReceipt);

#[cfg(feature = "interaction-traits")]
/// Receipt for owner change transactions. This is necessary to be able to revert
/// these transactions.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct ChangeOwnerReceipt {
    /// The owner before this transaction is applied
    pub old_owner: Address,
}

#[cfg(feature = "interaction-traits")]
convert_receipt!(ChangeOwnerReceipt);

// Helper methods for accessing ring buffer data
impl OracleContract {
    /// Whether the deposit still covers every slot. Only an open oracle takes updates and backs
    /// its bridges' releases; a withdrawal below the deposit closes it for good.
    pub fn is_open(&self) -> bool {
        self.capacity(self.balance) == self.hash_count
    }

    /// The most one withdrawal can take now: down to what keeps all but
    /// `Policy::ORACLE_SLOTS_PER_WITHDRAWAL` of the written slots paid for.
    pub fn max_withdrawal(&self) -> Coin {
        let end = self.capacity(self.balance).min(self.written_slots());
        let floor = end.saturating_sub(Policy::ORACLE_SLOTS_PER_WITHDRAWAL);
        self.balance - Coin::from_u64_unchecked(u64::from(floor) * Policy::ORACLE_SLOT_DEPOSIT)
    }

    /// The slots `balance` pays for: all of them while it covers the deposit.
    fn capacity(&self, balance: Coin) -> u16 {
        (u64::from(balance) / Policy::ORACLE_SLOT_DEPOSIT).min(u64::from(self.hash_count)) as u16
    }

    /// The slots written so far: writes fill them from 0 up.
    fn written_slots(&self) -> u16 {
        self.latest_index.map_or(0, |latest| {
            latest.saturating_add(1).min(u64::from(self.hash_count)) as u16
        })
    }

    /// The slot leaves a withdrawal from `from` to `to` deletes: the written slots `from` paid for
    /// and `to` no longer does.
    fn deleted_slots(&self, from: Coin, to: Coin) -> std::ops::Range<u16> {
        let end = self.capacity(from).min(self.written_slots());
        self.capacity(to).min(end)..end
    }

    /// Returns the earliest index whose slot still holds the entry written at it.
    /// The slots of all indices < earliest_index have been written again since.
    pub fn earliest_index(&self) -> Option<u64> {
        if let Some(latest) = self.latest_index {
            if latest < self.hash_count as u64 {
                Some(0)
            } else {
                Some(latest.saturating_sub(self.hash_count as u64 - 1))
            }
        } else {
            None
        }
    }

    /// The slot that a given global index was written to, `index % hash_count`, whose current
    /// value a burn proof for `index` must end in.
    ///
    /// Inside the window [earliest_index, latest_index] (inclusive) the slot holds the entry
    /// written at `index`. An older index still names its slot, which has been written again since;
    /// a proof reaches the newer value with one more node per rotation.
    /// Returns None if `index` has not been written yet.
    pub fn slot_of_index(&self, index: u64) -> Option<u16> {
        if index > self.latest_index? {
            return None;
        }
        Some(index.checked_rem(u64::from(self.hash_count))? as u16)
    }

    /// How many times the slot of `index` has been written since `index`: once per later index
    /// `index + k * hash_count` up to `latest_index`. Zero inside the window.
    /// Returns None if `index` has not been written yet.
    pub fn slot_rewrites_since(&self, index: u64) -> Option<u64> {
        let behind = self.latest_index?.checked_sub(index)?;
        behind.checked_div(self.hash_count as u64)
    }
}

impl PartialEq for OracleContract {
    fn eq(&self, other: &Self) -> bool {
        self.owner == other.owner
            && self.balance == other.balance
            && self.hash_count == other.hash_count
            && self.latest_index == other.latest_index
    }
}

impl Eq for OracleContract {}

impl PartialOrd for OracleContract {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OracleContract {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.owner
            .cmp(&other.owner)
            .then_with(|| self.balance.cmp(&other.balance))
            .then_with(|| self.hash_count.cmp(&other.hash_count))
            .then_with(|| self.latest_index.cmp(&other.latest_index))
    }
}
