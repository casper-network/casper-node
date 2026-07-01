use std::marker::PhantomData;

use casper_types::{DESERIALIZATION_STACK_RED_ZONE, DESERIALIZATION_STACK_SEGMENT_SIZE};
use serde::{
    de::{DeserializeSeed, Deserializer},
    Deserialize,
};

/// Deserializes a value through `serde_stacker` while preserving the underlying format.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StackedDeserialize<T> {
    _marker: PhantomData<fn() -> T>,
}

impl<T> StackedDeserialize<T> {
    pub(crate) fn new() -> Self {
        StackedDeserialize {
            _marker: PhantomData,
        }
    }
}

pub(crate) fn deserialize_with_stack<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(serde_stacker::Deserializer {
        de: deserializer,
        red_zone: DESERIALIZATION_STACK_RED_ZONE,
        stack_size: DESERIALIZATION_STACK_SEGMENT_SIZE,
    })
}

impl<'de, T> DeserializeSeed<'de> for StackedDeserialize<T>
where
    T: Deserialize<'de>,
{
    type Value = T;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_stack(deserializer)
    }
}
