use nimiq_block::Block;
use nimiq_blockchain_interface::AbstractBlockchain;
use nimiq_primitives::{policy::Policy, slots_allocation::Validator};
use nimiq_serde::Serialize;
use serde::ser::SerializeStruct;
use tsify::Tsify;
use wasm_bindgen::prelude::*;

/// The slot/producer info for a micro block.
#[derive(Tsify, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlainSlot {
    /// The slot number that produced this block.
    pub slot_number: u16,
    /// The validator address that produced this block, in user-friendly format.
    pub validator: String,
    /// The validator's BLS public key, in HEX format.
    pub public_key: String,
}

/// The slots assigned to an elected validator for the epoch following an election block.
#[derive(Tsify, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlainSlots {
    /// The first slot number assigned to the validator.
    pub first_slot_number: u16,
    /// The number of consecutive slots assigned to the validator.
    pub num_slots: u16,
    /// The validator's address, in user-friendly format.
    pub validator: String,
    /// The validator's BLS public key, used to vote for skip and macro blocks, in HEX format.
    pub public_key: String,
    /// The validator's Ed25519 public key, used to sign blocks, in HEX format.
    pub signing_key: String,
}

impl From<&Validator> for PlainSlots {
    fn from(validator: &Validator) -> Self {
        Self {
            first_slot_number: validator.slots.start,
            num_slots: validator.num_slots(),
            validator: validator.address.to_user_friendly_address(),
            public_key: validator.voting_key.compressed().to_hex(),
            signing_key: validator.signing_key.to_hex(),
        }
    }
}

/// JSON-compatible and human-readable format of blocks.
#[derive(Tsify)]
#[serde(rename_all = "camelCase")]
pub struct PlainBlockCommonFields {
    /// The block's unique hash, used as its identifier, in HEX format.
    hash: String,
    /// The block's on-chain size, in bytes.
    size: u32,
    /// The block's block height, also called block number.
    height: u32,
    /// The batch number that the block is in.
    batch: u32,
    /// The epoch number that the block is in.
    epoch: u32,
    /// The timestamp of the block. It follows the Unix time and has millisecond precision.
    timestamp: u64,

    /// The network that this block is valid for.
    network: &'static str,
    /// The protocol version that this block is valid for.
    version: u16,
    /// The hash of the header of the immediately preceding block (either micro or macro), in HEX format.
    prev_hash: String,
    /// The seed of the block. This is the BLS signature of the seed of the immediately preceding
    /// block (either micro or macro) using the validator key of the block producer.
    seed: String,
    /// The extra data of the block, in HEX format. Up to 32 raw bytes.
    ///
    /// In the genesis block, it encodes the initial supply as a big-endian `u64`.
    ///
    /// No planned use otherwise.
    extra_data: String,
    /// The root of the Merkle tree of the blockchain state, in HEX format. It acts as a commitment to the state.
    state_hash: String,
    /// The root of the Merkle tree of the body, in HEX format. It acts as a commitment to the body.
    body_hash: String,
    /// The root of the Merkle tree of the state changes made by the block, in HEX format. It is only part of the
    /// block hash from version 2 on.
    diff_hash: String,
    /// A Merkle root over all of the transactions that happened in the current epoch, in HEX format.
    history_hash: String,
}

#[derive(Tsify)]
#[serde(rename_all = "camelCase")]
pub struct PlainMacroBlock {
    #[serde(flatten)]
    common: PlainBlockCommonFields,

    /// If true, this macro block is an election block finalizing an epoch.
    is_election_block: bool,
    /// The round number this block was proposed in.
    round: u32,
    /// The hash of the header of the preceding election macro block, in HEX format.
    prev_election_hash: String,
    /// The hashes of the last election blocks at distances of powers of two, in HEX format. Only set for election
    /// blocks.
    interlink: Option<Vec<String>>,
    /// The validators elected for the next epoch and their slots. Only set for election blocks.
    slots: Option<Vec<PlainSlots>>,
    /// The slots that are prohibited from producing blocks in the batch following this macro block.
    next_batch_initial_punished_set: Vec<u16>,
}

#[derive(Tsify)]
#[serde(rename_all = "camelCase")]
pub struct PlainMicroBlock {
    #[serde(flatten)]
    common: PlainBlockCommonFields,
    /// The producer of this micro block.
    producer: PlainSlot,
}

#[derive(Tsify)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PlainBlock {
    Macro(PlainMacroBlock),
    Micro(PlainMicroBlock),
}

// Manually implement serde::Serialize trait to ensure struct is serialized into a JS Object and not a Map.
//
// Unfortunately, serde cannot serialize a struct that includes a #[serde(flatten)] annotation into an Object,
// and the Github issue for it is closed as "wontfix": https://github.com/serde-rs/serde/issues/1346
impl serde::Serialize for PlainBlock {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let common_fields_length = 15 + /* type */ 1;

        let length = match &self {
            PlainBlock::Macro(_) => common_fields_length + 6,
            PlainBlock::Micro(_) => common_fields_length + 1, // producer
        };

        let mut plain = serializer.serialize_struct("PlainBlock", length)?;

        match &self {
            PlainBlock::Macro(block) => {
                plain.serialize_field("type", "macro")?;
                serialize_common_fields(&mut plain, &block.common)?;

                plain.serialize_field("isElectionBlock", &block.is_election_block)?;
                plain.serialize_field("round", &block.round)?;
                plain.serialize_field("prevElectionHash", &block.prev_election_hash)?;
                plain.serialize_field("interlink", &block.interlink)?;
                plain.serialize_field("slots", &block.slots)?;
                plain.serialize_field(
                    "nextBatchInitialPunishedSet",
                    &block.next_batch_initial_punished_set,
                )?;
            }
            PlainBlock::Micro(block) => {
                plain.serialize_field("type", "micro")?;
                serialize_common_fields(&mut plain, &block.common)?;
                plain.serialize_field("producer", &block.producer)?;
            }
        }

        plain.end()
    }
}

fn serialize_common_fields<S>(
    plain: &mut S,
    common: &PlainBlockCommonFields,
) -> Result<(), S::Error>
where
    S: SerializeStruct,
{
    plain.serialize_field("hash", &common.hash)?;
    plain.serialize_field("size", &common.size)?;
    plain.serialize_field("height", &common.height)?;
    plain.serialize_field("batch", &common.batch)?;
    plain.serialize_field("epoch", &common.epoch)?;
    plain.serialize_field("timestamp", &common.timestamp)?;

    plain.serialize_field("network", &common.network)?;
    plain.serialize_field("version", &common.version)?;
    plain.serialize_field("prevHash", &common.prev_hash)?;
    plain.serialize_field("seed", &common.seed)?;
    plain.serialize_field("extraData", &common.extra_data)?;
    plain.serialize_field("stateHash", &common.state_hash)?;
    plain.serialize_field("bodyHash", &common.body_hash)?;
    plain.serialize_field("diffHash", &common.diff_hash)?;
    plain.serialize_field("historyHash", &common.history_hash)?;

    Ok(())
}

impl PlainBlock {
    /// Creates a PlainBlock struct that can be serialized to JS from a native [nimiq_block::Block].
    pub fn from_block(blockchain: &impl AbstractBlockchain, block: &Block) -> Self {
        let block_number = block.block_number();
        let block_hash = block.hash();

        let common_fields = PlainBlockCommonFields {
            hash: block_hash.to_hex(),
            size: block.serialized_size() as u32,
            height: block_number,
            batch: Policy::batch_at(block_number),
            epoch: Policy::epoch_at(block_number),
            timestamp: block.timestamp(),

            network: block.network().as_str(),
            version: block.version(),
            prev_hash: block.parent_hash().to_hex(),
            seed: block.seed().to_string(),
            extra_data: hex::encode(block.extra_data()),
            state_hash: block.state_root().to_hex(),
            body_hash: block.body_root().to_hex(),
            diff_hash: block.diff_root().to_hex(),
            history_hash: block.history_root().to_hex(),
        };

        match block {
            Block::Macro(block) => PlainBlock::Macro(PlainMacroBlock {
                common: common_fields,

                is_election_block: block.is_election(),
                round: block.round(),
                prev_election_hash: block.header.parent_election_hash.to_hex(),
                interlink: block
                    .header
                    .interlink
                    .as_ref()
                    .map(|hashes| hashes.iter().map(|hash| hash.to_hex()).collect()),
                slots: block
                    .header
                    .validators
                    .as_ref()
                    .map(|validators| validators.iter().map(PlainSlots::from).collect()),
                next_batch_initial_punished_set: block
                    .header
                    .next_batch_initial_punished_set
                    .iter()
                    .map(|slot| slot as u16)
                    .collect(),
            }),
            Block::Micro(_block) => {
                let slot = blockchain
                    .get_proposer_of(&block_hash)
                    .expect("Block must have a proposer");
                PlainBlock::Micro(PlainMicroBlock {
                    common: common_fields,
                    producer: PlainSlot {
                        slot_number: slot.number,
                        validator: slot.validator.address.to_user_friendly_address(),
                        public_key: slot.validator.voting_key.compressed().to_hex(),
                    },
                })
            }
        }
    }
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "PlainBlock")]
    pub type PlainBlockType;
}

#[cfg(test)]
mod tests {
    use nimiq_block::{Block, MacroHeader, MicroBlock, MicroHeader};
    use nimiq_blockchain_interface::{AbstractBlockchain, ChainInfo};
    use nimiq_bls::CompressedPublicKey;
    use nimiq_genesis::NetworkId;
    use nimiq_hash::{Blake2bHash, Blake2sHash};
    use nimiq_keys::{Address, Ed25519PublicKey};
    use nimiq_light_blockchain::LightBlockchain;
    use nimiq_primitives::{
        policy::{Policy, TEST_POLICY},
        slots_allocation::{Validator, Validators},
    };
    use serde::de::DeserializeOwned;
    use serde_json::Value;

    use super::PlainBlock;

    fn field<T: DeserializeOwned>(json: &Value, key: &str) -> T {
        serde_json::from_value(json[key].clone())
            .unwrap_or_else(|error| panic!("cannot read field `{key}`: {error}"))
    }

    fn rebuild_macro_header(json: &Value) -> MacroHeader {
        let validators = field::<Option<Vec<Value>>>(json, "slots").map(|slots| {
            let validators = slots.iter().map(|slots| {
                let start: u16 = field(slots, "firstSlotNumber");
                Validator::new(
                    field::<Address>(slots, "validator"),
                    field::<CompressedPublicKey>(slots, "publicKey"),
                    field::<Ed25519PublicKey>(slots, "signingKey"),
                    start..start + field::<u16>(slots, "numSlots"),
                )
            });
            Validators::new(validators.collect())
        });
        MacroHeader {
            network: field(json, "network"),
            version: field(json, "version"),
            block_number: field(json, "height"),
            round: field(json, "round"),
            timestamp: field(json, "timestamp"),
            parent_hash: field(json, "prevHash"),
            parent_election_hash: field(json, "prevElectionHash"),
            interlink: field(json, "interlink"),
            seed: field(json, "seed"),
            extra_data: hex::decode(field::<String>(json, "extraData")).unwrap(),
            state_root: field(json, "stateHash"),
            body_root: field(json, "bodyHash"),
            diff_root: field(json, "diffHash"),
            history_root: field(json, "historyHash"),
            validators,
            next_batch_initial_punished_set: field(json, "nextBatchInitialPunishedSet"),
            cached_hash: None,
        }
    }

    fn rebuild_micro_header(json: &Value) -> MicroHeader {
        MicroHeader {
            network: field(json, "network"),
            version: field(json, "version"),
            block_number: field(json, "height"),
            timestamp: field(json, "timestamp"),
            parent_hash: field(json, "prevHash"),
            seed: field(json, "seed"),
            extra_data: hex::decode(field::<String>(json, "extraData")).unwrap(),
            state_root: field(json, "stateHash"),
            body_root: field(json, "bodyHash"),
            diff_root: field(json, "diffHash"),
            history_root: field(json, "historyHash"),
            cached_hash: None,
        }
    }

    /// Nothing of a macro block header may be missing in its plain representation.
    #[test]
    fn macro_headers_can_be_rebuilt() {
        let _ = Policy::get_or_init(TEST_POLICY);

        let blockchain = LightBlockchain::new(NetworkId::UnitAlbatross);

        let mut election = blockchain.head().clone().unwrap_macro();
        assert!(election.header.validators.is_some());
        election.header.cached_hash = None;
        // From version 2 on the block hash covers the diff root and the signing keys.
        election.header.version = 2;
        election.header.round = 3;
        election.header.diff_root = Blake2bHash::from([1; 32]);
        election.header.interlink = Some(vec![Blake2bHash::from([2; 32])]);
        election.header.next_batch_initial_punished_set = [0, 70, 511].into_iter().collect();

        let mut checkpoint = election.clone();
        checkpoint.header.block_number += 1;
        checkpoint.header.validators = None;
        checkpoint.header.interlink = None;

        for block in [election, checkpoint] {
            let plain = PlainBlock::from_block(&blockchain, &Block::Macro(block.clone()));
            let json = serde_json::to_value(plain).unwrap();

            let header = rebuild_macro_header(&json);
            assert_eq!(header, block.header);
            assert_eq!(header.hash(), field::<Blake2bHash>(&json, "hash"));
        }
    }

    /// Nothing of a micro block header may be missing in its plain representation.
    #[test]
    fn micro_headers_can_be_rebuilt() {
        let _ = Policy::get_or_init(TEST_POLICY);

        let mut blockchain = LightBlockchain::new(NetworkId::UnitAlbatross);
        let genesis = blockchain.head().clone();

        let header = MicroHeader {
            network: genesis.network(),
            // From version 2 on the block hash covers the diff root.
            version: 2,
            block_number: genesis.block_number() + 1,
            timestamp: genesis.timestamp() + 1,
            parent_hash: genesis.hash(),
            seed: genesis.seed().clone(),
            extra_data: vec![1, 2, 3],
            state_root: Blake2bHash::from([4; 32]),
            body_root: Blake2sHash::from([5; 32]),
            diff_root: Blake2bHash::from([6; 32]),
            history_root: Blake2bHash::from([7; 32]),
            cached_hash: None,
        };
        let block = Block::Micro(MicroBlock {
            header: header.clone(),
            justification: None,
            body: None,
        });
        // The producer is looked up by the block's hash, so the block must be known.
        blockchain
            .chain_store
            .put_chain_info(ChainInfo::new(block.clone(), true));

        let json = serde_json::to_value(PlainBlock::from_block(&blockchain, &block)).unwrap();

        let rebuilt = rebuild_micro_header(&json);
        assert_eq!(rebuilt, header);
        assert_eq!(rebuilt.hash(), field::<Blake2bHash>(&json, "hash"));

        let producer = &json["producer"];
        let validators = genesis.unwrap_macro().get_validators().unwrap();
        let validator = validators.get_validator_by_slot_number(field(producer, "slotNumber"));
        assert_eq!(field::<Address>(producer, "validator"), validator.address);
        assert_eq!(
            field::<CompressedPublicKey>(producer, "publicKey"),
            *validator.voting_key.compressed()
        );
    }
}
