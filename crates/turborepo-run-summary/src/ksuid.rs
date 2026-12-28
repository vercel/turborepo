use std::{
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

use rand::Rng as _;
use serde::{Serialize, Serializer};

const KSUID_EPOCH: i64 = 1_400_000_000;
const BASE_62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Ksuid([u8; 20]);

impl Ksuid {
    pub(crate) fn generate() -> Self {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs()) as i64;
        let timestamp = (seconds - KSUID_EPOCH) as u32;
        let mut bytes = [0u8; 20];
        bytes[..4].copy_from_slice(&timestamp.to_be_bytes());
        bytes[4..].copy_from_slice(&rand::rng().random::<u128>().to_be_bytes());
        Self(bytes)
    }

    fn to_base62(self) -> String {
        let mut number = self.0;
        let mut digits = [0u8; 27];
        for position in (0..digits.len()).rev() {
            let mut remainder = 0u32;
            for byte in &mut number {
                let value = (remainder << 8) | u32::from(*byte);
                *byte = (value / 62) as u8;
                remainder = value % 62;
            }
            digits[position] = BASE_62[remainder as usize];
        }
        digits.iter().map(|&digit| digit as char).collect()
    }
}

impl fmt::Display for Ksuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_base62())
    }
}

impl Serialize for Ksuid {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_base62())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_as_27_base62_characters() {
        let mut ksuid = Ksuid([0; 20]);
        assert_eq!(ksuid.to_string(), "000000000000000000000000000");
        ksuid.0[19] = 1;
        assert_eq!(ksuid.to_string(), "000000000000000000000000001");
        ksuid.0 = [12; 20];
        let id = ksuid.to_string();
        assert_eq!(id.len(), 27);
        assert!(id.bytes().all(|b| BASE_62.contains(&b)));
    }
}
