use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

use nimiq_block::{Block, MacroBlock};
use nimiq_blockchain_interface::AbstractBlockchain;
use nimiq_consensus::messages::{
    RequestBlocksProof, RequestTransactionsProof, ResponseTransactionsProof,
};
use nimiq_hash::{Blake2bHash, SerializeContent};
use nimiq_network_interface::{network::Network, peer_info::Services};
use nimiq_primitives::policy::Policy;
use nimiq_serde::Serialize;
use tsify::Tsify;
use wasm_bindgen::prelude::*;

/// Inclusion proof for transactions in one block's history tree. All hex strings are unprefixed.
#[derive(serde::Serialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct TransactionsProof {
    /// Height of the proving block.
    block_number: u32,
    /// Blake2b hash of the header, in hex.
    block_hash: String,
    /// Exact bytes hashed to obtain blockHash, in hex.
    header: String,
    /// History root committed to by the header, in hex.
    history_root: String,
    /// Serialized HistoricTransactions in request order, in hex.
    transactions: Vec<String>,
    /// Zero-based leaf indices in the same order as transactions.
    positions: Vec<usize>,
    proof: MmrProof,
}

/// Merkle mountain range inclusion proof.
#[derive(serde::Serialize, Tsify)]
#[serde(rename_all = "camelCase")]
pub struct MmrProof {
    /// Number of nodes in the MMR at the proving block.
    mmr_size: usize,
    /// Sibling hashes in proof order, in hex.
    nodes: Vec<String>,
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "TransactionsProof")]
    pub type TransactionsProofType;
}

fn parse_hashes(hashes: &[String]) -> Result<Vec<Blake2bHash>, &'static str> {
    // Match the request limit enforced by the transaction proof handler.
    if !(1..=255).contains(&hashes.len()) {
        return Err("Expected between 1 and 255 transaction hashes");
    }
    let hashes = hashes
        .iter()
        .map(|hash| Blake2bHash::from_str(hash).map_err(|_| "Invalid transaction hash"))
        .collect::<Result<Vec<_>, _>>()?;
    if hashes.iter().collect::<HashSet<_>>().len() != hashes.len() {
        return Err("Duplicate transaction hash");
    }
    Ok(hashes)
}

impl TransactionsProof {
    fn from_response(response: ResponseTransactionsProof, hashes: &[Blake2bHash]) -> Option<Self> {
        let ResponseTransactionsProof { block, proof } = response;
        let height = block.block_number();
        // An inclusion proof alone does not bind the leaves to the requested hashes.
        if proof.history.len() != hashes.len() || proof.positions.len() != hashes.len() {
            return None;
        }
        let mut leaves = HashMap::new();
        for (tx, position) in proof.history.iter().zip(&proof.positions) {
            if tx.block_number > height
                || Policy::epoch_at(tx.block_number) != Policy::epoch_at(height)
                || leaves
                    .insert(Blake2bHash::from(tx.tx_hash()), (tx, *position))
                    .is_some()
            {
                return None;
            }
        }
        if !hashes.iter().all(|hash| leaves.contains_key(hash))
            || !proof.verify(block.history_root().clone())?
        {
            return None;
        }

        let mut header = Vec::new();
        match &block {
            Block::Macro(b) => b.header.serialize_content::<_, Blake2bHash>(&mut header),
            Block::Micro(b) => b.header.serialize_content::<_, Blake2bHash>(&mut header),
        }
        .ok()?;
        let (transactions, positions) = hashes
            .iter()
            .map(|hash| {
                let (tx, position) = leaves[hash];
                (hex::encode(tx.serialize_to_vec()), position)
            })
            .unzip();
        Some(Self {
            block_number: height,
            block_hash: block.hash().to_hex(),
            header: hex::encode(header),
            history_root: block.history_root().to_hex(),
            transactions,
            positions,
            proof: MmrProof {
                mmr_size: proof.proof.mmr_size,
                nodes: proof.proof.nodes.iter().map(ToString::to_string).collect(),
            },
        })
    }
}

// A valid history proof only authenticates leaves relative to a header.
// Independently anchor that header to the client's chain before returning it.
enum Anchor {
    Verified,
    ProveElection(Box<MacroBlock>),
    Invalid,
}

fn anchor(chain: &impl AbstractBlockchain, block: &Block, height: u32) -> Anchor {
    if block.block_number() != height
        || block.network() != chain.network_id()
        || block.is_macro() != Policy::is_macro_block_at(height)
        || height > chain.block_number()
    {
        return Anchor::Invalid;
    }

    let election = chain.election_head();
    let known = if height == Policy::genesis_block_number() {
        Some(chain.get_genesis_hash())
    } else if height == election.block_number() {
        Some(election.hash())
    } else {
        chain.get_block_at(height, false).ok().map(|b| b.hash())
    };
    if let Some(hash) = known {
        return if block.hash() == hash {
            Anchor::Verified
        } else {
            Anchor::Invalid
        };
    }

    if height < election.block_number() && block.is_election() {
        return Anchor::ProveElection(Box::new(election.clone()));
    }

    // The light chain prunes older checkpoints even within the current epoch.
    let max_timestamp = chain.now().saturating_add(Policy::TIMESTAMP_MAX_DRIFT);
    if height > election.block_number()
        && block.is_macro()
        && block.verify(chain.network_id(), max_timestamp).is_ok()
        && block.verify_macro_successor(election).is_ok()
        && chain
            .current_validators()
            .is_some_and(|v| block.verify_validators(v).is_ok())
    {
        Anchor::Verified
    } else {
        Anchor::Invalid
    }
}

pub(super) async fn request(
    client: &nimiq::client::Client,
    hashes: Vec<String>,
    height: u32,
) -> Result<TransactionsProofType, JsError> {
    let hashes = parse_hashes(&hashes).map_err(JsError::new)?;
    let blockchain = client.blockchain();
    let genesis = Policy::genesis_block_number();
    if height < genesis || height > blockchain.read().block_number() {
        return Err(JsError::new("Proving block outside the known chain"));
    }
    if height < blockchain.read().election_head().block_number()
        && !Policy::is_election_block_at(height)
    {
        return Err(JsError::new("Use the election block for a completed epoch"));
    }

    let network = client.network();
    let mut services = Services::TRANSACTION_INDEX;
    if height == genesis {
        services |= Services::PRE_GENESIS_TRANSACTIONS;
    }
    let peers = network
        .get_peers_by_services(services, 1)
        .await
        .map_err(|_| JsError::new("No transaction history peer available"))?;
    for peer in peers {
        let request = RequestTransactionsProof {
            hashes: hashes.clone(),
            block_number: Some(height),
        };
        let Ok(Ok(response)) = network.request(request, peer).await else {
            continue;
        };
        let anchor = anchor(&blockchain.read(), &response.block, height);
        match anchor {
            Anchor::Invalid => continue,
            Anchor::Verified => {}
            Anchor::ProveElection(election) => {
                let Block::Macro(target) = &response.block else {
                    continue;
                };
                let request = RequestBlocksProof {
                    election_head: election.block_number(),
                    blocks: vec![height],
                };
                let Ok(Ok(inclusion)) = network.request(request, peer).await else {
                    continue;
                };
                if !inclusion.proof.is_block_proven(&election, target) {
                    continue;
                }
            }
        }

        if let Some(result) = TransactionsProof::from_response(response, &hashes) {
            return Ok(serde_wasm_bindgen::to_value(&result)?.into());
        }
    }
    Err(JsError::new(
        "No peer supplied a valid proof for the requested transactions and block",
    ))
}

#[cfg(test)]
mod tests {
    use nimiq_hash::{Blake2bHasher, Hasher};
    use nimiq_light_blockchain::LightBlockchain;
    use nimiq_mmr::{mmr::MerkleMountainRange, store::memory::MemoryStore};
    use nimiq_primitives::{coin::Coin, networks::NetworkId, policy::TEST_POLICY};
    use nimiq_transaction::{
        historic_transaction::{HistoricTransaction, HistoricTransactionData, RewardEvent},
        history_proof::HistoryTreeProof,
    };

    use super::*;

    fn fixture() -> (ResponseTransactionsProof, Vec<Blake2bHash>) {
        let _ = Policy::get_or_init(TEST_POLICY);
        let height = Policy::genesis_block_number() + Policy::blocks_per_batch();
        let mut tree = MerkleMountainRange::new(MemoryStore::new());
        let mut history = vec![];
        for value in 1..=3 {
            let tx = HistoricTransaction {
                network_id: NetworkId::UnitAlbatross,
                block_number: height,
                block_time: 42,
                data: HistoricTransactionData::Reward(RewardEvent {
                    validator_address: Default::default(),
                    reward_address: Default::default(),
                    value: Coin::from_u64_unchecked(value),
                }),
            };
            tree.push(&tx).unwrap();
            history.push(tx);
        }
        let mut block = MacroBlock::default();
        block.header.network = NetworkId::UnitAlbatross;
        block.header.block_number = height;
        block.header.history_root = tree.get_root().unwrap();
        let positions = vec![0, 2];
        history.remove(1);
        let hashes = history.iter().rev().map(|tx| tx.tx_hash().into()).collect();
        let proof = HistoryTreeProof {
            proof: tree.prove(&positions, None).unwrap(),
            positions,
            history,
        };
        (
            ResponseTransactionsProof {
                block: Block::Macro(block),
                proof,
            },
            hashes,
        )
    }

    #[test]
    fn rejects_invalid_requests() {
        let hash = "ab".repeat(32);
        assert!(parse_hashes(&[]).is_err());
        assert!(parse_hashes(&["abc".into()]).is_err());
        assert!(parse_hashes(&[hash.clone(), hash.to_uppercase()]).is_err());
        assert!(parse_hashes(&vec![hash.clone(); 256]).is_err());
        assert!(parse_hashes(&[hash]).is_ok());
    }

    #[test]
    fn exports_the_proving_header_and_pairs_leaves_in_request_order() {
        let (response, hashes) = fixture();
        let expected = hex::encode(response.proof.history[1].serialize_to_vec());
        let hash = response.block.hash();
        let root = response.block.history_root().to_hex();
        let nodes: Vec<_> = response
            .proof
            .proof
            .nodes
            .iter()
            .map(ToString::to_string)
            .collect();
        let result = TransactionsProof::from_response(response, &hashes).unwrap();
        assert_eq!(result.block_hash, hash.to_hex());
        assert_eq!(
            Blake2bHasher::default().digest(&hex::decode(result.header).unwrap()),
            hash
        );
        assert_eq!(result.history_root, root);
        assert_eq!(result.transactions[0], expected);
        assert_eq!(result.positions, [2, 0]);
        assert_eq!(result.proof.mmr_size, 4);
        assert_eq!(result.proof.nodes, nodes);
    }

    #[test]
    fn rejects_unrequested_missing_or_invalid_leaves() {
        let (response, mut hashes) = fixture();
        hashes[0] = Blake2bHash::default();
        assert!(TransactionsProof::from_response(response, &hashes).is_none());
        let (response, hashes) = fixture();
        assert!(TransactionsProof::from_response(response, &hashes[..1]).is_none());
        let (mut response, hashes) = fixture();
        response.proof.positions.swap(0, 1);
        assert!(TransactionsProof::from_response(response, &hashes).is_none());
        let (mut response, hashes) = fixture();
        response.proof.proof.nodes.clear();
        assert!(TransactionsProof::from_response(response, &hashes).is_none());
    }

    #[test]
    fn rejects_transactions_after_the_proving_height_or_from_another_epoch() {
        let _ = Policy::get_or_init(TEST_POLICY);
        let height = Policy::genesis_block_number() + Policy::blocks_per_batch();
        // Changing the header height keeps the MMR proof valid for this root.
        for height in [height - 1, height + Policy::blocks_per_epoch()] {
            let (mut response, hashes) = fixture();
            let Block::Macro(block) = &mut response.block else {
                unreachable!()
            };
            block.header.block_number = height;
            assert!(TransactionsProof::from_response(response, &hashes).is_none());
        }
    }

    #[test]
    fn checks_the_proving_height_and_hash_against_the_local_chain() {
        let _ = Policy::get_or_init(TEST_POLICY);
        let chain = LightBlockchain::new(NetworkId::UnitAlbatross);
        let genesis = chain.get_genesis_block();
        let height = genesis.block_number();
        assert!(matches!(anchor(&chain, &genesis, height), Anchor::Verified));
        assert!(matches!(
            anchor(&chain, &genesis, height + 1),
            Anchor::Invalid
        ));
        let mut other = genesis.unwrap_macro();
        other.header.cached_hash = None;
        other.header.timestamp += 1;
        assert!(matches!(
            anchor(&chain, &Block::Macro(other), height),
            Anchor::Invalid
        ));
    }
}
