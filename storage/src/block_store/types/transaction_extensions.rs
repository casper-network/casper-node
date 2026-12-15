use std::fmt::{self, Display, Formatter};

use datasize::DataSize;
use serde::{Deserialize, Serialize};

use casper_types::{
    bytesrepr::{self, FromBytes, ToBytes, U8_SERIALIZED_LENGTH},
    TimeDiff, Timestamp,
};

const V1_TAG: u8 = 0;

/// Node-local data about a transaction which is not part of the transaction itself, stored by
/// transaction hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, DataSize, Serialize, Deserialize)]
pub enum TransactionExtensions {
    /// Version 1.
    V1(TransactionExtensionsV1),
}

/// Version 1 of [`TransactionExtensions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, DataSize, Serialize, Deserialize)]
pub struct TransactionExtensionsV1 {
    /// The timestamp of the transaction.
    timestamp: Timestamp,
    /// The time to live of the transaction.
    ttl: TimeDiff,
}

impl TransactionExtensions {
    /// Returns new transaction extensions holding the given timestamp and TTL.
    pub fn new(timestamp: Timestamp, ttl: TimeDiff) -> Self {
        TransactionExtensions::V1(TransactionExtensionsV1 { timestamp, ttl })
    }

    /// Returns the timestamp of the transaction.
    pub fn timestamp(&self) -> Timestamp {
        match self {
            TransactionExtensions::V1(v1) => v1.timestamp,
        }
    }

    /// Returns the time to live of the transaction.
    pub fn ttl(&self) -> TimeDiff {
        match self {
            TransactionExtensions::V1(v1) => v1.ttl,
        }
    }

    /// Returns the timestamp and time to live of the transaction.
    pub fn subjective_expiration_data(&self) -> (Timestamp, TimeDiff) {
        (self.timestamp(), self.ttl())
    }

    /// Returns the time at which the transaction expires.
    pub fn expires(&self) -> Timestamp {
        self.timestamp().saturating_add(self.ttl())
    }
}

impl Display for TransactionExtensions {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "transaction extensions (timestamp {}, ttl {})",
            self.timestamp(),
            self.ttl()
        )
    }
}

impl ToBytes for TransactionExtensions {
    fn write_bytes(&self, writer: &mut Vec<u8>) -> Result<(), bytesrepr::Error> {
        match self {
            TransactionExtensions::V1(v1) => {
                writer.push(V1_TAG);
                v1.timestamp.write_bytes(writer)?;
                v1.ttl.write_bytes(writer)
            }
        }
    }

    fn to_bytes(&self) -> Result<Vec<u8>, bytesrepr::Error> {
        let mut buffer = bytesrepr::allocate_buffer(self)?;
        self.write_bytes(&mut buffer)?;
        Ok(buffer)
    }

    fn serialized_length(&self) -> usize {
        U8_SERIALIZED_LENGTH
            + match self {
                TransactionExtensions::V1(v1) => {
                    v1.timestamp.serialized_length() + v1.ttl.serialized_length()
                }
            }
    }
}

impl FromBytes for TransactionExtensions {
    fn from_bytes(bytes: &[u8]) -> Result<(Self, &[u8]), bytesrepr::Error> {
        let (tag, remainder) = u8::from_bytes(bytes)?;
        match tag {
            V1_TAG => {
                let (timestamp, remainder) = Timestamp::from_bytes(remainder)?;
                let (ttl, remainder) = TimeDiff::from_bytes(remainder)?;
                Ok((
                    TransactionExtensions::V1(TransactionExtensionsV1 { timestamp, ttl }),
                    remainder,
                ))
            }
            _ => Err(bytesrepr::Error::Formatting),
        }
    }
}

#[cfg(test)]
mod tests {
    use casper_types::testing::TestRng;

    use super::*;

    #[test]
    fn bytesrepr_roundtrip() {
        let rng = &mut TestRng::new();
        let extensions =
            TransactionExtensions::new(Timestamp::random(rng), TimeDiff::from_seconds(60));
        bytesrepr::test_serialization_roundtrip(&extensions);
        // The encoding is self-delimiting, so records can follow one another.
        let other = TransactionExtensions::new(Timestamp::random(rng), TimeDiff::from_seconds(1));
        bytesrepr::test_serialization_roundtrip(&vec![extensions, other]);
    }

    #[test]
    fn should_reject_unknown_version() {
        let extensions = TransactionExtensions::new(Timestamp::zero(), TimeDiff::from_seconds(60));
        let mut bytes = extensions.to_bytes().unwrap();
        bytes[0] = V1_TAG + 1;
        assert!(TransactionExtensions::from_bytes(&bytes).is_err());
    }
}
