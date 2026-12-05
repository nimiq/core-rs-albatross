use std::str::FromStr;

use anyhow::Error;
use async_trait::async_trait;
use clap::{Args, Parser};
use nimiq_keys::Address;
use nimiq_primitives::coin::Coin;
use nimiq_rpc_client::{
    types::{HashAlgorithm, ValidityStartHeight},
    ConsensusInterface,
};
use nimiq_transaction::account::htlc_contract::{AnyHash, AnyHash32, AnyHash64, PreImage};

use super::accounts_subcommands::HandleSubcommand;
use crate::Client;

#[derive(Debug, Args)]
pub struct TxCommon {
    /// The associated transaction fee to be paid. If absent it defaults to 0 NIM.
    #[clap(short, long, default_value = "0")]
    pub fee: Coin,

    /// The block height from which on the transaction could be applied. The maximum amount of blocks the transaction is valid for
    /// is specified in `TRANSACTION_VALIDITY_WINDOW`.
    /// If absent it defaults to the current block height at time of processing.
    #[clap(short, long, default_value_t)]
    pub validity_start_height: ValidityStartHeight,

    /// Don't actually send the transaction, but output the transaction as hex string.
    #[clap(long)]
    pub dry: bool,
}

#[derive(Debug, Args)]
pub struct TxCommonWithValue {
    /// The amount of NIM to be used by the transaction.
    pub value: Coin,

    #[clap(flatten)]
    pub common_tx_fields: TxCommon,
}

#[derive(Debug, Parser)]
pub enum TransactionCommand {
    /// Sends a simple transaction from the wallet `wallet` to a basic `recipient`.
    Basic {
        /// Transaction will be sent from this address. The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// Recipient for this transaction. This must be a basic account.
        recipient: Address,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a basic transaction, with an arbitrary data field, from the wallet `sender_wallet` to a
    /// basic `recipient`.
    BasicWithData {
        /// Transaction will be sent from this address. The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// Recipient for this transaction. This must be a basic account.
        recipient: Address,

        /// The arbitrary data (in hex) to be included in the transaction.
        data: String,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /* Staker transactions */
    /// Sends a `new_staker` transaction to the network. You need to provide the address of a basic
    /// account (the sender wallet) to pay the transaction fee.
    NewStaker {
        /// The stake will be sent from this wallet. The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The staker address. This wallet must be unlocked prior to this action.
        staker_wallet: Address,

        /// Validator address to delegate stake to. If empty, no delegation will occur.
        #[clap(long)]
        delegation: Option<Address>,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a `add_stake` transaction from the address of a given `wallet` to a given `staker_address`.
    /// This transaction result must result in the sum of active and inactive stake to be >= minimum stake, otherwise it fails.
    AddStake {
        /// The stake will be sent from this wallet. The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// Destination address for the stake.
        staker_address: Address,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a `update_staker` transaction to the network. You can pay the transaction fee from a basic
    /// account (by providing the sender wallet) or from the staker account's balance (by not
    /// providing a sender wallet).
    /// Note: If no new delegation is provided, the transaction will set the delegation to none.
    UpdateStaker {
        /// The fee will be paid by this wallet if any is provided. In such case the sender wallet must be unlocked prior to this action.
        /// If absent the fee is paid by the stakers account.
        #[clap(long)]
        sender_wallet: Option<Address>,

        /// Destination address for the update. This wallet must be already unlocked.
        staker_wallet: Address,

        /// The new address for the delegation.
        #[clap(long)]
        new_delegation: Option<Address>,

        /// Activate all stake to the new delegation.
        #[clap(long)]
        reactivate_all_stake: bool,

        #[clap(flatten)]
        tx_commons: TxCommon,
    },

    /// Sends a `set_active_stake` transaction to the network. You can pay the transaction fee from a basic
    /// account (by providing the sender wallet) or from the staker account's balance (by not
    /// providing a sender wallet).
    /// Note: As a side effect of this transaction if there already is some inactive balance, it will be
    /// modified accordingly and the lock-up period restarts. The inactive balance is only released after the end of the lock-up period.
    SetActiveStake {
        /// The fee will be paid by this wallet if any is provided. In such case the sender wallet must be unlocked prior to this action.
        /// If absent the fee is paid by the stakers account.
        #[clap(long)]
        sender_wallet: Option<Address>,

        /// Destination address for the update. This wallet must be already unlocked.
        staker_wallet: Address,

        /// The new amount of active stake.
        new_active_balance: Coin,

        #[clap(flatten)]
        tx_commons: TxCommon,
    },

    /// Sends a `retire_stake` transaction to the network. You can pay the transaction fee from a basic
    /// account (by providing the sender wallet) or from the staker account's balance (by not providing a sender wallet).
    /// Only already inactivated and released funds can be retired.
    /// This transaction can only result in all funds being retired or the sum of active and new inactive
    /// balances being >= minimum stake. Otherwise it fails.
    RetireStake {
        /// The fee will be paid by this wallet if any is provided. In such case the sender wallet must be unlocked prior to this action.
        /// If absent the fee is paid by the staker's account.
        #[clap(long)]
        sender_wallet: Option<Address>,

        /// Destination address for the update. This wallet must be already unlocked.
        staker_wallet: Address,

        /// The amount of inactive funds to be retired.
        retire_stake: Coin,

        #[clap(flatten)]
        tx_commons: TxCommon,
    },

    /// Sends a `remove_stake` transaction to the network. The transaction fee will be paid from the funds
    /// being removed.
    /// This transaction must withdraw the full retired balance, Otherwise it fails.
    /// If it results in total stake (active + inactive + retired balances) = 0 the staker is removed from
    /// the staking contract.
    RemoveStake {
        /// The staker to withdraw funds from. This wallet must be unlocked prior to this action.
        staker_wallet: Address,

        /// The recipient of the coins.
        recipient: Address,

        /// The amount of NIM to remove.
        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /* Vesting transactions */
    /// Sends a transaction creating a new vesting contract to the network.
    VestingCreate {
        /// The wallet used to sign the transaction. The vesting contract value is sent from the basic account
        /// belonging to this wallet. The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The owner of the vesting contract.
        owner: Address,

        start_time: u64,

        time_step: u64,

        /// Create a release schedule of `num_steps` payouts of value starting at `start_time + time_step`.
        num_steps: u32,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction redeeming a vesting contract to the network.
    VestingRedeem {
        /// The address to sign the transaction. This address should be the owner of the vesting contract.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The vesting contract address.
        contract_address: Address,

        /// The address of the basic account that will receive the funds.
        recipient: Address,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /* HTLC transactions */
    /// Sends a transaction creating a new HTLC contract to the network.
    CreateHTLC {
        /// The wallet to sign the transaction. The HTLC contract value is sent from the basic account belonging to this wallet.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The address of the sender in the HTLC contract.
        htlc_sender: Address,

        /// The address of the recipient in the HTLC contract.
        htlc_recipient: Address,

        /// The result of hashing the pre-image hash `hash_count` times.
        hash_root: String,

        /// Number of times the pre-image was hashed.
        hash_count: u8,

        /// The hashing algorithm used.
        #[clap(value_enum)]
        hash_algorithm: HashAlgorithm,

        /// Sets the blockchain height at which the `htlc_sender` automatically gains control over the funds.
        timeout: u64,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction redeeming a HTLC contract, using the `RegularTransfer` method, to the
    /// network.
    RedeemRegularHTLC {
        /// This address corresponds to the `htlc_recipient` in the HTLC contract.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The address of the HTLC contract.
        contract_address: Address,

        /// The address of the basic account that will receive the funds.
        htlc_recipient: Address,

        pre_image: PreImage,

        /// The result of hashing the pre-image hash `hash_count` times.
        hash_root: String,

        /// Number of times the pre-image was hashed.
        hash_count: u8,

        /// The `hash_root` is the result of hashing the `pre_image` `hash_count` times using `hash_algorithm`.
        #[clap(value_enum)]
        hash_algorithm: HashAlgorithm,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction redeeming a HTLC contract, using the `TimeoutResolve` method, to the
    /// network.
    RedeemHTLCTimeout {
        /// This address corresponds to the `htlc_recipient` in the HTLC contract.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The address of the HTLC contract.
        contract_address: Address,

        /// The address of the basic account that will receive the funds.
        htlc_recipient: Address,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction redeeming a HTLC contract, using the `EarlyResolve` method, to the
    /// network.
    RedeemHTLCEarly {
        /// The address of the HTLC contract.
        contract_address: Address,

        /// The address of the basic account that will receive the funds.
        htlc_recipient: Address,

        /// The signature corresponding to the `htlc_sender` in the HTLC contract.
        htlc_sender_signature: String,

        /// The signature corresponding to the `htlc_recipient` in the HTLC contract.
        htlc_recipient_signature: String,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Returns a serialized signature that can be used to redeem funds from a HTLC contract using
    /// the `EarlyResolve` method.
    SignRedeemHTLCEarly {
        /// This is the address used to sign the transaction. It corresponds either to the `htlc_sender` or the `htlc_recipient`
        /// in the HTLC contract.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The address of the HTLC contract.
        contract_address: Address,

        /// The address of the basic account that will receive the funds.
        htlc_recipient: Address,

        /// The amount of NIM to be used by the transaction.
        value: Coin,

        /// The associated transaction fee to be paid. If absent it defaults to 0 NIM.
        #[clap(short, long, default_value = "0")]
        fee: Coin,

        /// The block height from which on the transaction could be applied. The maximum amount of blocks the transaction is valid for
        /// is specified in `TRANSACTION_VALIDITY_WINDOW`.
        /// If absent it defaults to the current block height at time of processing.
        #[clap(short, long, default_value_t)]
        validity_start_height: ValidityStartHeight,
    },

    /// Deserializes the given transaction and prints its details.
    GetRawTransactionInfo {
        /// The transaction to be sent in hex string format.
        raw_tx: String,
    },

    /// Sends the given serialized transaction to the network.
    SendRawTransaction {
        /// The transaction to be sent in hex string format.
        raw_tx: String,
    },

    /// Returns whether the consensus is established.
    IsConsensusEstablished {},

    /// Returns the status of the sync process.
    SyncStatus {},

    /* Bridge contract transactions */
    /// Sends a transaction creating a new bridge contract to the network.
    CreateBridge {
        /// The wallet used to sign the transaction and pay the fee.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The owner/operator of the bridge contract.
        owner: Address,

        /// The oracle contract address for state verification.
        oracle_address: Address,

        /// Source chain ID this bridge instance supports.
        source_chain_id: u32,

        /// Hex-encoded ChainConfig structure.
        chain_config: String,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction depositing funds into an existing bridge contract to the network.
    /// The funds are locked for transfer to the bridge's destination chain.
    BridgeDeposit {
        /// The deposit and the fee are sent from this wallet.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The address of the bridge contract.
        bridge_address: Address,

        /// The data (in hex) read by the bridge relayer. It describes where the funds go on the
        /// destination chain.
        data: String,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction releasing funds from a bridge contract to the network.
    /// The release is proven by a burn of the corresponding tokens on the source chain. The fee is
    /// taken from the burned amount, so its value plus its fee must equal the burned amount.
    BridgeRelease {
        /// The target of the burn transaction. This wallet signs the burn proof and receives the
        /// funds. The target wallet must be unlocked prior to this action.
        target_wallet: Address,

        /// The address of the bridge contract.
        bridge_address: Address,

        /// The raw burn transaction (in hex).
        burn_transaction_data: String,

        /// The serialized `AnyMerkleProof` of the burn transaction (in hex).
        merkle_proof: String,

        /// The index of the oracle state the Merkle proof is verified against.
        oracle_state_index: u64,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /* Oracle contract transactions */
    /// Sends a transaction creating a new oracle contract to the network.
    CreateOracle {
        /// The wallet used to sign the transaction and pay the fee.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The owner of the oracle contract.
        owner: Address,

        /// The number of slots of the ring buffer, at most 500. The value must deposit 1,000 NIM
        /// per slot, which withdrawing the oracle returns.
        hash_count: u16,

        /// The hashing algorithm of every hash the oracle stores. It cannot be changed later.
        #[clap(value_enum)]
        hash_algorithm: HashAlgorithm,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },

    /// Sends a transaction appending hashes to an existing oracle contract to the network.
    UpdateOracle {
        /// The fee will be paid from this wallet.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The owner of the oracle contract, who signs the update.
        /// The owner wallet must be unlocked prior to this action.
        owner_wallet: Address,

        /// The address of the oracle contract.
        oracle_address: Address,

        /// The hashing algorithm of the hashes. It must match the one used by the oracle.
        #[clap(value_enum)]
        hash_algorithm: HashAlgorithm,

        /// The hashes to append.
        #[clap(required = true)]
        hashes: Vec<String>,

        #[clap(flatten)]
        tx_commons: TxCommon,
    },

    /// Sends a transaction transferring ownership of an oracle contract to the network.
    ChangeOracleOwner {
        /// The fee will be paid from this wallet.
        /// The sender wallet must be unlocked prior to this action.
        sender_wallet: Address,

        /// The current owner of the oracle contract, who signs the change.
        /// The owner wallet must be unlocked prior to this action.
        owner_wallet: Address,

        /// The address of the oracle contract.
        oracle_address: Address,

        /// The address of the new owner.
        new_owner: Address,

        #[clap(flatten)]
        tx_commons: TxCommon,
    },

    /// Sends a transaction withdrawing `value` of an oracle contract's deposit to the network. The
    /// fee must be zero. Each withdrawal deletes at most 50 of the oracle's written slots, so a
    /// large oracle is withdrawn in several; the one that takes the last of the balance deletes
    /// the contract.
    DeleteOracle {
        /// The owner of the oracle contract, who signs the transaction.
        /// The owner wallet must be unlocked prior to this action.
        owner_wallet: Address,

        /// The address of the oracle contract.
        oracle_address: Address,

        /// The address of the basic account that receives the deposit.
        recipient: Address,

        #[clap(flatten)]
        tx_commons: TxCommonWithValue,
    },
}

impl TransactionCommand {
    fn parse_hash(hash_algorithm: &HashAlgorithm, hash_str: String) -> Result<AnyHash, Error> {
        match hash_algorithm {
            HashAlgorithm::Blake2b => Ok(AnyHash::Blake2b(AnyHash32::from_str(&hash_str)?)),
            HashAlgorithm::Sha256 => Ok(AnyHash::Sha256(AnyHash32::from_str(&hash_str)?)),
            HashAlgorithm::Sha512 => Ok(AnyHash::Sha512(AnyHash64::from_str(&hash_str)?)),
            HashAlgorithm::Keccak256 => Ok(AnyHash::Keccak256(AnyHash32::from_str(&hash_str)?)),
        }
    }
}

#[async_trait]
impl HandleSubcommand for TransactionCommand {
    async fn handle_subcommand(self, client: Client) -> Result<Client, Error> {
        match self {
            TransactionCommand::Basic {
                sender_wallet,
                recipient,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_basic_transaction(
                            sender_wallet,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_basic_transaction(
                            sender_wallet,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::BasicWithData {
                sender_wallet,
                recipient,
                data,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_basic_transaction_with_data(
                            sender_wallet,
                            recipient,
                            data,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_basic_transaction_with_data(
                            sender_wallet,
                            recipient,
                            data,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::NewStaker {
                sender_wallet,
                staker_wallet,
                delegation,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_new_staker_transaction(
                            sender_wallet,
                            staker_wallet,
                            delegation,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_new_staker_transaction(
                            sender_wallet,
                            staker_wallet,
                            delegation,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::AddStake {
                sender_wallet,
                staker_address,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_stake_transaction(
                            sender_wallet,
                            staker_address,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_stake_transaction(
                            sender_wallet,
                            staker_address,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::UpdateStaker {
                sender_wallet,
                staker_wallet,
                new_delegation,
                reactivate_all_stake,
                tx_commons,
            } => {
                if tx_commons.dry {
                    let tx = client
                        .consensus
                        .create_update_staker_transaction(
                            sender_wallet,
                            staker_wallet,
                            new_delegation,
                            reactivate_all_stake,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_update_staker_transaction(
                            sender_wallet,
                            staker_wallet,
                            new_delegation,
                            reactivate_all_stake,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::SetActiveStake {
                sender_wallet,
                staker_wallet,
                new_active_balance,
                tx_commons,
            } => {
                if tx_commons.dry {
                    let tx = client
                        .consensus
                        .create_set_active_stake_transaction(
                            sender_wallet,
                            staker_wallet,
                            new_active_balance,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_set_active_stake_transaction(
                            sender_wallet,
                            staker_wallet,
                            new_active_balance,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::RetireStake {
                sender_wallet,
                staker_wallet,
                retire_stake,
                tx_commons,
            } => {
                if tx_commons.dry {
                    let tx = client
                        .consensus
                        .create_retire_stake_transaction(
                            sender_wallet,
                            staker_wallet,
                            retire_stake,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_retire_stake_transaction(
                            sender_wallet,
                            staker_wallet,
                            retire_stake,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::RemoveStake {
                staker_wallet,
                recipient,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_remove_stake_transaction(
                            staker_wallet,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_remove_stake_transaction(
                            staker_wallet,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }

            TransactionCommand::VestingCreate {
                sender_wallet,
                owner,
                start_time,
                time_step,
                num_steps,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_new_vesting_transaction(
                            sender_wallet,
                            owner,
                            start_time,
                            time_step,
                            num_steps,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_new_vesting_transaction(
                            sender_wallet,
                            owner,
                            start_time,
                            time_step,
                            num_steps,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::VestingRedeem {
                sender_wallet,
                contract_address,
                recipient,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_redeem_vesting_transaction(
                            sender_wallet,
                            contract_address,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_redeem_vesting_transaction(
                            sender_wallet,
                            contract_address,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }

            TransactionCommand::CreateHTLC {
                sender_wallet,
                htlc_sender,
                htlc_recipient,
                hash_root,
                hash_count,
                hash_algorithm,
                timeout,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_new_htlc_transaction(
                            sender_wallet,
                            htlc_sender,
                            htlc_recipient,
                            Self::parse_hash(&hash_algorithm, hash_root)?,
                            hash_count,
                            timeout,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_new_htlc_transaction(
                            sender_wallet,
                            htlc_sender,
                            htlc_recipient,
                            Self::parse_hash(&hash_algorithm, hash_root)?,
                            hash_count,
                            timeout,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::RedeemRegularHTLC {
                sender_wallet,
                contract_address,
                htlc_recipient,
                pre_image,
                hash_root,
                hash_count,
                hash_algorithm,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_redeem_regular_htlc_transaction(
                            sender_wallet,
                            contract_address,
                            htlc_recipient,
                            pre_image,
                            Self::parse_hash(&hash_algorithm, hash_root)?,
                            hash_count,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_redeem_regular_htlc_transaction(
                            sender_wallet,
                            contract_address,
                            htlc_recipient,
                            pre_image,
                            Self::parse_hash(&hash_algorithm, hash_root)?,
                            hash_count,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::RedeemHTLCTimeout {
                sender_wallet,
                contract_address,
                htlc_recipient,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_redeem_timeout_htlc_transaction(
                            sender_wallet,
                            contract_address,
                            htlc_recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_redeem_timeout_htlc_transaction(
                            sender_wallet,
                            contract_address,
                            htlc_recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::RedeemHTLCEarly {
                contract_address,
                htlc_recipient,
                htlc_sender_signature,
                htlc_recipient_signature,

                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_redeem_early_htlc_transaction(
                            contract_address,
                            htlc_recipient,
                            htlc_sender_signature,
                            htlc_recipient_signature,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_redeem_early_htlc_transaction(
                            contract_address,
                            htlc_recipient,
                            htlc_sender_signature,
                            htlc_recipient_signature,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::SignRedeemHTLCEarly {
                sender_wallet,
                contract_address,
                htlc_recipient,
                value,
                fee,
                validity_start_height,
            } => {
                let tx = client
                    .consensus
                    .sign_redeem_early_htlc_transaction(
                        sender_wallet,
                        contract_address,
                        htlc_recipient,
                        value,
                        fee,
                        validity_start_height,
                    )
                    .await?;
                println!("{tx:#?}");
            }
            TransactionCommand::GetRawTransactionInfo { raw_tx } => {
                let tx = client.consensus.get_raw_transaction_info(raw_tx).await?;
                println!("{tx:#?}");
            }
            TransactionCommand::IsConsensusEstablished {} => {
                println!("{:#?}", client.consensus.is_consensus_established().await?);
            }
            TransactionCommand::SyncStatus {} => {
                println!("{:#?}", client.consensus.get_sync_status().await?);
            }
            TransactionCommand::SendRawTransaction { raw_tx } => {
                let tx = client.consensus.send_raw_transaction(raw_tx).await?;
                println!("{tx:#?}");
            }
            TransactionCommand::CreateBridge {
                sender_wallet,
                owner,
                oracle_address,
                source_chain_id,
                chain_config,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_new_bridge_transaction(
                            sender_wallet,
                            owner,
                            oracle_address,
                            source_chain_id,
                            chain_config,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_new_bridge_transaction(
                            sender_wallet,
                            owner,
                            oracle_address,
                            source_chain_id,
                            chain_config,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::CreateOracle {
                sender_wallet,
                owner,
                hash_count,
                hash_algorithm,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_new_oracle_transaction(
                            sender_wallet,
                            owner,
                            hash_count,
                            hash_algorithm.into(),
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_new_oracle_transaction(
                            sender_wallet,
                            owner,
                            hash_count,
                            hash_algorithm.into(),
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::BridgeDeposit {
                sender_wallet,
                bridge_address,
                data,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_bridge_deposit_transaction(
                            sender_wallet,
                            bridge_address,
                            data,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_bridge_deposit_transaction(
                            sender_wallet,
                            bridge_address,
                            data,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::BridgeRelease {
                target_wallet,
                bridge_address,
                burn_transaction_data,
                merkle_proof,
                oracle_state_index,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_bridge_release_transaction(
                            target_wallet,
                            bridge_address,
                            burn_transaction_data,
                            merkle_proof,
                            oracle_state_index,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_bridge_release_transaction(
                            target_wallet,
                            bridge_address,
                            burn_transaction_data,
                            merkle_proof,
                            oracle_state_index,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::UpdateOracle {
                sender_wallet,
                owner_wallet,
                oracle_address,
                hash_algorithm,
                hashes,
                tx_commons,
            } => {
                let hashes = hashes
                    .into_iter()
                    .map(|hash| Self::parse_hash(&hash_algorithm, hash))
                    .collect::<Result<Vec<_>, _>>()?;
                if tx_commons.dry {
                    let tx = client
                        .consensus
                        .create_update_oracle_transaction(
                            sender_wallet,
                            owner_wallet,
                            oracle_address,
                            hashes,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_update_oracle_transaction(
                            sender_wallet,
                            owner_wallet,
                            oracle_address,
                            hashes,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::ChangeOracleOwner {
                sender_wallet,
                owner_wallet,
                oracle_address,
                new_owner,
                tx_commons,
            } => {
                if tx_commons.dry {
                    let tx = client
                        .consensus
                        .create_change_oracle_owner_transaction(
                            sender_wallet,
                            owner_wallet,
                            oracle_address,
                            new_owner,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_change_oracle_owner_transaction(
                            sender_wallet,
                            owner_wallet,
                            oracle_address,
                            new_owner,
                            tx_commons.fee,
                            tx_commons.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
            TransactionCommand::DeleteOracle {
                owner_wallet,
                oracle_address,
                recipient,
                tx_commons,
            } => {
                if tx_commons.common_tx_fields.dry {
                    let tx = client
                        .consensus
                        .create_delete_oracle_transaction(
                            owner_wallet,
                            oracle_address,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{tx:#?}");
                } else {
                    let txid = client
                        .consensus
                        .send_delete_oracle_transaction(
                            owner_wallet,
                            oracle_address,
                            recipient,
                            tx_commons.value,
                            tx_commons.common_tx_fields.fee,
                            tx_commons.common_tx_fields.validity_start_height,
                        )
                        .await?;
                    println!("{txid:#?}");
                }
            }
        }
        Ok(client)
    }
}
