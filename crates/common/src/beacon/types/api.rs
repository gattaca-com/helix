use alloy_primitives::B256;
use helix_types::BlsPublicKeyBytes;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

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
pub struct BeaconBuilderEntry {
    #[serde(with = "serde_utils::quoted_u64")]
    pub index: u64,
    pub builder: BeaconBuilder,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BeaconBuilder {
    pub pubkey: BlsPublicKeyBytes,
    #[serde(deserialize_with = "deserialize_u8_flexible")]
    pub version: u8,
    /// Balance in gwei.
    #[serde(with = "serde_utils::quoted_u64")]
    pub balance: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub deposit_epoch: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub withdrawable_epoch: u64,
}

impl BeaconBuilder {
    /// Matches consensus-spec `is_active_builder` plus the payload-builder version check.
    pub fn is_active(&self, finalized_epoch: u64) -> bool {
        self.version == 0 &&
            self.deposit_epoch < finalized_epoch &&
            self.withdrawable_epoch == u64::MAX
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FinalityCheckpoints {
    pub finalized: BeaconCheckpoint,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BeaconCheckpoint {
    #[serde(with = "serde_utils::quoted_u64")]
    pub epoch: u64,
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

fn deserialize_u8_flexible<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Num(u8),
        Str(String),
    }

    match Repr::deserialize(deserializer)? {
        Repr::Num(v) => Ok(v),
        Repr::Str(s) => {
            if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                u8::from_str_radix(hex, 16).map_err(serde::de::Error::custom)
            } else {
                s.parse::<u8>().map_err(serde::de::Error::custom)
            }
        }
    }
}
