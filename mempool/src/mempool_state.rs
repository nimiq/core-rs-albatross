use std::collections::{HashMap, HashSet};
#[cfg(feature = "metrics")]
use std::sync::Arc;

use nimiq_account::{Account, PendingRelease, ReservedBalance};
use nimiq_blockchain::Blockchain;
use nimiq_blockchain_interface::AbstractBlockchain;
use nimiq_hash::{Blake2bHash, Hash};
use nimiq_keys::Address;
use nimiq_primitives::{
    account::{AccountError, AccountType},
    coin::Coin,
    trie::error::MerkleRadixTrieError,
};
use nimiq_transaction::{
    account::staking_contract::IncomingStakingTransactionData, Transaction, TransactionFlags,
};

#[cfg(feature = "metrics")]
use crate::mempool_metrics::MempoolMetrics;
use crate::{
    mempool_transactions::{MempoolTransactions, TxPriority},
    verify::VerifyErr,
};

pub(crate) struct MempoolState {
    // Container where the regular transactions are stored
    pub(crate) regular_transactions: MempoolTransactions,

    // Container where the control transactions are stored
    pub(crate) control_transactions: MempoolTransactions,

    // The pending balance per sender.
    pub(crate) state_by_sender: HashMap<Address, SenderPendingState>,

    // Maximum number of transactions stored per sender.
    pub(crate) tx_per_sender_limit: usize,

    // The protocol version under which all stored transactions have been verified. The
    // verification cache only vouches for a block transaction whose version matches this.
    pub(crate) verified_version: u16,

    // The pending voting-key rotation per validator. Its proof of knowledge is the most expensive
    // thing the mempool verifies, so a validator gets one in flight at a time.
    pub(crate) pending_voting_key_updates: HashMap<Address, Blake2bHash>,

    // The keys whose transaction carrying a proof of knowledge failed behind valid signatures, by
    // block number. Only the key holder can sign such a failure, so the key gets one per block.
    pub(crate) failed_proofs_of_knowledge: HashMap<Address, u32>,

    // What admitting each pending release found. After a block, a release is checked again from
    // this, without running its bridge's program or folding its path.
    pub(crate) pending_releases: HashMap<Blake2bHash, PendingRelease>,

    #[cfg(feature = "metrics")]
    pub(crate) metrics: Arc<MempoolMetrics>,
}

impl MempoolState {
    pub fn new(
        regular_txns_limit: usize,
        control_txns_limit: usize,
        tx_per_sender_limit: usize,
        verified_version: u16,
    ) -> Self {
        MempoolState {
            regular_transactions: MempoolTransactions::new(regular_txns_limit),
            control_transactions: MempoolTransactions::new(control_txns_limit),
            state_by_sender: HashMap::new(),
            tx_per_sender_limit,
            verified_version,
            pending_voting_key_updates: HashMap::new(),
            failed_proofs_of_knowledge: HashMap::new(),
            pending_releases: HashMap::new(),
            #[cfg(feature = "metrics")]
            metrics: Default::default(),
        }
    }

    pub fn contains(&self, hash: &Blake2bHash) -> bool {
        self.regular_transactions.contains_key(hash) || self.control_transactions.contains_key(hash)
    }

    pub fn get(&self, hash: &Blake2bHash) -> Option<&Transaction> {
        if let Some(transaction) = self.regular_transactions.get(hash) {
            Some(transaction)
        } else if let Some(transaction) = self.control_transactions.get(hash) {
            Some(transaction)
        } else {
            None
        }
    }

    /// The checks of `put` without the insertion, so that they can run before the costly
    /// signature verification. `put` repeats them under the write lock, a release from what this
    /// returns.
    pub(crate) fn check_put(
        &self,
        blockchain: &Blockchain,
        tx: &Transaction,
    ) -> Result<Option<PendingRelease>, VerifyErr> {
        if tx.uses_small_order_key() {
            return Err(VerifyErr::SmallOrderKey);
        }
        check_lock(blockchain, tx)?;

        let replaced = self.replaced_release(tx)?;

        if replaced.is_none()
            && let Some(sender_state) = self.state_by_sender.get(&tx.sender)
            && sender_state.txns.len() >= self.tx_per_sender_limit
        {
            return Err(VerifyErr::SenderLimitReached);
        }

        if let Some(validator) = voting_key_update_target(tx)
            && self.has_pending_voting_key_update(&validator)
        {
            return Err(VerifyErr::VotingKeyUpdatePending);
        }

        if let Some(key) = proof_of_knowledge_key(tx)
            && self.failed_proofs_of_knowledge.get(&key) == Some(&blockchain.block_number())
        {
            return Err(VerifyErr::ProofOfKnowledgeLimitReached);
        }

        let sender_account = blockchain
            .get_account_if_complete(&tx.sender)
            .ok_or(VerifyErr::NoConsensus)?;

        // Dry run against the sender's pending reservation, not a fresh one: a funded sender
        // gets one admitted transaction per balance held, and every further one fails here.
        let mut reserved_balance = self.reservation(tx, replaced.as_ref());
        reserve_tx(blockchain, &sender_account, tx, None, &mut reserved_balance)
            .map_err(reserve_error)
    }

    /// Adds `tx` to the mempool. A release is checked from `checked_release`, what `check_put`
    /// found for it, if given, and in full otherwise.
    pub(crate) fn put(
        &mut self,
        blockchain: &Blockchain,
        tx: Transaction,
        priority: TxPriority,
        checked_release: Option<PendingRelease>,
    ) -> Result<(), VerifyErr> {
        // Don't add the same transaction twice.
        let tx_hash = tx.hash();
        if self.contains(&tx_hash) {
            return Err(VerifyErr::Known);
        }

        // Refuse transactions relying on small-order Ed25519
        // keys. Checked here, not in `verify_tx`, because reverted blocks re-add through `put()`.
        if tx.uses_small_order_key() {
            debug!(%tx_hash, "Refusing transaction that uses a small-order Ed25519 key");
            return Err(VerifyErr::SmallOrderKey);
        }

        // Refuse a lock that its bridge refuses. Checked here for the same reason.
        check_lock(blockchain, &tx)?;

        let replaced = self.replaced_release(&tx)?;

        // Reject if this sender already has too many transactions in the mempool. A replacement
        // does not add to them.
        if replaced.is_none()
            && let Some(sender_state) = self.state_by_sender.get(&tx.sender)
            && sender_state.txns.len() >= self.tx_per_sender_limit
        {
            return Err(VerifyErr::SenderLimitReached);
        }

        // Reject a second voting-key rotation for a validator while one is pending.
        let voting_key_update = voting_key_update_target(&tx);
        if let Some(validator) = &voting_key_update
            && self.has_pending_voting_key_update(validator)
        {
            return Err(VerifyErr::VotingKeyUpdatePending);
        }

        // Reserve the balance necessary for this transaction on the sender account.
        let sender_account = blockchain
            .get_account_if_complete(&tx.sender)
            .ok_or(VerifyErr::NoConsensus)?;

        let checked_release = checked_release.as_ref();

        // A replacement must pass in place of the release it replaces before that one is evicted.
        if let Some(pending_hash) = &replaced {
            let mut reserved_balance = self.reservation(&tx, Some(pending_hash));
            reserve_tx(
                blockchain,
                &sender_account,
                &tx,
                checked_release,
                &mut reserved_balance,
            )
            .map_err(reserve_error)?;
            self.remove(blockchain, pending_hash, EvictionReason::Replaced);
        }

        let release = if let Some(sender_state) = self.state_by_sender.get_mut(&tx.sender) {
            let reserved_balance = &mut sender_state.reserved_balance;
            let release = reserve_tx(
                blockchain,
                &sender_account,
                &tx,
                checked_release,
                reserved_balance,
            )
            .map_err(reserve_error)?;
            sender_state.txns.insert(tx.hash());
            release
        } else {
            let mut reserved_balance = ReservedBalance::new(tx.sender.clone());
            let release = reserve_tx(
                blockchain,
                &sender_account,
                &tx,
                checked_release,
                &mut reserved_balance,
            )
            .map_err(reserve_error)?;

            let sender_state = SenderPendingState {
                reserved_balance,
                txns: HashSet::from([tx.hash()]),
            };
            self.state_by_sender.insert(tx.sender.clone(), sender_state);
            release
        };
        if let Some(release) = release {
            self.pending_releases.insert(tx_hash.clone(), release);
        }

        // If we are adding a staking transaction we insert it into the control txns container
        // Staking txns are control txns
        if tx.sender_type == AccountType::Staking || tx.recipient_type == AccountType::Staking {
            self.control_transactions.insert(tx, priority);
        } else {
            self.regular_transactions.insert(tx, priority);
        }

        if let Some(validator) = voting_key_update {
            self.pending_voting_key_updates.insert(validator, tx_hash);
        }

        // After inserting the new txn, check if we need to remove txns
        while self.regular_transactions.total_size > self.regular_transactions.total_size_limit {
            let (tx_hash, _) = self.regular_transactions.worst_transactions.pop().unwrap();
            self.remove(blockchain, &tx_hash, EvictionReason::TooFull);
        }

        while self.control_transactions.total_size > self.control_transactions.total_size_limit {
            let (tx_hash, _) = self.control_transactions.worst_transactions.pop().unwrap();
            self.remove(blockchain, &tx_hash, EvictionReason::TooFull);
        }

        Ok(())
    }

    pub(crate) fn remove(
        &mut self,
        blockchain: &Blockchain,
        tx_hash: &Blake2bHash,
        #[allow(unused_variables)] reason: EvictionReason,
    ) -> Option<Transaction> {
        let tx = self
            .regular_transactions
            .delete(tx_hash)
            .or_else(|| self.control_transactions.delete(tx_hash))?;
        let release = self.pending_releases.remove(tx_hash);

        // The transaction has left the mempool, whichever way this function returns below.
        #[cfg(feature = "metrics")]
        self.metrics.note_evicted(reason);

        if let Some(validator) = voting_key_update_target(&tx)
            && self.pending_voting_key_updates.get(&validator) == Some(tx_hash)
        {
            self.pending_voting_key_updates.remove(&validator);
        }

        let sender_state = match self.state_by_sender.get_mut(&tx.sender) {
            Some(state) => state,
            None => return Some(tx),
        };

        let sender_account = match blockchain.get_account_if_complete(&tx.sender) {
            Some(account) => account,
            None => {
                // We don't know the sender account so we can't do any balance tracking.
                // Throw away all transactions from this sender.
                for hash in &sender_state.txns {
                    self.pending_releases.remove(hash);
                    if self
                        .regular_transactions
                        .delete(hash)
                        .or_else(|| self.control_transactions.delete(hash))
                        .is_some()
                    {
                        #[cfg(feature = "metrics")]
                        self.metrics
                            .note_evicted(EvictionReason::SenderAccountUnknown);
                    }
                }
                self.state_by_sender.remove(&tx.sender);
                return Some(tx);
            }
        };

        if !sender_state.txns.remove(tx_hash) {
            return Some(tx);
        }

        match release {
            Some(release) => release.release_balance(&mut sender_state.reserved_balance),
            None => blockchain
                .release_balance(&sender_account, &tx, &mut sender_state.reserved_balance)
                .expect("Failed to release balance"),
        }

        if sender_state.txns.is_empty() {
            self.state_by_sender.remove(&tx.sender);
        }

        Some(tx)
    }

    /// A sender whose account is unknown has its transactions dropped without `remove` (see
    /// there and `Mempool::recompute_sender_balances`), so an entry only counts while its
    /// transaction is still in the pool.
    fn has_pending_voting_key_update(&self, validator: &Address) -> bool {
        self.pending_voting_key_updates
            .get(validator)
            .is_some_and(|hash| self.contains(hash))
    }

    /// The pending release that `tx` replaces, if `tx` is a release and its bridge has one pending
    /// to the same target. Fails if `tx` pays less than [`min_replacement_fee`] of that release.
    ///
    /// A target can release only its next nonce, so the mempool holds one release per target. A
    /// later release to the target, of the same burn at another fee or of another burn with the
    /// same nonce, can take its place only by paying more.
    fn replaced_release(&self, tx: &Transaction) -> Result<Option<Blake2bHash>, VerifyErr> {
        // A transaction with a bridge as its sender type enters the mempool only if its sender is
        // a bridge, and then only as a release, which pays out to the target that signed it.
        if tx.sender_type != AccountType::Bridge {
            return Ok(None);
        }
        let Some(sender_state) = self.state_by_sender.get(&tx.sender) else {
            return Ok(None);
        };
        let Some((pending_hash, pending)) = sender_state
            .txns
            .iter()
            .filter_map(|hash| Some((hash, self.get(hash)?)))
            .find(|(_, pending)| pending.recipient == tx.recipient)
        else {
            return Ok(None);
        };

        let needed = min_replacement_fee(pending.fee);
        if tx.fee < needed {
            return Err(VerifyErr::FeeTooLowToReplace { needed });
        }
        Ok(Some(pending_hash.clone()))
    }

    /// What `tx`'s sender has reserved for its pending transactions, without the release
    /// `replaced`, which `tx` would take the place of.
    fn reservation(&self, tx: &Transaction, replaced: Option<&Blake2bHash>) -> ReservedBalance {
        let Some(sender_state) = self.state_by_sender.get(&tx.sender) else {
            return ReservedBalance::new(tx.sender.clone());
        };
        let mut reserved_balance = sender_state.reserved_balance.clone();
        // Every pending release has what admitting it found.
        if let Some(release) = replaced.and_then(|hash| self.pending_releases.get(hash)) {
            release.release_balance(&mut reserved_balance);
        }
        reserved_balance
    }

    /// Retrieves all expired transaction hashes from both the `regular_transactions` and `control_transactions` vectors
    pub fn get_expired_txns(&mut self, block_number: u32) -> Vec<Blake2bHash> {
        let mut expired_txns = self.control_transactions.get_expired_txns(block_number);
        expired_txns.append(&mut self.regular_transactions.get_expired_txns(block_number));
        expired_txns
    }
}

/// Reserves what `tx` takes from its sender, `sender_account`, in `reserved_balance`. A release is
/// checked from `checked_release`, what checking it in full found, if given, and in full
/// otherwise; what the check found is returned, so that it need not run in full again.
fn reserve_tx(
    blockchain: &Blockchain,
    sender_account: &Account,
    tx: &Transaction,
    checked_release: Option<&PendingRelease>,
    reserved_balance: &mut ReservedBalance,
) -> Result<Option<PendingRelease>, AccountError> {
    let (Account::Bridge(bridge), AccountType::Bridge) = (sender_account, tx.sender_type) else {
        return blockchain
            .reserve_balance(sender_account, tx, reserved_balance)
            .map(|()| None);
    };
    let store = blockchain.state.accounts.data_store(&tx.sender);
    let db_txn = blockchain.read_transaction();
    let data_store = store.read(&db_txn);
    match checked_release {
        Some(release) => {
            let oracle = bridge.oracle(&data_store)?;
            bridge.reserve_pending_release(release, &oracle, reserved_balance, &data_store)?;
            Ok(Some(release.clone()))
        }
        None => bridge
            .reserve_release(tx, reserved_balance, &data_store)
            .map(Some),
    }
}

/// Why the mempool refuses a transaction it cannot reserve. The sender's account is synced, but the
/// transaction may also depend on state that is not yet, if the node is still syncing its accounts
/// tree; like a transaction from a sender that is not synced, it cannot be checked.
fn reserve_error(error: AccountError) -> VerifyErr {
    match error {
        AccountError::ChunkError(MerkleRadixTrieError::IncompleteTrie) => VerifyErr::NoConsensus,
        error => VerifyErr::InvalidAccount(error),
    }
}

/// The least fee at which a release replaces a pending release to the same target that pays `fee`:
/// a tenth more, rounded up, and at least one luna more. The fee comes out of the burned amount,
/// so a target can replace its release a few hundred times at most, even for the whole supply.
fn min_replacement_fee(fee: Coin) -> Coin {
    let bump = u64::from(fee).div_ceil(10).max(1);
    fee.saturating_add(Coin::from_u64_unchecked(bump))
}

#[derive(Clone)]
pub(crate) enum EvictionReason {
    BlockBuilding,
    Expired,
    AlreadyIncluded,
    Invalid,
    TooFull,
    /// Replaced by a release to the same target that pays more.
    Replaced,
    /// Dropped together with another transaction of the same sender, because the sender's
    /// account is not known (the accounts trie is incomplete), so its balance can't be tracked.
    /// Only used to count such removals.
    #[cfg_attr(not(feature = "metrics"), allow(dead_code))]
    SenderAccountUnknown,
}

pub(crate) struct SenderPendingState {
    // The balance reserved by transactions that are currently stored in the mempool for this sender.
    pub(crate) reserved_balance: ReservedBalance,

    // Transaction hashes for this sender.
    pub(crate) txns: HashSet<Blake2bHash>,
}

/// The validator whose voting key `tx` rotates, if it is such an `UpdateValidator`.
fn voting_key_update_target(tx: &Transaction) -> Option<Address> {
    if tx.recipient_type != AccountType::Staking {
        return None;
    }
    match IncomingStakingTransactionData::parse(tx) {
        Ok(IncomingStakingTransactionData::UpdateValidator {
            new_voting_key: Some(_),
            proof,
            ..
        }) => Some(proof.compute_signer()),
        _ => None,
    }
}

/// The account a proof of knowledge is charged to: the sender of a `CreateValidator`, or the
/// validator whose voting key an `UpdateValidator` rotates.
pub(crate) fn proof_of_knowledge_key(tx: &Transaction) -> Option<Address> {
    if tx.recipient_type != AccountType::Staking {
        return None;
    }
    match IncomingStakingTransactionData::parse(tx) {
        Ok(IncomingStakingTransactionData::CreateValidator { .. }) => Some(tx.sender.clone()),
        Ok(IncomingStakingTransactionData::UpdateValidator {
            new_voting_key: Some(_),
            proof,
            ..
        }) => Some(proof.compute_signer()),
        _ => None,
    }
}

/// Refuses a lock that its bridge refuses: it would fail on chain and only cost its sender the fee.
fn check_lock(blockchain: &Blockchain, tx: &Transaction) -> Result<(), VerifyErr> {
    if tx.recipient_type != AccountType::Bridge
        || tx.flags.contains(TransactionFlags::CONTRACT_CREATION)
    {
        return Ok(());
    }
    match blockchain.get_account_if_complete(&tx.recipient) {
        Some(Account::Bridge(bridge)) => bridge
            .check_lock(&tx.recipient_data)
            .map_err(VerifyErr::InvalidLock),
        // Any other account refuses the transaction for its type.
        Some(_) => Ok(()),
        None => Err(VerifyErr::NoConsensus),
    }
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use std::collections::HashSet;

    use nimiq_account::ReservedBalance;
    use nimiq_blockchain::Blockchain;
    use nimiq_hash::{Blake2bHash, Hash};
    use nimiq_keys::Address;
    use nimiq_primitives::{coin::Coin, networks::NetworkId};
    use nimiq_test_log::test;
    use nimiq_test_utils::block_production::TemporaryBlockProducer;
    use nimiq_transaction::Transaction;
    use prometheus_client::{encoding::text::encode, registry::Registry};

    use super::{EvictionReason, MempoolState, SenderPendingState};
    use crate::mempool_transactions::TxPriority;

    fn sender() -> Address {
        Address::from([1u8; Address::SIZE])
    }

    fn transaction(value: u64) -> Transaction {
        Transaction::new_basic(
            sender(),
            Address::burn_address(),
            Coin::from_u64_unchecked(value),
            Coin::ZERO,
            1,
            NetworkId::UnitAlbatross,
        )
    }

    fn new_state() -> MempoolState {
        MempoolState::new(1_000_000, 1_000_000, 100, 1)
    }

    /// Puts `txs` into the mempool's container, bypassing the balance checks of `put`.
    fn insert(state: &mut MempoolState, txs: &[Transaction]) -> Vec<Blake2bHash> {
        txs.iter()
            .map(|tx| {
                state
                    .regular_transactions
                    .insert(tx.clone(), TxPriority::Medium);
                tx.hash()
            })
            .collect()
    }

    fn add_sender_state(state: &mut MempoolState, txns: HashSet<Blake2bHash>) {
        let sender_state = SenderPendingState {
            reserved_balance: ReservedBalance::new(sender()),
            txns,
        };
        state.state_by_sender.insert(sender(), sender_state);
    }

    /// Returns how many transactions were counted as removed for `reason`.
    fn removed(state: &MempoolState, reason: &str) -> u64 {
        let mut registry = Registry::default();
        state.metrics.register(&mut registry);
        let mut encoded = String::new();
        encode(&mut encoded, &registry).unwrap();
        let prefix = format!("removed_tx_count_total{{reason=\"{reason}\"}} ");
        encoded
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .map_or(0, |count| count.parse().unwrap())
    }

    fn remove(state: &mut MempoolState, blockchain: &Blockchain, hash: &Blake2bHash) {
        let removed = state.remove(blockchain, hash, EvictionReason::Expired);
        assert!(removed.is_some());
    }

    #[test]
    fn counts_removal_without_sender_state() {
        let producer = TemporaryBlockProducer::new();
        let mut state = new_state();
        let hashes = insert(&mut state, &[transaction(1)]);

        remove(&mut state, &producer.blockchain.read(), &hashes[0]);

        assert_eq!(removed(&state, "Expired"), 1);
    }

    #[test]
    fn counts_removal_not_tracked_for_its_sender() {
        let producer = TemporaryBlockProducer::new();
        let mut state = new_state();
        let hashes = insert(&mut state, &[transaction(1)]);
        add_sender_state(&mut state, HashSet::new());

        remove(&mut state, &producer.blockchain.read(), &hashes[0]);

        assert_eq!(removed(&state, "Expired"), 1);
    }

    #[test]
    fn counts_transactions_dropped_with_an_unknown_sender_account() {
        let producer = TemporaryBlockProducer::new_incomplete();
        let mut state = new_state();
        let hashes = insert(&mut state, &[transaction(1), transaction(2)]);
        add_sender_state(&mut state, hashes.iter().cloned().collect());

        remove(&mut state, &producer.blockchain.read(), &hashes[0]);

        assert_eq!(removed(&state, "Expired"), 1);
        assert_eq!(removed(&state, "SenderAccountUnknown"), 1);
        assert!(!state.contains(&hashes[1]));
    }
}
