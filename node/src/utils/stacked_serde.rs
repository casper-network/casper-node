use std::marker::PhantomData;

use serde::{
    de::{DeserializeSeed, Deserializer},
    Deserialize,
};

const STACK_RED_ZONE: usize = 64 * 1024;
const STACK_SIZE: usize = 2 * 1024 * 1024;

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

impl<'de, T> DeserializeSeed<'de> for StackedDeserialize<T>
where
    T: Deserialize<'de>,
{
    type Value = T;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        T::deserialize(serde_stacker::Deserializer {
            de: deserializer,
            red_zone: STACK_RED_ZONE,
            stack_size: STACK_SIZE,
        })
    }
}
