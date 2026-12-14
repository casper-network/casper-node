//! Message pack wire format encoder.
//!
//! This module is used to pin the correct version of message pack used throughout the codebase to
//! our network decoder via `Cargo.toml`; using `tokio_serde::MessagePack` would instead tie it
//! to the dependency specified in `tokio_serde`'s `Cargo.toml`.

use std::{io, pin::Pin};

use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use tokio_serde::{Deserializer, Serializer};

use crate::utils::stacked_serde::deserialize_with_stack;

/// msgpack encoder/decoder for messages.
#[derive(Debug)]
pub struct MessagePackFormat;

impl<M> Serializer<M> for MessagePackFormat
where
    M: Serialize,
{
    // Note: We cast to `io::Error` because of the `Codec::Error: Into<Transport::Error>`
    // requirement.
    type Error = io::Error;

    #[inline]
    fn serialize(self: Pin<&mut Self>, item: &M) -> Result<Bytes, Self::Error> {
        rmp_serde::to_vec(item)
            .map(Into::into)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

impl<M> Deserializer<M> for MessagePackFormat
where
    for<'de> M: Deserialize<'de>,
{
    type Error = io::Error;

    #[inline]
    fn deserialize(self: Pin<&mut Self>, src: &BytesMut) -> Result<M, Self::Error> {
        let mut deserializer = rmp_serde::Deserializer::from_read_ref(src);
        deserialize_with_stack(&mut deserializer)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;

    use bincode::Options;
    use bytes::BytesMut;
    use casper_types::{gens::cl_type_arb, CLType};
    use proptest::prelude::*;
    use tokio_serde::{Deserializer as TokioDeserializer, Serializer as TokioSerializer};

    use super::MessagePackFormat;
    use crate::utils::stacked_serde::StackedDeserialize;

    proptest! {
        #[test]
        fn arbitrary_cl_type_should_round_trip_through_stacked_codecs(cl_type in cl_type_arb()) {
            let serialized = bincode::serialize(&cl_type).expect("should serialize CLType");
            let deserialized = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .allow_trailing_bytes()
                .deserialize_seed(StackedDeserialize::<CLType>::new(), serialized.as_slice())
                .expect("should deserialize CLType through stacked bincode");
            prop_assert_eq!(&deserialized, &cl_type);

            let mut serializer = MessagePackFormat;
            let serialized = TokioSerializer::serialize(Pin::new(&mut serializer), &cl_type)
                .expect("should serialize CLType as msgpack");
            let serialized = BytesMut::from(serialized.as_ref());

            let mut deserializer = MessagePackFormat;
            let deserialized: CLType = TokioDeserializer::deserialize(Pin::new(&mut deserializer), &serialized)
                .expect("should deserialize CLType through stacked msgpack");
            prop_assert_eq!(deserialized, cl_type);
        }
    }
}
