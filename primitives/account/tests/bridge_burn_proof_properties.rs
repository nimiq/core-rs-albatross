//! Property tests of burn proofs: one `MerklePath` from a burn record's leaf through the relayer's
//! record tree and through the buffer levels of an oracle slot, ending in the slot's current value.
//!
//! - A path validates only for its own leaf and slot. Every record of a random tree proves
//!   through the tree and the buffer levels of a random oracle history, and every other record,
//!   every single-node change, every prefix, a longer path and the same nodes in another
//!   algorithm are refused. An index validates exactly when its slot holds the value the path
//!   ends in, and the children of an inner node cannot pass as a record.
//! - A single-record tree's root is the double-hashed leaf, so its path holds only buffer levels.
//! - Malformed paths never panic: random paths of up to 255 nodes, and byte-level edits of an
//!   honest proof carried through the whole release path, which pays only for the proven record.
//!
//! The expected tree and buffer levels are computed from the written values alone (`OracleRing`).
//! Their nodes are hashed with `AnyHash::digest`, as the oracle's are, so these tests check the
//! structure of the tree and of the buffer levels, not the hash function. Records are hashed with
//! each algorithm a bridge accepts.

use std::collections::BTreeSet;

use nimiq_account::{Account, BridgeContract, BurnProofError, OperationReceipt};
use nimiq_hash::{
    Blake2bHash, Blake2bHasher, Hasher, Keccak256Hash, Keccak256Hasher, Sha256Hash, Sha256Hasher,
};
use nimiq_keys::Address;
use nimiq_primitives::coin::Coin;
use nimiq_serde::{Deserialize, Serialize};
use nimiq_test_utils::{
    accounts_revert::AccountsChain,
    bridge::{
        any_hash, burn_data, chain_config, key, release_tx_with_fee, OracleRing, SOURCE_CHAIN_ID,
        TARGET_KEY,
    },
};
use nimiq_transaction::{
    account::htlc_contract::{AnyHash, HashType},
    bridge_contract::{AnyMerkleProof, ChainConfig, OutgoingTransaction},
};
use nimiq_utils::merkle::MerklePath;
use proptest::{
    collection::{btree_set, vec},
    option,
    prelude::*,
    sample::{select, Index},
};

const ORACLE: Address = Address([0x0E; 20]);
const BRIDGE: Address = Address([0x0B; 20]);
const BRIDGE_FUNDS: u64 = 1_000_000;
const AMOUNT: u64 = 5_000;
/// Values written to the oracle, other than the root of the tree proven against, are made from
/// seeds below this, so that values repeat.
const SEEDS: u8 = 4;

/// The algorithms a bridge hashes records with.
const ALGORITHMS: [HashType; 3] = [HashType::Blake2b, HashType::Sha256, HashType::Keccak256];

fn hash(algorithm: HashType, data: &[u8]) -> AnyHash {
    match algorithm {
        HashType::Blake2b => AnyHash::from(Blake2bHasher::default().digest(data)),
        HashType::Sha256 => AnyHash::from(Sha256Hasher::default().digest(data)),
        HashType::Keccak256 => AnyHash::from(Keccak256Hasher::default().digest(data)),
        HashType::Sha512 => unreachable!("a bridge does not hash records with Sha512"),
    }
}

/// A record's leaf: the record hashed twice.
fn leaf(algorithm: HashType, record: &[u8]) -> AnyHash {
    hash(algorithm, hash(algorithm, record).as_bytes())
}

/// The root of a record tree over `leaves`: an inner node is `H(left || right)`, and a tree splits
/// after its first `ceil(len / 2)` leaves. A bridge accepts any shape; this is one.
fn tree_root(leaves: &[AnyHash]) -> AnyHash {
    if leaves.len() == 1 {
        return leaves[0].clone();
    }
    let mid = leaves.len().div_ceil(2);
    tree_root(&leaves[..mid]).digest(&tree_root(&leaves[mid..]))
}

/// The tree levels of leaf `k`'s path as `(sibling, sibling_is_left)`, leaf first.
fn tree_levels(leaves: &[AnyHash], k: usize) -> Vec<(AnyHash, bool)> {
    if leaves.len() == 1 {
        return Vec::new();
    }
    let mid = leaves.len().div_ceil(2);
    let (mut levels, sibling) = if k < mid {
        (
            tree_levels(&leaves[..mid], k),
            (tree_root(&leaves[mid..]), false),
        )
    } else {
        (
            tree_levels(&leaves[mid..], k - mid),
            (tree_root(&leaves[..mid]), true),
        )
    };
    levels.push(sibling);
    levels
}

/// Every inner node of the tree over `leaves`, as its two children and the tree levels from the
/// node up to the root.
fn inner_nodes(leaves: &[AnyHash]) -> Vec<(AnyHash, AnyHash, Vec<(AnyHash, bool)>)> {
    if leaves.len() == 1 {
        return Vec::new();
    }
    let mid = leaves.len().div_ceil(2);
    let (left, right) = (&leaves[..mid], &leaves[mid..]);
    let below = |half: &[AnyHash], sibling: (AnyHash, bool)| {
        inner_nodes(half)
            .into_iter()
            .map(move |(l, r, mut levels)| {
                levels.push(sibling.clone());
                (l, r, levels)
            })
    };
    let mut nodes = vec![(tree_root(left), tree_root(right), Vec::new())];
    nodes.extend(below(left, (tree_root(right), false)));
    nodes.extend(below(right, (tree_root(left), true)));
    nodes
}

/// Folds `leaf` through `levels`, as a path does.
fn fold(leaf: &AnyHash, levels: &[(AnyHash, bool)]) -> AnyHash {
    levels.iter().fold(leaf.clone(), |node, (sibling, left)| {
        if *left {
            sibling.digest(&node)
        } else {
            node.digest(sibling)
        }
    })
}

/// A Merkle path of `algorithm` through `levels`, whatever algorithm the levels' hashes are in.
fn path(algorithm: HashType, levels: &[(AnyHash, bool)]) -> AnyMerkleProof {
    let left = levels.iter().map(|(_, left)| *left).collect();
    let bytes = levels.iter().map(|(hash, _)| hash.as_bytes());
    match algorithm {
        HashType::Blake2b => AnyMerkleProof::Blake2bPath(MerklePath::from_sibling_hashes(
            bytes.map(Blake2bHash::from).collect(),
            left,
        )),
        HashType::Sha256 => AnyMerkleProof::Sha256Path(MerklePath::from_sibling_hashes(
            bytes.map(Sha256Hash::from).collect(),
            left,
        )),
        HashType::Keccak256 => AnyMerkleProof::Keccak256Path(MerklePath::from_sibling_hashes(
            bytes.map(Keccak256Hash::from).collect(),
            left,
        )),
        HashType::Sha512 => unreachable!(),
    }
}

fn other_than(algorithm: HashType) -> HashType {
    let position = ALGORITHMS.iter().position(|a| *a == algorithm).unwrap();
    ALGORITHMS[(position + 1) % ALGORITHMS.len()]
}

/// A bridge that hashes records with `algorithm`, and reads them as `burn_data` writes them.
fn bridge(algorithm: HashType) -> BridgeContract {
    BridgeContract {
        owner: Address([0x01; 20]),
        oracle_address: ORACLE,
        balance: Coin::from_u64_unchecked(BRIDGE_FUNDS),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: ChainConfig {
            hash_function: algorithm.zero(),
            ..chain_config()
        },
        transaction_count: 0,
    }
}

fn burn_proof(record: &[u8], proof: AnyMerkleProof, index: u64) -> OutgoingTransaction {
    OutgoingTransaction {
        burn_transaction_data: record.to_vec(),
        merkle_proof: proof,
        oracle_state_index: index,
    }
}

/// An oracle history around one record tree: values written before its root, the root, and values
/// written after it, some of which may be the same root again.
#[derive(Clone, Debug)]
struct History {
    algorithm: HashType,
    hash_count: u16,
    before: Vec<u8>,
    /// `None` writes the tree's root again.
    after: Vec<Option<u8>>,
}

impl History {
    /// The oracle after this history with `root` as the tree's root, and the index of the root's
    /// first write.
    fn write(&self, root: &AnyHash) -> (OracleRing, u64) {
        let mut ring = OracleRing::new(self.hash_count, self.algorithm);
        ring.write(
            self.before
                .iter()
                .map(|seed| any_hash(self.algorithm, &[*seed])),
        );
        let index = ring.write([root.clone()]);
        ring.write(self.after.iter().map(|seed| match seed {
            Some(seed) => any_hash(self.algorithm, &[*seed]),
            None => root.clone(),
        }));
        (ring, index)
    }
}

fn history() -> impl Strategy<Value = History> {
    (select(&ALGORITHMS[..]), 1u16..=5).prop_flat_map(|(algorithm, hash_count)| {
        let n = hash_count as usize;
        (
            vec(0..SEEDS, 0..=2 * n + 1),
            vec(option::weighted(0.8, 0..SEEDS), 0..=3 * n + 1),
        )
            .prop_map(move |(before, after)| History {
                algorithm,
                hash_count,
                before,
                after,
            })
    })
}

/// Distinct records of any length, sometimes exactly that of an inner node's two children.
fn records() -> impl Strategy<Value = Vec<Vec<u8>>> {
    let record = prop_oneof![
        4 => vec(any::<u8>(), 1..=96),
        1 => vec(any::<u8>(), 64),
    ];
    btree_set(record, 1..=9).prop_map(|records: BTreeSet<_>| records.into_iter().collect())
}

/// An edit of a serialized proof.
#[derive(Clone, Debug)]
enum Edit {
    Set(Index, u8),
    Insert(Index, u8),
    Remove(Index),
    Truncate(Index),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => (any::<Index>(), any::<u8>()).prop_map(|(at, byte)| Edit::Set(at, byte)),
        1 => (any::<Index>(), any::<u8>()).prop_map(|(at, byte)| Edit::Insert(at, byte)),
        1 => any::<Index>().prop_map(Edit::Remove),
        1 => any::<Index>().prop_map(Edit::Truncate),
    ]
}

fn apply(bytes: &[u8], edits: &[Edit]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    for edit in edits {
        match edit {
            Edit::Insert(at, byte) => bytes.insert(at.index(bytes.len() + 1), *byte),
            _ if bytes.is_empty() => {}
            Edit::Set(at, byte) => {
                let at = at.index(bytes.len());
                bytes[at] = *byte;
            }
            Edit::Remove(at) => {
                bytes.remove(at.index(bytes.len()));
            }
            Edit::Truncate(at) => bytes.truncate(at.index(bytes.len())),
        }
    }
    bytes
}

/// Every record of a tree proves through the tree and the slot's buffer levels, and only its own
/// path, to its own slot, proves it.
fn check_a_path_validates_only_for_its_own_leaf_and_slot(records: &[Vec<u8>], history: &History) {
    let algorithm = history.algorithm;
    let leaves: Vec<AnyHash> = records
        .iter()
        .map(|record| leaf(algorithm, record))
        .collect();
    let (ring, index) = history.write(&tree_root(&leaves));
    let oracle = ring.contract(&Address([0x01; 20]));
    let bridge = bridge(algorithm);
    let verify = |record: &[u8], levels: &[(AnyHash, bool)], at: u64| {
        bridge.verify_burn_proof(
            &oracle,
            &ring.slot_value(at),
            &burn_proof(record, path(algorithm, levels), at),
        )
    };
    // Refused because the path does not end in the value of the slot of `index`.
    let refused = |result: Result<(), BurnProofError>| match result {
        Err(BurnProofError::SlotMismatch(i)) => i == index,
        _ => false,
    };
    let slots = ring.slots();
    let latest = ring.latest_index().unwrap();
    let slot_value = &slots[ring.slot(index) as usize];
    let buffer = ring.buffer_levels(index);
    assert_eq!(
        buffer.len() as u64,
        1 + (latest - index) / u64::from(ring.hash_count),
        "one buffer level, and one more per later write to the slot",
    );

    for (k, record) in records.iter().enumerate() {
        let levels: Vec<_> = tree_levels(&leaves, k)
            .into_iter()
            .chain(buffer.clone())
            .collect();
        assert_eq!(&fold(&leaves[k], &levels), slot_value);
        assert!(
            verify(record, &levels, index).is_ok(),
            "record {k} with its own path"
        );

        for (m, other) in records.iter().enumerate().filter(|(m, _)| *m != k) {
            assert!(
                refused(verify(other, &levels, index)),
                "record {m} with the path of {k}"
            );
        }
        for at in 0..levels.len() {
            let mut flipped = levels.clone();
            flipped[at].1 = !flipped[at].1;
            assert!(
                refused(verify(record, &flipped, index)),
                "node {at} on the other side"
            );

            let mut replaced = levels.clone();
            replaced[at].0 = replaced[at].0.digest(&replaced[at].0);
            assert!(
                refused(verify(record, &replaced, index)),
                "node {at} replaced"
            );

            // Every prefix, the empty path included: in particular a path that stops at the tree's
            // root or at an earlier value of the slot.
            assert!(
                refused(verify(record, &levels[..at], index)),
                "the first {at} nodes"
            );
        }
        let mut longer = levels.clone();
        longer.push((algorithm.zero(), false));
        assert!(refused(verify(record, &longer, index)), "one node more");
        assert!(
            refused(bridge.verify_burn_proof(
                &oracle,
                &ring.slot_value(index),
                &burn_proof(record, path(other_than(algorithm), &levels), index),
            )),
            "the path in another algorithm"
        );

        // An index validates exactly when its slot holds the value the path ends in: an index of
        // the same slot does, and one of another slot only if the same values were written to it.
        for at in 0..=latest + 2 {
            let result = verify(record, &levels, at);
            if at > latest {
                assert!(
                    matches!(result, Err(BurnProofError::UnwrittenIndex(i)) if i == at),
                    "index {at} is not written yet"
                );
            } else if &slots[ring.slot(at) as usize] == slot_value {
                assert!(
                    result.is_ok(),
                    "index {at} of a slot holding the same value"
                );
            } else {
                assert!(
                    matches!(result, Err(BurnProofError::SlotMismatch(i)) if i == at),
                    "index {at} of another slot"
                );
            }
        }
    }

    // The two children of an inner node, as a 64-byte record, with the path from that node: a leaf
    // is hashed twice, so it can never pass as a node.
    for (left, right, levels) in inner_nodes(&leaves) {
        let record = [left.as_bytes(), right.as_bytes()].concat();
        let levels: Vec<_> = levels.into_iter().chain(buffer.clone()).collect();
        assert_eq!(&fold(&left.digest(&right), &levels), slot_value);
        assert!(refused(verify(&record, &levels, index)));
    }
}

/// A single-record tree's root is the record hashed twice, so the record's path holds only the
/// buffer levels of its slot. A root of the record hashed once proves nothing.
fn check_a_single_record_trees_root_is_its_double_hashed_leaf(record: &[u8], history: &History) {
    let algorithm = history.algorithm;
    let consensus_leaf = burn_proof(record, path(algorithm, &[]), 0)
        .extract_burn_transaction_hash(&algorithm.zero())
        .unwrap();
    assert_eq!(consensus_leaf, leaf(algorithm, record));
    assert_eq!(
        tree_root(std::slice::from_ref(&consensus_leaf)),
        consensus_leaf
    );
    assert_eq!(
        path(algorithm, &[])
            .compute_root(consensus_leaf.clone())
            .unwrap(),
        consensus_leaf,
        "an empty path's root is its leaf",
    );

    let bridge = bridge(algorithm);
    let verify = |root: &AnyHash, record: &[u8]| {
        let (ring, index) = history.write(root);
        let proof = burn_proof(record, path(algorithm, &ring.buffer_levels(index)), index);
        bridge.verify_burn_proof(
            &ring.contract(&Address([0x01; 20])),
            &ring.slot_value(index),
            &proof,
        )
    };
    assert!(verify(&consensus_leaf, record).is_ok());
    assert!(matches!(
        verify(&hash(algorithm, record), record),
        Err(BurnProofError::SlotMismatch(_))
    ));
    assert!(matches!(
        verify(&consensus_leaf, &[]),
        Err(BurnProofError::InvalidRecord(_))
    ));
}

/// Random paths of up to 255 nodes, the most a path encodes, in any path algorithm, for any record
/// and any index, against any oracle state: the check never panics and never passes.
fn check_random_paths_never_panic_and_never_verify(
    algorithm: HashType,
    path_algorithm: HashType,
    ring: &OracleRing,
    record: &[u8],
    nodes: Vec<([u8; 32], bool)>,
    index: u64,
) {
    let levels: Vec<_> = nodes
        .into_iter()
        .map(|(bytes, left)| (any_hash(path_algorithm, &bytes), left))
        .collect();
    let result = bridge(algorithm).verify_burn_proof(
        &ring.contract(&Address([0x01; 20])),
        &ring.slot_value(index),
        &burn_proof(record, path(path_algorithm, &levels), index),
    );
    assert!(result.is_err());
}

/// Byte-level edits of an honest burn proof never panic the decoder or the check, and a decoded
/// proof that the target signs pays out only if it proves the honest record. Edits of the signed
/// release's data are refused unless they change nothing.
fn check_edited_proofs_never_panic_and_pay_only_the_proven_record(
    history: &History,
    others: u64,
    position: Index,
    mutants: &[Vec<Edit>],
) {
    let algorithm = history.algorithm;
    let target_key = key(TARGET_KEY);
    let target = Address::from(&target_key.public);
    let record = burn_data(&BRIDGE, &target, AMOUNT, 1);
    // The burn among other burns of the target, at a random position in the tree.
    let mut records: Vec<Vec<u8>> = (2..2 + others)
        .map(|nonce| burn_data(&BRIDGE, &target, AMOUNT, nonce))
        .collect();
    let k = position.index(records.len() + 1);
    records.insert(k, record.clone());
    let leaves: Vec<AnyHash> = records
        .iter()
        .map(|record| leaf(algorithm, record))
        .collect();

    let (ring, index) = history.write(&tree_root(&leaves));
    let oracle = ring.contract(&Address([0x01; 20]));
    let bridge = bridge(algorithm);
    let levels: Vec<_> = tree_levels(&leaves, k)
        .into_iter()
        .chain(ring.buffer_levels(index))
        .collect();
    let honest = burn_proof(&record, path(algorithm, &levels), index);
    let release = |proof: OutgoingTransaction| {
        release_tx_with_fee(&BRIDGE, &target, AMOUNT, 0, proof, &target_key, 1)
    };
    let honest_release = release(honest.clone());

    let mut chain = AccountsChain::with_oracle_slots(
        &[
            (ORACLE, Account::Oracle(oracle.clone())),
            (BRIDGE, Account::Bridge(bridge.clone())),
        ],
        &[(ORACLE, ring.slots())],
    );
    let root = chain.root();

    for edits in mutants {
        let bytes = apply(&honest.serialize_to_vec(), edits);
        if let Ok(decoded) = OutgoingTransaction::deserialize_all(&bytes) {
            let verified = bridge.verify_burn_proof(
                &oracle,
                &ring.slot_value(decoded.oracle_state_index),
                &decoded,
            );
            if verified.is_ok() {
                assert_eq!(
                    decoded.burn_transaction_data, record,
                    "another record verified"
                );
            }

            let result = chain.push(vec![release(decoded)]);
            assert_eq!(result.is_ok(), verified.is_ok(), "{result:?}");
            if result.is_ok() {
                chain.pop();
            }
        }

        let mut edited = honest_release.clone();
        edited.sender_data = apply(&honest_release.sender_data, edits);
        let unchanged = edited.sender_data == honest_release.sender_data;
        assert_eq!(chain.push(vec![edited]).is_ok(), unchanged);
        if unchanged {
            chain.pop();
        }
        assert_eq!(chain.root(), root);
    }

    let receipts = chain
        .push(vec![honest_release])
        .expect("the honest release pays");
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        chain.account(&target).balance(),
        Coin::from_u64_unchecked(AMOUNT)
    );
    chain.pop();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_path_validates_only_for_its_own_leaf_and_slot(
        records in records(),
        history in history(),
    ) {
        check_a_path_validates_only_for_its_own_leaf_and_slot(&records, &history);
    }

    #[test]
    fn a_single_record_trees_root_is_its_double_hashed_leaf(
        record in vec(any::<u8>(), 1..=200),
        history in history(),
    ) {
        check_a_single_record_trees_root_is_its_double_hashed_leaf(&record, &history);
    }

    #[test]
    fn random_paths_never_panic_and_never_verify(
        algorithm in select(&ALGORITHMS[..]),
        path_algorithm in select(&ALGORITHMS[..]),
        hash_count in 1u16..=5,
        written in vec(0..SEEDS, 0..=12),
        record in vec(any::<u8>(), 0..=100),
        nodes in vec((any::<[u8; 32]>(), any::<bool>()), 0..=255),
        index in prop_oneof![0u64..16, any::<u64>()],
    ) {
        let mut ring = OracleRing::new(hash_count, algorithm);
        ring.write(written.iter().map(|seed| any_hash(algorithm, &[*seed])));
        check_random_paths_never_panic_and_never_verify(
            algorithm, path_algorithm, &ring, &record, nodes, index,
        );
    }

    #[test]
    fn edited_proofs_never_panic_and_pay_only_the_proven_record(
        history in history(),
        others in 0u64..=3,
        position in any::<Index>(),
        mutants in vec(vec(edit(), 1..=3), 1..=4),
    ) {
        check_edited_proofs_never_panic_and_pay_only_the_proven_record(
            &history, others, position, &mutants,
        );
    }
}
