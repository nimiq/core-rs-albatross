//! Checks that RPC block responses are lossless: every block is rebuilt using nothing but the JSON
//! response and has to serialize to the same bytes as the original.

use nimiq_block::{
    Block, DoubleProposalProof, DoubleVoteProof, EquivocationProof, ForkProof, MacroBlock,
    MacroBody, MacroHeader, MicroBlock, MicroBody, MicroHeader, MultiSignature, TendermintProof,
};
use nimiq_blockchain_interface::AbstractBlockchain;
use nimiq_blockchain_proxy::BlockchainProxy;
use nimiq_bls::{AggregateSignature, CompressedPublicKey};
use nimiq_collections::BitSet;
use nimiq_hash::{Blake2bHash, Blake2sHash};
use nimiq_keys::{Address, Ed25519Signature};
use nimiq_primitives::{
    account::AccountType,
    coin::Coin,
    networks::NetworkId,
    policy::Policy,
    slots_allocation::{Validator, Validators},
    TendermintIdentifier, TendermintProposal, TendermintStep, TendermintVote,
};
use nimiq_rpc_interface::types::Block as RpcBlock;
use nimiq_serde::Serialize;
use nimiq_test_log::test;
use nimiq_test_utils::{
    block_production::TemporaryBlockProducer,
    blockchain::{
        generate_transactions, produce_macro_blocks, signing_key, validator_address, voting_key,
    },
};
use nimiq_transaction::{
    reward::RewardTransaction, ExecutedTransaction, Transaction, TransactionFlags,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Reads a field of a JSON object. A missing field reads as `null`.
fn field<T: DeserializeOwned>(json: &Value, key: &str) -> T {
    serde_json::from_value(json[key].clone())
        .unwrap_or_else(|error| panic!("cannot read field `{key}`: {error}"))
}

fn hex_field(json: &Value, key: &str) -> Vec<u8> {
    hex::decode(field::<String>(json, key)).unwrap()
}

fn array<'a>(json: &'a Value, key: &str) -> &'a Vec<Value> {
    json[key]
        .as_array()
        .unwrap_or_else(|| panic!("`{key}` is not an array"))
}

fn rebuild_micro_header(json: &Value) -> MicroHeader {
    MicroHeader {
        network: field(json, "network"),
        version: field(json, "version"),
        block_number: field(json, "number"),
        timestamp: field(json, "timestamp"),
        parent_hash: field(json, "parentHash"),
        seed: field(json, "seed"),
        extra_data: hex_field(json, "extraData"),
        state_root: field(json, "stateHash"),
        body_root: field(json, "bodyHash"),
        diff_root: field(json, "diffHash"),
        history_root: field(json, "historyHash"),
        cached_hash: None,
    }
}

fn rebuild_validators(json: &Value) -> Validators {
    let validators = json.as_array().unwrap().iter().map(|slots| {
        let start: u16 = field(slots, "firstSlotNumber");
        Validator::new(
            field(slots, "validator"),
            field::<CompressedPublicKey>(slots, "publicKey"),
            field::<nimiq_keys::Ed25519PublicKey>(slots, "signingKey"),
            start..start + field::<u16>(slots, "numSlots"),
        )
    });
    Validators::new(validators.collect())
}

fn rebuild_macro_header(json: &Value) -> MacroHeader {
    MacroHeader {
        network: field(json, "network"),
        version: field(json, "version"),
        block_number: field(json, "number"),
        round: field(json, "round"),
        timestamp: field(json, "timestamp"),
        parent_hash: field(json, "parentHash"),
        parent_election_hash: field(json, "parentElectionHash"),
        interlink: field(json, "interlink"),
        seed: field(json, "seed"),
        extra_data: hex_field(json, "extraData"),
        state_root: field(json, "stateHash"),
        body_root: field(json, "bodyHash"),
        diff_root: field(json, "diffHash"),
        history_root: field(json, "historyHash"),
        validators: json.get("slots").map(rebuild_validators),
        next_batch_initial_punished_set: field(json, "nextBatchInitialPunishedSet"),
        cached_hash: None,
    }
}

fn rebuild_transaction(json: &Value) -> ExecutedTransaction {
    let mut tx = Transaction::new_extended(
        field(json, "from"),
        AccountType::try_from(field::<u8>(json, "fromType")).unwrap(),
        hex_field(json, "senderData"),
        field(json, "to"),
        AccountType::try_from(field::<u8>(json, "toType")).unwrap(),
        hex_field(json, "recipientData"),
        field(json, "value"),
        field(json, "fee"),
        field(json, "validityStartHeight"),
        NetworkId::try_from(field::<u8>(json, "networkId")).unwrap(),
    );
    tx.flags = TransactionFlags::try_from(field::<u8>(json, "flags")).unwrap();
    tx.proof = hex_field(json, "proof");
    if field(json, "executionResult") {
        ExecutedTransaction::Ok(tx)
    } else {
        ExecutedTransaction::Err(tx)
    }
}

/// The validator address of a reward is only part of the related addresses, together with the
/// coinbase address and the recipient. It is omitted from the set if it equals the recipient.
fn rebuild_reward(json: &Value) -> RewardTransaction {
    let recipient: Address = field(json, "to");
    let validator_address = field::<Vec<Address>>(json, "relatedAddresses")
        .into_iter()
        .find(|address| *address != Policy::COINBASE_ADDRESS && *address != recipient)
        .unwrap_or_else(|| recipient.clone());
    RewardTransaction {
        validator_address,
        recipient,
        value: field(json, "value"),
    }
}

fn rebuild_equivocation_proof(json: &Value) -> EquivocationProof {
    let proposal = |header: &str, valid_round: &str| TendermintProposal {
        proposal: rebuild_macro_header(&json[header]),
        round: field(json, "round"),
        valid_round: field(json, valid_round),
    };
    let signature = |sig: &MultiSignature| *sig.signature.uncompress().unwrap();

    match json["type"].as_str().unwrap() {
        "fork" => ForkProof::new(
            field(json, "validatorAddress"),
            rebuild_micro_header(&json["header1"]),
            field(json, "justification1"),
            rebuild_micro_header(&json["header2"]),
            field(json, "justification2"),
        )
        .into(),
        "doubleProposal" => DoubleProposalProof::new(
            field(json, "validatorAddress"),
            proposal("header1", "validRound1"),
            field(json, "justification1"),
            proposal("header2", "validRound2"),
            field(json, "justification2"),
        )
        .into(),
        "doubleVote" => {
            let sig1: MultiSignature = field(json, "sig1");
            let sig2: MultiSignature = field(json, "sig2");
            DoubleVoteProof::new(
                TendermintIdentifier {
                    network: field(json, "network"),
                    block_number: field(json, "blockNumber"),
                    round_number: field(json, "round"),
                    step: field(json, "step"),
                },
                field(json, "validatorAddress"),
                field(json, "proposalHash1"),
                signature(&sig1),
                sig1.signers,
                field(json, "proposalHash2"),
                signature(&sig2),
                sig2.signers,
            )
            .into()
        }
        other => panic!("unknown equivocation proof type `{other}`"),
    }
}

fn rebuild_block(json: &Value) -> Block {
    match json["type"].as_str().unwrap() {
        "macro" => Block::Macro(MacroBlock {
            header: rebuild_macro_header(json),
            body: Some(MacroBody {
                transactions: array(json, "transactions")
                    .iter()
                    .map(rebuild_reward)
                    .collect(),
            }),
            justification: json.get("justification").map(|proof| TendermintProof {
                round: field(proof, "round"),
                sig: field(proof, "sig"),
            }),
        }),
        "micro" => Block::Micro(MicroBlock {
            header: rebuild_micro_header(json),
            justification: field(json, "justification"),
            body: Some(MicroBody {
                equivocation_proofs: array(json, "equivocationProofs")
                    .iter()
                    .map(rebuild_equivocation_proof)
                    .collect(),
                transactions: array(json, "transactions")
                    .iter()
                    .map(rebuild_transaction)
                    .collect(),
            }),
        }),
        other => panic!("unknown block type `{other}`"),
    }
}

fn assert_roundtrip(producer: &TemporaryBlockProducer, block: Block) {
    let blockchain = BlockchainProxy::from(&producer.blockchain);
    let rpc_block = RpcBlock::from_block(&blockchain.read(), block.clone(), true).unwrap();
    let json: Value = serde_json::from_str(&serde_json::to_string(&rpc_block).unwrap()).unwrap();

    let rebuilt = rebuild_block(&json);
    assert_eq!(rebuilt, block);
    assert_eq!(rebuilt.serialize_to_vec(), block.serialize_to_vec());
    assert_eq!(rebuilt.hash(), field::<Blake2bHash>(&json, "hash"));

    // The RPC client has to understand the response, too.
    let parsed: RpcBlock = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), json);
}

/// The block as stored, i.e. what `getBlockByNumber` and friends hand to the RPC types.
fn stored_block(producer: &TemporaryBlockProducer, block_number: u32) -> Block {
    producer
        .blockchain
        .read()
        .get_block_at(block_number, true, None)
        .unwrap()
}

/// Pushes a micro block and returns it with its body replaced. The header stays untouched, so that
/// the producer can still be looked up by hash.
fn micro_block_with_body(
    producer: &TemporaryBlockProducer,
    equivocation_proofs: Vec<EquivocationProof>,
    transactions: Vec<ExecutedTransaction>,
) -> Block {
    let mut block = producer.next_block(vec![], false).unwrap_micro();
    block.body = Some(MicroBody {
        equivocation_proofs,
        transactions,
    });
    Block::Micro(block)
}

#[test]
fn micro_blocks_can_be_rebuilt() {
    for version in 1..=Policy::max_supported_version() {
        let producer = TemporaryBlockProducer::new_with_protocol_version(version);

        let block = producer.next_block(vec![0x42; 32], false);
        assert_eq!(block.version(), version);
        assert_roundtrip(&producer, stored_block(&producer, block.block_number()));

        let block = producer.next_block(vec![], true);
        assert!(block.unwrap_micro_ref().is_skip_block());
        assert_roundtrip(&producer, stored_block(&producer, block.block_number()));
    }
}

#[test]
fn transactions_can_be_rebuilt() {
    let producer = TemporaryBlockProducer::new();
    let key_pair = signing_key();
    let mut transactions = generate_transactions(
        &key_pair,
        producer.blockchain.read().block_number(),
        NetworkId::UnitAlbatross,
        2,
        0,
    );
    let mut extended = Transaction::new_extended(
        Address::from([1; 20]),
        AccountType::HTLC,
        vec![1, 2, 3],
        Address::from([2; 20]),
        AccountType::Vesting,
        vec![4, 5],
        Coin::from_u64_unchecked(6),
        Coin::from_u64_unchecked(7),
        8,
        NetworkId::UnitAlbatross,
    );
    extended.flags = TransactionFlags::CONTRACT_CREATION;
    extended.proof = vec![9; 10];

    let transactions = vec![
        ExecutedTransaction::Ok(transactions.remove(0)),
        ExecutedTransaction::Err(transactions.remove(0)),
        ExecutedTransaction::Ok(extended),
    ];
    let block = micro_block_with_body(&producer, vec![], transactions);
    assert_roundtrip(&producer, block);
}

#[test]
fn macro_blocks_can_be_rebuilt() {
    for version in 1..=Policy::max_supported_version() {
        let producer = TemporaryBlockProducer::new_with_protocol_version(version);
        produce_macro_blocks(
            &producer.producer,
            &producer.blockchain,
            Policy::batches_per_epoch() as usize,
        );

        let election_number = producer.blockchain.read().block_number();
        let election = stored_block(&producer, election_number);
        assert!(election.is_election());
        assert_eq!(election.version(), version);
        let checkpoint = stored_block(&producer, election_number - Policy::blocks_per_batch());
        assert!(checkpoint.is_macro() && !checkpoint.is_election());
        assert!(!checkpoint
            .unwrap_macro_ref()
            .body
            .as_ref()
            .unwrap()
            .transactions
            .is_empty());

        assert_roundtrip(&producer, election.clone());
        assert_roundtrip(&producer, checkpoint);

        // A proposal can be decided in a later round than the one it was first proposed in.
        let mut reproposed = election.unwrap_macro();
        reproposed.header.cached_hash = None;
        reproposed.header.round = 1;
        reproposed.justification.as_mut().unwrap().round = 3;
        reproposed.header.next_batch_initial_punished_set = BitSet::from_iter([0, 70, 511]);
        let reward = |validator: u8, recipient: Address| RewardTransaction {
            validator_address: Address::from([validator; 20]),
            recipient,
            value: Coin::from_u64_unchecked(1),
        };
        reproposed.body = Some(MacroBody {
            transactions: vec![
                reward(1, Address::from([2; 20])),
                reward(3, Address::from([3; 20])),
                reward(4, Policy::COINBASE_ADDRESS),
                RewardTransaction {
                    validator_address: Address::burn_address(),
                    recipient: Address::burn_address(),
                    value: Coin::from_u64_unchecked(1),
                },
            ],
        });
        assert_roundtrip(&producer, Block::Macro(reproposed));
    }
}

#[test]
fn equivocation_proofs_can_be_rebuilt() {
    let producer =
        TemporaryBlockProducer::new_with_protocol_version(Policy::max_supported_version());
    let sign = |hash: &[u8]| -> Ed25519Signature { signing_key().sign(hash) };

    // The proofs do not have to be valid, only distinguishable in every field.
    let header1 = producer.next_block(vec![1], false).unwrap_micro().header;
    let header2 = producer.next_block(vec![2], false).unwrap_micro().header;
    let fork = ForkProof::new(
        validator_address(),
        header1.clone(),
        sign(header1.hash().0.as_slice()),
        header2.clone(),
        sign(header2.hash().0.as_slice()),
    );

    let election = stored_block(&producer, Policy::genesis_block_number())
        .unwrap_macro()
        .header;
    assert!(election.validators.is_some());
    let mut checkpoint = election.clone();
    checkpoint.block_number += Policy::blocks_per_batch();
    checkpoint.validators = None;
    checkpoint.interlink = None;
    checkpoint.cached_hash = None;
    let double_proposal = DoubleProposalProof::new(
        validator_address(),
        TendermintProposal {
            proposal: election,
            round: 5,
            valid_round: Some(4),
        },
        sign(&[1]),
        TendermintProposal {
            proposal: checkpoint,
            round: 5,
            valid_round: None,
        },
        sign(&[2]),
    );

    let id = TendermintIdentifier {
        network: NetworkId::UnitAlbatross,
        block_number: 64,
        round_number: 2,
        step: TendermintStep::PreCommit,
    };
    let vote = |proposal_hash: Option<Blake2sHash>| {
        AggregateSignature::from_signatures(&[voting_key().sign(&TendermintVote {
            proposal_hash,
            id: id.clone(),
        })])
    };
    let double_vote = DoubleVoteProof::new(
        id.clone(),
        validator_address(),
        None,
        vote(None),
        BitSet::from_iter([1, 100]),
        Some(Blake2sHash::from([7; 32])),
        vote(Some(Blake2sHash::from([7; 32]))),
        BitSet::from_iter([1, 200]),
    );

    for proof in [
        EquivocationProof::from(fork),
        double_proposal.into(),
        double_vote.into(),
    ] {
        let block = micro_block_with_body(&producer, vec![proof], vec![]);
        assert_roundtrip(&producer, block);
    }
}
