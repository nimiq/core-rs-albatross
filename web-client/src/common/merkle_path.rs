use js_sys::Uint8Array;
use nimiq_hash::Blake2bHash;
use nimiq_serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

/// A Merkle path consisting of a sequence of hashes that can be used to verify the inclusion of a leaf in a Merkle tree.
#[wasm_bindgen]
pub struct MerklePath {
    inner: nimiq_utils::merkle::Blake2bMerklePath,
}

#[wasm_bindgen]
impl MerklePath {
    /// Returns the hashes in the Merkle path.
    #[wasm_bindgen(getter, unchecked_return_type = "ReturnType<Uint8Array['slice']>[]")]
    pub fn hashes(&self) -> Vec<Uint8Array> {
        self.inner
            .hashes()
            .iter()
            .map(|hash| hash.serialize_to_vec().as_slice().into())
            .collect()
    }

    /// Returns the length of the Merkle path.
    #[wasm_bindgen(getter)]
    pub fn length(&self) -> usize {
        self.inner.len()
    }

    /// Computes the Merkle root of the path given a leaf hash.
    #[wasm_bindgen(js_name = computeRoot, unchecked_return_type = "ReturnType<Uint8Array['slice']>")]
    pub fn compute_root(&self, leaf: &[u8]) -> Result<Vec<u8>, JsError> {
        let leaf_hash = Blake2bHash::deserialize_from_vec(leaf)
            .map_err(|_| JsError::new("Failed to deserialize leaf: not a Blake2b hash"))?;
        Ok(self.inner.compute_root(&leaf_hash).serialize_to_vec())
    }

    /// Serializes the Merkle path into a byte array.
    #[wasm_bindgen(unchecked_return_type = "ReturnType<Uint8Array['slice']>")]
    pub fn serialize(&self) -> Vec<u8> {
        self.inner.serialize_to_vec()
    }

    /// Deserializes a Merkle path from a byte array.
    pub fn deserialize(data: &[u8]) -> Result<MerklePath, JsError> {
        nimiq_utils::merkle::Blake2bMerklePath::deserialize_from_vec(data)
            .map(|path| path.into())
            .map_err(|err| JsError::new(&format!("Failed to deserialize MerklePath: {}", err)))
    }
}

impl From<nimiq_utils::merkle::Blake2bMerklePath> for MerklePath {
    fn from(path: nimiq_utils::merkle::Blake2bMerklePath) -> Self {
        MerklePath { inner: path }
    }
}
