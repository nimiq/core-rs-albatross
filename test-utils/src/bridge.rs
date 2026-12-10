//! Bridge and oracle transactions for tests against a real chain: contract creations, the
//! relayer's oracle updates, locks, and the releases that targets sign.
//!
//! The bridge reads its burn records with a little-endian fixed-offset program (see
//! [`chain_config`]). Keys are fixed rather than generated, so every run builds the same
//! transactions.

use nimiq_account::{Accounts, OracleContract, OracleContractStore};
use nimiq_block::Block;
use nimiq_blockchain_interface::{AbstractBlockchain, PushResult};
use nimiq_database::traits::{Database, WriteTransaction};
use nimiq_genesis::NetworkId;
use nimiq_hash::{Blake2bHash, Blake2bHasher, HashOutput, Hasher};
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_primitives::{
    account::AccountType,
    coin::Coin,
    key_nibbles::KeyNibbles,
    policy::{upgrades, Policy},
};
use nimiq_serde::{Deserialize, Serialize};
use nimiq_transaction::{
    account::{
        bridge_contract::{EvmLock, LockError, OutgoingBridgeTransactionData},
        htlc_contract::{AnyHash, AnyHash32, AnyHash64, HashType},
        oracle_contract::IncomingOracleTransactionData,
    },
    bridge_contract::{
        AddressFormat, AnyMerkleProof, ChainConfig, Endianness, OutgoingTransaction, ValidationOp,
        ValidationProgram,
    },
    SignatureProof, Transaction,
};
use nimiq_transaction_builder::TransactionBuilder;
use nimiq_trie::WriteTransactionProxy;
use nimiq_utils::merkle::MerklePath;

use crate::{block_production::TemporaryBlockProducer, blockchain::REWARD_KEY};

pub const SOURCE_CHAIN_ID: u32 = 1;
pub const BRIDGE_DEPOSIT: u64 = 10_000;
pub const BURN_BLOCK_HEIGHT: u32 = 42;
/// The contract on the source chain whose records the bridge releases.
pub const SOURCE_CONTRACT: [u8; 20] = [0x5Cu8; 20];

/// The oracle owner. Fixed rather than generated so every run builds the same transactions.
pub const ORACLE_OWNER_KEY: &str =
    "9d5bd02379e7e45cf515c788048f5cf3c454ffabd3e83bd1d7667716c325c3c0";
/// The burn target, which signs its release. The fee comes out of the burned amount, so the key
/// needs no funds.
pub const TARGET_KEY: &str = "0f0e0d0c0b0a09080706050403020100ffeeddccbbaa99887766554433221100";

pub fn key(hex_key: &str) -> KeyPair {
    KeyPair::from(PrivateKey::deserialize_from_vec(&hex::decode(hex_key).unwrap()).unwrap())
}

/// The genesis account that funds everything: contract deposits, locks and the relayer's updates.
pub fn funds() -> KeyPair {
    key(REWARD_KEY)
}

pub fn funds_address() -> Address {
    Address::from(&funds().public)
}

/// Little-endian fixed-offset program: target_address [0..20], amount [20..28],
/// target_nonce [28..36], burn_block_height [36..40], target_chain_id [40..44],
/// source_contract [44..64], bridge_address [64..84].
pub fn chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: SOURCE_CHAIN_ID,
        hash_function: AnyHash::Blake2b(AnyHash32::default()),
        address_format: AddressFormat::Nimiq,
        endianness: Endianness::LittleEndian,
        block_time: std::time::Duration::from_secs(60),
        validation_program: ValidationProgram::new(vec![
            ValidationOp::PushConst(0),
            ValidationOp::LoadAddress,
            ValidationOp::Store("target_address".to_string()),
            ValidationOp::PushConst(20),
            ValidationOp::LoadU64(Endianness::LittleEndian),
            ValidationOp::Store("amount".to_string()),
            ValidationOp::PushConst(28),
            ValidationOp::LoadU64(Endianness::LittleEndian),
            ValidationOp::Store("target_nonce".to_string()),
            ValidationOp::PushConst(36),
            ValidationOp::LoadU32(Endianness::LittleEndian),
            ValidationOp::Store("burn_block_height".to_string()),
            ValidationOp::PushConst(40),
            ValidationOp::LoadU32(Endianness::LittleEndian),
            ValidationOp::Store("target_chain_id".to_string()),
            ValidationOp::PushConst(44),
            ValidationOp::LoadAddress,
            ValidationOp::Store("source_contract".to_string()),
            ValidationOp::PushConst(64),
            ValidationOp::LoadAddress,
            ValidationOp::Store("bridge_address".to_string()),
        ]),
        max_proof_depth: 64,
        source_contract: SOURCE_CONTRACT.to_vec(),
    }
}

/// [`chain_config`] for an EVM source chain, whose bridge takes only locks that its
/// `SOURCE_CONTRACT` can mint.
pub fn evm_chain_config() -> ChainConfig {
    ChainConfig {
        address_format: AddressFormat::Ethereum,
        ..chain_config()
    }
}

/// The `recipient_data` of a lock to an EVM chain: see [`EvmLock`].
pub fn evm_lock_data(
    nonce: u64,
    destination: [u8; 20],
    chain_id: u64,
    evm_bridge: [u8; 20],
) -> Vec<u8> {
    EvmLock {
        nonce,
        destination,
        chain_id,
        evm_bridge,
    }
    .to_bytes()
    .to_vec()
}

/// The lock that `SOURCE_CONTRACT` mints to `destination` as its first.
pub fn mintable_evm_lock(destination: [u8; 20]) -> Vec<u8> {
    evm_lock_data(1, destination, SOURCE_CHAIN_ID.into(), SOURCE_CONTRACT)
}

/// Locks to `destination` that `SOURCE_CONTRACT` never mints: what is wrong with each, its data,
/// and why a bridge for [`evm_chain_config`] refuses it.
pub fn unmintable_evm_locks(destination: [u8; 20]) -> Vec<(&'static str, Vec<u8>, LockError)> {
    let mintable = mintable_evm_lock(destination);
    let chain_id = u64::from(SOURCE_CHAIN_ID);
    let wrong_chain = |chain_id| LockError::WrongChain {
        chain_id,
        expected: SOURCE_CHAIN_ID,
    };
    vec![
        ("no data", vec![], LockError::WrongLength(0)),
        (
            "one byte short",
            mintable[..EvmLock::SIZE - 1].to_vec(),
            LockError::WrongLength(EvmLock::SIZE - 1),
        ),
        (
            "one byte long",
            [&mintable[..], &[0]].concat(),
            LockError::WrongLength(EvmLock::SIZE + 1),
        ),
        (
            "nonce 0",
            evm_lock_data(0, destination, chain_id, SOURCE_CONTRACT),
            LockError::ZeroNonce,
        ),
        (
            "zero destination",
            evm_lock_data(1, [0; 20], chain_id, SOURCE_CONTRACT),
            LockError::ZeroDestination,
        ),
        (
            "another chain",
            evm_lock_data(1, destination, chain_id + 1, SOURCE_CONTRACT),
            wrong_chain(chain_id + 1),
        ),
        (
            "the bridge's chain id plus 2^32",
            evm_lock_data(1, destination, chain_id + (1 << 32), SOURCE_CONTRACT),
            wrong_chain(chain_id + (1 << 32)),
        ),
        (
            "another EVM bridge",
            evm_lock_data(1, destination, chain_id, [0xEE; 20]),
            LockError::WrongBridge {
                evm_bridge: hex::encode([0xEE; 20]),
                expected: hex::encode(SOURCE_CONTRACT),
            },
        ),
    ]
}

/// A burn record from `SOURCE_CONTRACT`, releasable by the bridge at `bridge`.
pub fn burn_data(bridge: &Address, target: &Address, amount: u64, nonce: u64) -> Vec<u8> {
    let mut data = Vec::with_capacity(84);
    data.extend_from_slice(target.as_bytes());
    data.extend_from_slice(&amount.to_le_bytes());
    data.extend_from_slice(&nonce.to_le_bytes());
    data.extend_from_slice(&BURN_BLOCK_HEIGHT.to_le_bytes());
    data.extend_from_slice(&SOURCE_CHAIN_ID.to_le_bytes());
    data.extend_from_slice(&SOURCE_CONTRACT);
    data.extend_from_slice(bridge.as_bytes());
    data
}

pub fn blake2b(data: &[u8]) -> AnyHash {
    let hash = Blake2bHasher::default().digest(data);
    AnyHash::Blake2b(AnyHash32::from(
        <[u8; 32]>::try_from(hash.as_bytes()).unwrap(),
    ))
}

/// The record-tree leaf of a burn record, `blake2b(blake2b(record))`.
pub fn record_leaf(record: &[u8]) -> AnyHash {
    blake2b(blake2b(record).as_bytes())
}

/// The deposit an oracle with `hash_count` slots must make.
pub fn oracle_deposit(hash_count: u16) -> u64 {
    u64::from(hash_count) * Policy::ORACLE_SLOT_DEPOSIT
}

pub fn create_oracle_tx(
    owner: &KeyPair,
    hash_count: u16,
    validity_start_height: u32,
) -> Transaction {
    TransactionBuilder::new_create_oracle(
        &funds(),
        Address::from(&owner.public),
        hash_count,
        HashType::Blake2b,
        Coin::from_u64_unchecked(oracle_deposit(hash_count)),
        Coin::ZERO,
        validity_start_height,
        NetworkId::UnitAlbatross,
    )
    .expect("a valid oracle creation")
}

pub fn create_bridge_tx(
    owner: &KeyPair,
    oracle: &Address,
    validity_start_height: u32,
) -> Transaction {
    create_bridge_tx_with_config(owner, oracle, chain_config(), validity_start_height)
}

/// Like [`create_bridge_tx`], with `chain_config` instead of [`chain_config`].
pub fn create_bridge_tx_with_config(
    owner: &KeyPair,
    oracle: &Address,
    chain_config: ChainConfig,
    validity_start_height: u32,
) -> Transaction {
    TransactionBuilder::new_create_bridge(
        &funds(),
        Address::from(&owner.public),
        oracle.clone(),
        SOURCE_CHAIN_ID,
        chain_config,
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        Coin::ZERO,
        validity_start_height,
        NetworkId::UnitAlbatross,
    )
    .expect("a valid bridge creation")
}

/// An oracle `Update` as the relayer submits it: the relayer's own account is the sender and pays
/// the fee, the owner authorizes the hashes with a signature carried inside the data. (A
/// self-addressed oracle→oracle transaction, which the account-layer tests use, is refused by
/// `Transaction::verify` at the block level: sender and recipient may not coincide.)
pub fn oracle_update_tx(
    oracle: &Address,
    owner: &KeyPair,
    hashes: Vec<AnyHash>,
    validity_start_height: u32,
) -> Transaction {
    oracle_update_tx_with_fee(oracle, owner, hashes, 0, validity_start_height)
}

/// Like [`oracle_update_tx`], with the relayer paying `fee`. The relayer pays it also when the
/// oracle refuses the update, as the sender of any failed transaction does.
pub fn oracle_update_tx_with_fee(
    oracle: &Address,
    owner: &KeyPair,
    hashes: Vec<AnyHash>,
    fee: u64,
    validity_start_height: u32,
) -> Transaction {
    let relayer = funds();
    let data = IncomingOracleTransactionData::Update {
        hashes,
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_signaling(
        Address::from(&relayer.public),
        AccountType::Basic,
        oracle.clone(),
        AccountType::Oracle,
        Coin::from_u64_unchecked(fee),
        data.serialize_to_vec(),
        validity_start_height,
        NetworkId::UnitAlbatross,
    );
    let owner_proof =
        SignatureProof::from_ed25519(owner.public, owner.sign(&tx.serialize_content()));
    tx.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&tx.recipient_data, owner_proof)
            .expect("the owner's signature fits the data");
    tx.proof = SignatureProof::from_ed25519(relayer.public, relayer.sign(&tx.serialize_content()))
        .serialize_to_vec();
    tx
}

/// A user locking NIM into the bridge: a plain transfer whose recipient is the bridge contract.
pub fn lock_tx(bridge: &Address, amount: u64, validity_start_height: u32) -> Transaction {
    lock_tx_with_data(bridge, amount, 0, vec![], validity_start_height)
}

/// Like [`lock_tx`], carrying `data` and paying `fee`.
pub fn lock_tx_with_data(
    bridge: &Address,
    amount: u64,
    fee: u64,
    data: Vec<u8>,
    validity_start_height: u32,
) -> Transaction {
    let sender = funds();
    let mut tx = Transaction::new_extended(
        Address::from(&sender.public),
        AccountType::Basic,
        vec![],
        bridge.clone(),
        AccountType::Bridge,
        data,
        Coin::from_u64_unchecked(amount),
        Coin::from_u64_unchecked(fee),
        validity_start_height,
        NetworkId::UnitAlbatross,
    );
    tx.proof = SignatureProof::from_ed25519(sender.public, sender.sign(&tx.serialize_content()))
        .serialize_to_vec();
    tx
}

/// A Blake2b Merkle path from `(sibling, sibling_is_left)` nodes, leaf first.
pub fn blake2b_path(nodes: &[(AnyHash, bool)]) -> MerklePath<Blake2bHash> {
    let (siblings, left) = nodes
        .iter()
        .map(|(hash, left)| {
            let bytes = <[u8; 32]>::try_from(hash.as_bytes()).unwrap();
            (Blake2bHash::from(bytes), *left)
        })
        .unzip();
    MerklePath::from_sibling_hashes(siblings, left)
}

/// The proof of a burn whose single-leaf tree root was written to an oracle slot for the first
/// time, extended by the values written to that slot since: the slot's zero hash on the left, then
/// one right sibling per rotation.
pub fn burn_proof(
    burn: Vec<u8>,
    oracle_state_index: u64,
    rotations: &[AnyHash],
) -> OutgoingTransaction {
    let zero = AnyHash::Blake2b(AnyHash32::default());
    let nodes: Vec<(AnyHash, bool)> = std::iter::once((zero, true))
        .chain(rotations.iter().map(|value| (value.clone(), false)))
        .collect();
    OutgoingTransaction {
        burn_transaction_data: burn,
        merkle_proof: AnyMerkleProof::Blake2bPath(blake2b_path(&nodes)),
        oracle_state_index,
    }
}

/// A release carrying `burn_proof`, signed by `signer`, without a fee.
pub fn release_tx(
    bridge: &Address,
    target: &Address,
    amount: u64,
    burn_proof: OutgoingTransaction,
    signer: &KeyPair,
    validity_start_height: u32,
) -> Transaction {
    release_tx_with_fee(
        bridge,
        target,
        amount,
        0,
        burn_proof,
        signer,
        validity_start_height,
    )
}

/// A release paying `value` to `target` and `fee` to the block reward, carrying `burn_proof` and
/// signed by `signer`. It is valid only if `value + fee` is the burned amount.
pub fn release_tx_with_fee(
    bridge: &Address,
    target: &Address,
    value: u64,
    fee: u64,
    burn_proof: OutgoingTransaction,
    signer: &KeyPair,
    validity_start_height: u32,
) -> Transaction {
    let mut bridge_data = OutgoingBridgeTransactionData {
        burn_proof,
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_extended(
        bridge.clone(),
        AccountType::Bridge,
        bridge_data.serialize_to_vec(),
        target.clone(),
        AccountType::Basic,
        vec![],
        Coin::from_u64_unchecked(value),
        Coin::from_u64_unchecked(fee),
        validity_start_height,
        NetworkId::UnitAlbatross,
    );
    bridge_data.set_signature(SignatureProof::from_ed25519(
        signer.public,
        signer.sign(&tx.serialize_content()),
    ));
    tx.sender_data = bridge_data.serialize_to_vec();
    tx
}

/// A chain on protocol v3 that has an oracle owned by [`ORACLE_OWNER_KEY`] and a bridge on top of
/// it, both funded from [`funds`].
pub struct BridgeChain {
    pub node: TemporaryBlockProducer,
    pub owner: KeyPair,
    pub oracle: Address,
    pub bridge: Address,
    /// Validity start height shared by the transactions this chain builds, dated ahead so that
    /// they stay valid for the whole test.
    pub validity_start_height: u32,
}

impl BridgeChain {
    /// Creates the oracle, with `hash_count` slots, and then the bridge, one block each.
    pub fn new(hash_count: u16) -> Self {
        Self::with_chain_config(hash_count, chain_config())
    }

    /// Like [`Self::new`], with a bridge for `chain_config` instead of [`chain_config`].
    pub fn with_chain_config(hash_count: u16, chain_config: ChainConfig) -> Self {
        let node = TemporaryBlockProducer::new_with_protocol_version(
            upgrades::v3::BRIDGE_ORACLE_CONTRACTS,
        );
        let validity_start_height = node.blockchain.read().block_number() + 16;
        let owner = key(ORACLE_OWNER_KEY);

        let create_oracle = create_oracle_tx(&owner, hash_count, validity_start_height);
        let oracle = create_oracle.recipient.clone();
        let create_bridge =
            create_bridge_tx_with_config(&owner, &oracle, chain_config, validity_start_height);
        let bridge = create_bridge.recipient.clone();

        let chain = BridgeChain {
            node,
            owner,
            oracle,
            bridge,
            validity_start_height,
        };
        chain.push_block(vec![create_oracle]);
        chain.push_block(vec![create_bridge]);
        chain
    }

    /// A burn of `amount` luna to `target` with `nonce`, releasable by this chain's bridge.
    pub fn burn(&self, target: &Address, amount: u64, nonce: u64) -> Vec<u8> {
        burn_data(&self.bridge, target, amount, nonce)
    }

    /// The relayer's update writing `hashes` to the oracle.
    pub fn update(&self, hashes: Vec<AnyHash>) -> Transaction {
        oracle_update_tx(
            &self.oracle,
            &self.owner,
            hashes,
            self.validity_start_height,
        )
    }

    /// A release of `burn`, of `amount` luna to the address of `target`, proven against oracle
    /// index `oracle_state_index` as written for the first time and rotated by `rotations` since,
    /// with the whole amount paid out as value.
    pub fn release(
        &self,
        target: &KeyPair,
        amount: u64,
        burn: Vec<u8>,
        oracle_state_index: u64,
        rotations: &[AnyHash],
    ) -> Transaction {
        self.release_with_fee(target, amount, 0, burn, oracle_state_index, rotations)
    }

    /// Like [`Self::release`], with `fee` of the burned `amount` going to the block reward.
    pub fn release_with_fee(
        &self,
        target: &KeyPair,
        amount: u64,
        fee: u64,
        burn: Vec<u8>,
        oracle_state_index: u64,
        rotations: &[AnyHash],
    ) -> Transaction {
        release_tx_with_fee(
            &self.bridge,
            &Address::from(&target.public),
            amount - fee,
            fee,
            burn_proof(burn, oracle_state_index, rotations),
            target,
            self.validity_start_height,
        )
    }

    /// A user locking `amount` luna into the bridge.
    pub fn lock(&self, amount: u64) -> Transaction {
        lock_tx(&self.bridge, amount, self.validity_start_height)
    }

    /// Produces the next micro block from `transactions`, as a validator does, without applying it.
    pub fn produce_block(&self, transactions: Vec<Transaction>) -> Block {
        let block = self
            .node
            .next_block_no_push_with_txs(vec![], false, transactions);
        assert!(block.is_micro(), "the test must not cross a macro block");
        block
    }

    /// Produces the next micro block from `transactions` and applies it.
    pub fn push_block(&self, transactions: Vec<Transaction>) -> Block {
        let block = self.produce_block(transactions);
        assert_eq!(self.node.push(block.clone()), Ok(PushResult::Extended));
        block
    }

    /// A node that follows this chain from genesis by block diffs, as live sync does after a reset,
    /// and has received one chunk of the accounts tree, which ends at a key `is_end` accepts. The
    /// chunk must include the bridge's account.
    pub fn syncing_node(&self, is_end: impl Fn(&KeyNibbles) -> bool) -> TemporaryBlockProducer {
        let node = TemporaryBlockProducer::new_with_protocol_version(
            upgrades::v3::BRIDGE_ORACLE_CONTRACTS,
        );
        {
            let blockchain = node.blockchain.read();
            let mut txn = blockchain.write_transaction();
            blockchain
                .state
                .accounts
                .reinitialize_as_incomplete(&mut (&mut txn).into());
            txn.commit();
        }

        let mut chunk = (1..=1_000)
            .map(|limit| self.node.get_chunk(KeyNibbles::ROOT, limit))
            .find(|chunk| chunk.chunk.end_key.as_ref().is_some_and(&is_end));
        assert!(chunk.is_some(), "no chunk ends at an accepted key");

        let start = node.blockchain.read().block_number() + 1;
        let head = self.node.blockchain.read().block_number();
        for number in start..=head {
            let (block, diff) = {
                let leader = self.node.blockchain.read();
                let block = leader.chain_store.get_block_at(number, true, None).unwrap();
                let diff = leader
                    .chain_store
                    .get_accounts_diff(&block.hash(), None)
                    .unwrap();
                (block, diff)
            };
            let chunks = if number == head {
                vec![chunk.take().unwrap()]
            } else {
                vec![]
            };
            let (pushed, chunks_pushed) = node.push_with_chunks(block, diff, chunks).unwrap();
            assert_eq!(pushed, PushResult::Extended);
            chunks_pushed.unwrap();
        }

        assert!(!node.blockchain.read().state.accounts.is_complete(None));
        assert!(node
            .blockchain
            .read()
            .get_account_if_complete(&self.bridge)
            .is_some());
        node
    }

    /// The balance of `address`, in luna.
    pub fn luna(&self, address: &Address) -> u64 {
        self.node
            .blockchain
            .read()
            .get_account_if_complete(address)
            .map_or(0, |account| u64::from(account.balance()))
    }
}

/// A hash of `algorithm` that hashes nothing: its bytes repeat `bytes`, which must not be empty, to
/// the algorithm's length, so `any_hash(algorithm, &[0])` is `algorithm.zero()`.
pub fn any_hash(algorithm: HashType, bytes: &[u8]) -> AnyHash {
    fn repeat<const N: usize>(bytes: &[u8]) -> [u8; N] {
        std::array::from_fn(|i| bytes[i % bytes.len()])
    }
    match algorithm {
        HashType::Blake2b => AnyHash::Blake2b(AnyHash32(repeat(bytes))),
        HashType::Sha256 => AnyHash::Sha256(AnyHash32(repeat(bytes))),
        HashType::Sha512 => AnyHash::Sha512(AnyHash64(repeat(bytes))),
        HashType::Keccak256 => AnyHash::Keccak256(AnyHash32(repeat(bytes))),
    }
}

/// An oracle's ring buffer computed from the values written to it alone. Every slot starts at the
/// zero hash, and writing `value` at global index `i` replaces slot `i mod hash_count` with
/// `H(slot || value)`. `H` is `AnyHash::digest`, which the contract uses too, so the model checks
/// the ring's structure, not the hash function.
#[derive(Clone, Debug)]
pub struct OracleRing {
    pub hash_count: u16,
    pub algorithm: HashType,
    /// `written[i]` is the value written at global index `i`.
    pub written: Vec<AnyHash>,
}

impl OracleRing {
    /// A ring of `hash_count` slots that nothing was written to yet.
    pub fn new(hash_count: u16, algorithm: HashType) -> Self {
        assert!(hash_count > 0);
        OracleRing {
            hash_count,
            algorithm,
            written: Vec::new(),
        }
    }

    /// Writes `values` at the next indices and returns the index of the first one.
    pub fn write(&mut self, values: impl IntoIterator<Item = AnyHash>) -> u64 {
        let first = self.written.len() as u64;
        self.written.extend(values);
        first
    }

    /// The latest index written, if any.
    pub fn latest_index(&self) -> Option<u64> {
        (self.written.len() as u64).checked_sub(1)
    }

    /// The slot that `index` is written to.
    pub fn slot(&self, index: u64) -> u64 {
        index % u64::from(self.hash_count)
    }

    /// The value of every slot, the zero hash for one never written.
    pub fn slots(&self) -> Vec<AnyHash> {
        let mut slots = vec![self.algorithm.zero(); self.hash_count as usize];
        for (index, value) in self.written.iter().enumerate() {
            let slot = self.slot(index as u64) as usize;
            slots[slot] = slots[slot].digest(value);
        }
        slots
    }

    /// The value of the slot of `index` just before `index` was written: the zero hash on the
    /// slot's first use, else the fold of every earlier value written to it.
    pub fn slot_before(&self, index: u64) -> AnyHash {
        (self.slot(index)..index)
            .step_by(self.hash_count as usize)
            .fold(self.algorithm.zero(), |slot, i| {
                slot.digest(&self.written[i as usize])
            })
    }

    /// The buffer levels of a proof for the value written at `index`, as `(sibling,
    /// sibling_is_left)`: the value it overwrote on the left, then every value written to its slot
    /// since on the right.
    pub fn buffer_levels(&self, index: u64) -> Vec<(AnyHash, bool)> {
        let mut levels = vec![(self.slot_before(index), true)];
        levels.extend(
            self.written
                .iter()
                .skip(index as usize + self.hash_count as usize)
                .step_by(self.hash_count as usize)
                .map(|value| (value.clone(), false)),
        );
        levels
    }

    /// The current value of the slot of `index`, which a proof for `index` must end in.
    pub fn slot_value(&self, index: u64) -> AnyHash {
        self.slots()[self.slot(index) as usize].clone()
    }

    /// The deposit of an oracle of this ring's size.
    pub fn deposit(&self) -> u64 {
        oracle_deposit(self.hash_count)
    }

    /// An oracle contract in this state, owned by `owner` and holding its deposit. Its slots are
    /// [`Self::slots`], which [`put_oracle_slots`] seeds into an accounts tree.
    pub fn contract(&self, owner: &Address) -> OracleContract {
        OracleContract {
            owner: owner.clone(),
            balance: Coin::from_u64_unchecked(self.deposit()),
            hash_count: self.hash_count,
            hash_algorithm: self.algorithm,
            latest_index: self.latest_index(),
        }
    }

    /// Panics unless `oracle`, the oracle at `address` in `accounts`, holds this ring.
    pub fn assert_held_by(&self, accounts: &Accounts, address: &Address, oracle: &OracleContract) {
        assert_eq!(oracle.hash_count, self.hash_count);
        assert_eq!(oracle.hash_algorithm, self.algorithm);
        assert_eq!(
            oracle.latest_index,
            self.latest_index(),
            "the oracle's latest index"
        );
        assert_eq!(
            oracle_slots(accounts, address, oracle),
            self.slots(),
            "the oracle's slots"
        );
    }
}

/// Seeds `slots` into the data store of the oracle at `oracle`, as the contract stores them: a
/// zero hash has no leaf.
pub fn put_oracle_slots(accounts: &Accounts, oracle: &Address, slots: &[AnyHash]) {
    let mut raw_txn = accounts.env.write_transaction();
    let mut txn: WriteTransactionProxy = (&mut raw_txn).into();
    for (slot, value) in slots.iter().enumerate() {
        if *value != value.zero_of_same_type() {
            let key = OracleContractStore::global_slot_key(oracle, slot as u16);
            accounts.tree.put(&mut txn, &key, value).unwrap();
        }
    }
    accounts.tree.update_root(&mut txn).unwrap();
    raw_txn.commit();
}

/// The values of all slots of `oracle`, the oracle at `address`.
pub fn oracle_slots(
    accounts: &Accounts,
    address: &Address,
    oracle: &OracleContract,
) -> Vec<AnyHash> {
    let txn = accounts.env.read_transaction();
    let data_store = accounts.data_store(address);
    let data_store = data_store.read(&txn);
    (0..oracle.hash_count)
        .map(|slot| oracle.slot(&data_store, slot).expect("complete tree"))
        .collect()
}
