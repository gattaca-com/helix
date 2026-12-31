use alloy_primitives::B256;
use helix_types::BlsPublicKeyBytes;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::beacon::error::ApiError;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(bound = "T: Serialize + serde::de::DeserializeOwned")]
#[serde(untagged)]
pub enum ApiResult<T: Serialize + DeserializeOwned> {
    Ok(T),
    Err(ApiError),
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(bound = "T: Serialize + serde::de::DeserializeOwned")]
pub struct BeaconResponse<T: Serialize + DeserializeOwned> {
    pub data: T,
    #[serde(flatten)]
    pub meta: FxHashMap<String, serde_json::Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BuilderSummary {
    #[serde(with = "serde_utils::quoted_u64")]
    pub index: u64,
    pub status: BuilderStatus,
    pub builder: BeaconBuilder,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BeaconBuilder {
    pub pubkey: BlsPublicKeyBytes,
    #[serde(with = "serde_utils::quoted_u8")]
    pub version: u8,
    /// Balance in gwei.
    #[serde(with = "serde_utils::quoted_u64")]
    pub balance: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuilderStatus {
    Pending,
    Active,
    Exited,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BeaconHeaderData {
    pub root: B256,
    pub header: SignedBeaconHeader,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SignedBeaconHeader {
    pub message: BeaconHeaderMessage,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BeaconHeaderMessage {
    #[serde(with = "serde_utils::quoted_u64")]
    pub slot: u64,
    pub state_root: B256,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BuilderPendingPayment {
    pub withdrawal: BuilderPendingWithdrawal,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BuilderPendingWithdrawal {
    #[serde(with = "serde_utils::quoted_u64")]
    pub amount: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub builder_index: u64,
}
