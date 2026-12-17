pub use networks::{
    checkpoint_mismatch, verify_election_checkpoint, HardcodedElection, NetworkId, NetworkInfo,
};
use nimiq_block::Block;
use nimiq_hash::Blake2bHash;

pub mod networks;

/// Whether `genesis` commits to transaction history from before it.
///
/// A chain migrated from proof of work sets the genesis history root to the root of the migrated
/// history. A chain that started at genesis leaves it at the default.
pub fn genesis_commits_to_history(genesis: &Block) -> bool {
    *genesis.history_root() != Blake2bHash::default()
}

#[cfg(test)]
mod tests {
    use nimiq_database::mdbx::MdbxDatabase;
    use nimiq_genesis_builder::GenesisBuilder;

    use super::*;

    fn genesis(history_root: Option<Blake2bHash>) -> Block {
        let mut builder = GenesisBuilder::from_config_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/genesis/unit-albatross.toml"
        ))
        .unwrap();
        if let Some(history_root) = history_root {
            builder.with_history_root(history_root);
        }
        builder
            .generate(MdbxDatabase::new_volatile(Default::default()).unwrap())
            .unwrap()
            .block
    }

    #[test]
    fn genesis_with_history_root_commits_to_history() {
        assert!(genesis_commits_to_history(&genesis(Some(
            Blake2bHash::from([1u8; 32])
        ))));
    }

    #[test]
    fn genesis_without_history_root_commits_to_no_history() {
        assert!(!genesis_commits_to_history(&genesis(None)));
    }
}
