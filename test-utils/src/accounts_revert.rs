use std::{fmt::Debug, ops::Deref};

use nimiq_account::{
    Account, AccountInherentInteraction, AccountReceipt, AccountTransactionInteraction, Accounts,
    AccountsError, BlockLog, BlockLogger, BlockState, DataStore, InherentLogger, Receipts,
    RevertInfo, TransactionLog,
};
use nimiq_database::{
    mdbx::MdbxDatabase,
    traits::{Database, WriteTransaction},
};
use nimiq_hash::Blake2bHash;
use nimiq_keys::Address;
use nimiq_primitives::{
    account::AccountError, coin::Coin, key_nibbles::KeyNibbles, policy::Policy,
};
use nimiq_serde::{Deserialize, Serialize};
use nimiq_transaction::{account::htlc_contract::AnyHash, inherent::Inherent, Transaction};
use nimiq_trie::WriteTransactionProxy;
use paste::paste;

use crate::bridge::put_oracle_slots;

macro_rules! impl_accounts_trait {
    ($fn_name: ident, $target: ident, $op_type: ty, $log_type: ty) => {
        paste! {
                pub fn [<test_commit_ $fn_name>]
                <A: AccountTransactionInteraction + AccountInherentInteraction + Clone + Eq + Debug>(
                &self,
                account: &mut A,
                operation: &$op_type,
                block_state: &BlockState,
                logger: &mut $log_type,
                keep_commit: bool,
            ) -> Result<Option<AccountReceipt>, AccountError> {
                let mut raw_txn = self.accounts.env.write_transaction();
                let mut txn: WriteTransactionProxy = (&mut raw_txn).into();
                let initial_account = account.clone();
                let initial_root_hash = self.accounts.get_root_hash_assert(Some(&txn));

                let data_store = DataStore::new(&self.accounts.tree, &operation.$target());
                let receipts = account.[<commit_ $fn_name>](
                    operation,
                    block_state,
                    data_store.write(&mut txn),
                    logger,
                )?;
                // As `Accounts::commit` does after a block.
                self.accounts.tree.update_root(&mut txn).expect("complete tree");

                // Potentially keep the commit.
                let intermediate_account_state = account.clone();
                if keep_commit {
                    raw_txn.commit();
                    raw_txn = self.accounts.env.write_transaction();
                    txn = (&mut raw_txn).into();
                };

                let mut revert_logger = $log_type::empty();
                account.[<revert_ $fn_name>](
                    operation,
                    block_state,
                    receipts.clone(),
                    data_store.write(&mut txn),
                    &mut revert_logger,
                )?;
                self.accounts.tree.update_root(&mut txn).expect("complete tree");

                // Check account against initial account after revert.
                assert_eq!(
                    account, &initial_account,
                    "Revert should reset the account state"
                );
                let current_root_hash = self.accounts.get_root_hash_assert(Some(&txn));
                assert_eq!(
                    initial_root_hash, current_root_hash,
                    "Revert should reset the accounts root hash"
                );
                revert_logger.rev_log();

                assert_eq!(&revert_logger, logger, "Logs for committing and reverting should be the same");

                // If we keep the commit, revert account to intermediate state.
                if keep_commit {
                    *account = intermediate_account_state;
                }

                Ok(receipts)
            }
        }
    };
}

pub struct TestCommitRevert {
    accounts: Accounts,
}

impl Default for TestCommitRevert {
    fn default() -> Self {
        Self::new()
    }
}

impl TestCommitRevert {
    impl_accounts_trait!(outgoing_transaction, sender, Transaction, TransactionLog);
    impl_accounts_trait!(incoming_transaction, recipient, Transaction, TransactionLog);
    impl_accounts_trait!(failed_transaction, sender, Transaction, TransactionLog);
    impl_accounts_trait!(inherent, target, Inherent, InherentLogger);

    pub fn new() -> Self {
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let accounts = Accounts::new(env);
        TestCommitRevert { accounts }
    }

    pub fn env(&self) -> &MdbxDatabase {
        &self.accounts.env
    }

    pub fn with_initial_state(initial_accounts: &[(Address, Account)]) -> Self {
        let test = Self::new();
        let mut raw_txn = test.accounts.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw_txn).into();

        for (address, account) in initial_accounts {
            test.accounts
                .tree
                .put(&mut txn, &KeyNibbles::from(address), account)
                .expect("Failed to put initial accounts");
        }

        // `put` leaves freshly created branch nodes with un-recomputed child
        // hashes; a real `Accounts::commit` always finishes with `update_root`.
        // Without this, `get_root_hash_assert` can panic on an incomplete trie
        // depending on the inserted addresses' nibble layout.
        test.accounts
            .tree
            .update_root(&mut txn)
            .expect("Failed to update root hash for initial accounts");

        raw_txn.commit();

        test
    }

    /// Commits the input, then checks that a revert would bring the accounts trie back to the old state.
    /// This keeps the commit part and returns the result of the commit.
    pub fn commit_and_test(
        &self,
        transactions: &[Transaction],
        inherents: &[Inherent],
        block_state: &BlockState,
        block_logger: &mut BlockLogger,
    ) -> Result<Receipts, AccountsError> {
        self.commit_revert(transactions, inherents, block_state, block_logger, true)
    }

    /// Commits and reverts the input, then checks that the accounts trie is back to the old state.
    /// This doesn't change the state of the accounts. Neither commit nor revert are allowed to fail.
    pub fn test(
        &self,
        transactions: &[Transaction],
        inherents: &[Inherent],
        block_state: &BlockState,
    ) -> Receipts {
        self.commit_revert(
            transactions,
            inherents,
            block_state,
            &mut BlockLogger::empty(),
            false,
        )
        .expect("Failed to commit transactions and inherents")
    }

    fn commit_revert(
        &self,
        transactions: &[Transaction],
        inherents: &[Inherent],
        block_state: &BlockState,
        block_logger: &mut BlockLogger,
        keep_commit: bool,
    ) -> Result<Receipts, AccountsError> {
        let mut raw_txn = self.accounts.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw_txn).into();

        let initial_root_hash = self.accounts.get_root_hash_assert(Some(&txn));

        let receipts =
            self.accounts
                .commit(&mut txn, transactions, inherents, block_state, block_logger)?;

        // Potentially keep the commit.
        if keep_commit {
            raw_txn.commit();
            raw_txn = self.accounts.env.write_transaction();
            txn = (&mut raw_txn).into();
        }

        // We only check whether the revert is consistent.
        // We do not do any checks on the intermediate state.
        let mut rev_block_logger = BlockLogger::empty_reverted();
        self.accounts
            .revert(
                &mut txn,
                transactions,
                inherents,
                block_state,
                receipts.clone().into(),
                &mut rev_block_logger,
            )
            .expect("Failed to revert transactions and inherents");

        let current_root_hash = self.accounts.get_root_hash_assert(Some(&txn));

        assert_eq!(initial_root_hash, current_root_hash);
        assert_revert_logs_mirror_commit(block_logger.clone(), rev_block_logger);

        Ok(receipts)
    }

    pub fn test_create_new_contract<A: AccountTransactionInteraction + Clone + Eq + Debug>(
        &self,
        transaction: &Transaction,
        initial_balance: Coin,
        block_state: &BlockState,
        tx_logger: &mut TransactionLog,
        keep_commit: bool,
    ) -> Result<Account, AccountError> {
        let mut raw_txn = self.accounts.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw_txn).into();
        let initial_root_hash = self.accounts.get_root_hash_assert(Some(&txn));

        let data_store = DataStore::new(&self.accounts.tree, &transaction.recipient);
        let mut account = A::create_new_contract(
            transaction,
            initial_balance,
            block_state,
            data_store.write(&mut txn),
            tx_logger,
        )?;

        // Potentially keep the commit.
        let intermediate_account_state = account.clone();
        if keep_commit {
            raw_txn.commit();
            raw_txn = self.accounts.env.write_transaction();
            txn = (&mut raw_txn).into();
        };

        let mut revert_logger = TransactionLog::empty();
        account.revert_new_contract(
            transaction,
            block_state,
            data_store.write(&mut txn),
            &mut revert_logger,
        )?;

        revert_logger.rev_log();

        let current_root_hash = self.accounts.get_root_hash_assert(Some(&txn));
        assert_eq!(
            initial_root_hash, current_root_hash,
            "Revert should reset the accounts root hash"
        );
        assert_eq!(
            &revert_logger, tx_logger,
            "Logs for committing and reverting should be the same"
        );

        Ok(intermediate_account_state)
    }
}

impl Deref for TestCommitRevert {
    type Target = Accounts;

    fn deref(&self) -> &Self::Target {
        &self.accounts
    }
}

/// Asserts that reverting a block logged exactly what committing it did, in reverse order.
fn assert_revert_logs_mirror_commit(committed: BlockLogger, reverted: BlockLogger) {
    match (committed.build(0), reverted.build(0)) {
        (
            BlockLog::AppliedBlock {
                inherent_logs,
                tx_logs,
                ..
            },
            BlockLog::RevertedBlock {
                inherent_logs: mut rev_inherent_logs,
                tx_logs: rev_tx_logs,
                ..
            },
        ) => {
            rev_inherent_logs.reverse();
            assert_eq!(
                inherent_logs, rev_inherent_logs,
                "Inherent logs do not match"
            );
            assert_eq!(
                tx_logs,
                rev_tx_logs
                    .into_iter()
                    .rev()
                    .map(|mut tx_log| {
                        tx_log.rev_log();
                        tx_log
                    })
                    .collect::<Vec<_>>(),
                "Tx logs logs do not match"
            );
        }
        _ => panic!("Invalid block logs"),
    }
}

/// A block that [`AccountsChain`] applied.
struct AppliedBlock {
    transactions: Vec<Transaction>,
    block_state: BlockState,
    /// The receipts, serialized as the chain store keeps them until the block is reverted.
    revert_info: Vec<u8>,
    logger: BlockLogger,
    /// The accounts-tree root after the block.
    root: Blake2bHash,
}

/// An accounts tree that applies blocks of transactions one after another and reverts them from
/// the top, as a full node does in a rebranch: each block is reverted with the receipts it
/// produced, read back from their serialized form.
///
/// Every revert must restore the accounts-tree root that the tree had before the block, byte for
/// byte, and must log exactly what the block logged. [`Self::replay`] checks the other half of
/// deterministic consensus: a node that applies the same blocks from the same initial state reaches
/// the same root after each of them.
pub struct AccountsChain {
    accounts: Accounts,
    initial_state: Vec<(Address, Account)>,
    initial_oracle_slots: Vec<(Address, Vec<AnyHash>)>,
    initial_root: Blake2bHash,
    blocks: Vec<AppliedBlock>,
}

impl AccountsChain {
    /// A chain at height 0 whose accounts tree holds `initial_state`.
    pub fn new(initial_state: &[(Address, Account)]) -> Self {
        Self::with_oracle_slots(initial_state, &[])
    }

    /// A chain at height 0 whose accounts tree holds `initial_state` and, for each oracle in
    /// `oracle_slots`, the values of its slots.
    pub fn with_oracle_slots(
        initial_state: &[(Address, Account)],
        oracle_slots: &[(Address, Vec<AnyHash>)],
    ) -> Self {
        let accounts = TestCommitRevert::with_initial_state(initial_state).accounts;
        for (oracle, slots) in oracle_slots {
            put_oracle_slots(&accounts, oracle, slots);
        }
        let initial_root = accounts.get_root_hash_assert(None);
        AccountsChain {
            accounts,
            initial_state: initial_state.to_vec(),
            initial_oracle_slots: oracle_slots.to_vec(),
            initial_root,
            blocks: Vec::new(),
        }
    }

    /// The number of blocks applied and not reverted.
    pub fn height(&self) -> usize {
        self.blocks.len()
    }

    /// The current accounts-tree root.
    pub fn root(&self) -> Blake2bHash {
        self.accounts.get_root_hash_assert(None)
    }

    /// The account at `address`, or a zero basic account if there is none.
    pub fn account(&self, address: &Address) -> Account {
        self.accounts.get_complete(address, None)
    }

    /// The accounts tree, to read from.
    pub fn accounts(&self) -> &Accounts {
        &self.accounts
    }

    /// Applies a block of `transactions` on top of the chain. A block whose transactions the
    /// accounts refuse is invalid: it is not applied, the chain stays where it was, and the error
    /// is returned.
    pub fn push(&mut self, transactions: Vec<Transaction>) -> Result<Receipts, AccountsError> {
        let block_state = BlockState::new(
            self.height() as u32 + 1,
            1_000 * (self.height() as u64 + 1),
            Policy::max_supported_version(),
        );
        let mut logger = BlockLogger::empty();
        let mut raw_txn = self.accounts.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw_txn).into();
        // An invalid block is dropped with its write transaction.
        let receipts =
            self.accounts
                .commit(&mut txn, &transactions, &[], &block_state, &mut logger)?;
        let root = self.accounts.get_root_hash_assert(Some(&txn));
        raw_txn.commit();

        self.blocks.push(AppliedBlock {
            transactions,
            block_state,
            revert_info: RevertInfo::from(receipts.clone()).serialize_to_vec(),
            logger,
            root,
        });
        Ok(receipts)
    }

    /// Reverts the top block and returns its transactions. Panics unless the revert restores the
    /// accounts tree to its root before the block, and logs what the block logged.
    pub fn pop(&mut self) -> Vec<Transaction> {
        let block = self.blocks.pop().expect("there is a block to revert");
        let revert_info = RevertInfo::deserialize_from_vec(&block.revert_info)
            .expect("the stored receipts deserialize");

        let mut logger = BlockLogger::empty_reverted();
        let mut raw_txn = self.accounts.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw_txn).into();
        self.accounts
            .revert(
                &mut txn,
                &block.transactions,
                &[],
                &block.block_state,
                revert_info,
                &mut logger,
            )
            .expect("a block that was applied must revert");
        let root = self.accounts.get_root_hash_assert(Some(&txn));
        raw_txn.commit();

        let expected = self.blocks.last().map_or(&self.initial_root, |b| &b.root);
        assert_eq!(
            &root, expected,
            "reverting block {} must restore the accounts tree byte for byte",
            block.block_state.number,
        );
        assert_revert_logs_mirror_commit(block.logger, logger);
        block.transactions
    }

    /// Applies every block of this chain to a fresh accounts tree that holds the same initial
    /// state, and panics unless each block takes it to the root it took this chain to.
    pub fn replay(&self) {
        let mut fresh =
            AccountsChain::with_oracle_slots(&self.initial_state, &self.initial_oracle_slots);
        assert_eq!(fresh.initial_root, self.initial_root);
        for block in &self.blocks {
            fresh
                .push(block.transactions.clone())
                .expect("a block this chain applied applies to a fresh node");
            assert_eq!(
                fresh.root(),
                block.root,
                "a fresh node reaches another root after block {}",
                block.block_state.number,
            );
        }
    }
}
