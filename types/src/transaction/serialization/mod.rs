mod field;
use alloc::vec::Vec;
use field::Field;

use crate::bytesrepr::{
    self, Bytes, Error, FromBytes, ToBytes, U32_SERIALIZED_LENGTH, U8_SERIALIZED_LENGTH,
};

pub struct CalltableSerializationEnvelopeBuilder {
    fields: Vec<Field>,
    expected_payload_sizes: Vec<usize>,
    bytes: Vec<u8>,
    current_field_index: usize,
    current_offset: usize,
}

impl CalltableSerializationEnvelopeBuilder {
    pub fn new(
        expected_payload_sizes: Vec<usize>,
    ) -> Result<CalltableSerializationEnvelopeBuilder, Error> {
        let number_of_fields = expected_payload_sizes.len();
        let fields_size = Field::serialized_vec_size(number_of_fields);
        let bytes_of_payload_size = expected_payload_sizes.iter().sum::<usize>();
        let payload_and_vec_overhead: usize = U32_SERIALIZED_LENGTH + bytes_of_payload_size; // u32 for the overhead of serializing a vec
        let mut payload_buffer =
            bytesrepr::allocate_buffer_for_size(fields_size + payload_and_vec_overhead)?;
        payload_buffer.extend(vec![0; fields_size]); // Making room for the call table
        payload_buffer.extend((bytes_of_payload_size as u32).to_bytes()?); // Writing down number of bytes that are in the payload
        Ok(CalltableSerializationEnvelopeBuilder {
            fields: Vec::with_capacity(number_of_fields),
            expected_payload_sizes,
            bytes: payload_buffer,
            current_field_index: 0,
            current_offset: 0,
        })
    }

    pub fn add_field<T: ToBytes + ?Sized>(
        mut self,
        field_index: u16,
        value: &T,
    ) -> Result<Self, Error> {
        let current_field_index = self.current_field_index;
        if current_field_index >= self.expected_payload_sizes.len() {
            //We wrote more fields than expected
            return Err(Error::NotRepresentable);
        }
        let fields = &mut self.fields;
        if current_field_index > 0 && fields[current_field_index - 1].index >= field_index {
            //Need to make sure we write fields in ascending order of tab index
            return Err(Error::NotRepresentable);
        }
        let size = self.expected_payload_sizes[current_field_index];
        let bytes_before = self.bytes.len();
        value.write_bytes(&mut self.bytes)?;
        fields.push(Field::new(field_index, self.current_offset as u32));
        self.current_field_index += 1;
        self.current_offset += size;
        let bytes_after = self.bytes.len();
        let wrote_bytes = bytes_after - bytes_before;
        if wrote_bytes == 0 {
            //We don't allow writing empty fields
            return Err(Error::NotRepresentable);
        }
        if wrote_bytes != size {
            //The written field occupied different amount of bytes than declared
            return Err(Error::NotRepresentable);
        }
        Ok(self)
    }

    pub fn binary_payload_bytes(mut self) -> Result<Vec<u8>, Error> {
        if self.current_field_index != self.expected_payload_sizes.len() {
            //We didn't write all the fields we expected
            return Err(Error::NotRepresentable);
        }
        let write_at_slice = &mut self.bytes[0..];
        let calltable_bytes = self.fields.to_bytes()?;
        for (pos, byte) in calltable_bytes.into_iter().enumerate() {
            write_at_slice[pos] = byte;
        }
        Ok(self.bytes)
    }
}

pub struct CalltableSerializationEnvelope {
    fields: Vec<Field>,
    bytes: Bytes,
}

impl CalltableSerializationEnvelope {
    pub fn estimate_size(field_sizes: Vec<usize>) -> usize {
        let number_of_fields = field_sizes.len();
        let payload_in_bytes: usize = field_sizes.iter().sum();
        let mut size = U32_SERIALIZED_LENGTH + U32_SERIALIZED_LENGTH; // Overhead of the fields vec and bytes vec
        size += number_of_fields * Field::serialized_length();
        size += payload_in_bytes * U8_SERIALIZED_LENGTH;
        size
    }

    pub fn start_consuming(&self) -> Result<Option<CalltableFieldsIterator<'_>>, Error> {
        if self.fields.is_empty() {
            return Ok(None);
        }
        let field = &self.fields[0];
        if field.offset != 0 {
            // The call table must start at the beginning of the payload. Checked here too (in
            // addition to `validate_fields`, called from `from_bytes`) as defense in depth
            // in case anything else ever constructs a `CalltableSerializationEnvelope` directly.
            return Err(Error::Formatting);
        }
        let expected_size = if self.fields.len() == 1 {
            self.bytes.len()
        } else {
            self.fields[1].offset as usize
        };
        if expected_size == 0 {
            // We don't accept fields that have 0 length.
            return Err(Error::Formatting);
        }
        Ok(Some(CalltableFieldsIterator {
            index_in_fields_vec: 0,
            expected_size,
            field,
            bytes: &self.bytes,
            parent: self,
        }))
    }

    /// constructs CalltableSerializationEnvelope from input data.
    /// Bear in mind that `max_expected_fields` means the number of all fields ever used in the type
    /// that is being deserialized using CalltableSerializationEnvelope. Historical data stored
    /// in the chain might have fields that are not currently supported but they are structurally in
    /// the binary data stored to disk and we shouldn't loose them when deserializing.
    pub fn try_from_bytes(
        max_expected_fields: u32,
        input_bytes: &[u8],
    ) -> Result<(CalltableSerializationEnvelope, &[u8]), Error> {
        if input_bytes.len() < U32_SERIALIZED_LENGTH {
            //The first "thing" in the bytes of the payload should be a `fields` vector. We want to
            // check the number of entries in that vector to avoid field pumping. If the
            // payload doesn't have u32 size of bytes in it, then it's malformed.
            return Err(Error::Formatting);
        }
        let (number_of_fields, _) = u32::from_bytes(input_bytes)?;
        if number_of_fields > max_expected_fields {
            return Err(Error::Formatting);
        }
        let (fields, remainder) = Vec::<Field>::from_bytes(input_bytes)?;
        let (bytes, remainder) = Bytes::from_bytes(remainder)?;
        validate_fields(max_expected_fields, &fields)?;
        Ok((CalltableSerializationEnvelope { fields, bytes }, remainder))
    }
}

/// Checks that:
/// * field indexes are monotonically ascending
/// * fields start at offset 0
/// * offset is monotonically ascending (no 0-length fields)
/// * no field index is >= max_expected_fields
///
/// These checks are load-bearing. We will not be able to reproduce the transaction hash and check
/// the signature if we don't enforce strict fields layout
fn validate_fields(max_expected_fields: u32, fields: &[Field]) -> Result<(), Error> {
    let mut previous_offset = 0u32;
    let mut previous_index: Option<u16> = None;
    for (position, field) in fields.iter().enumerate() {
        if field.index as u32 >= max_expected_fields {
            return Err(Error::Formatting);
        }
        if let Some(previous_index) = previous_index {
            if field.index <= previous_index {
                return Err(Error::Formatting);
            }
        }
        if position == 0 {
            if field.offset != 0 {
                return Err(Error::Formatting);
            }
        } else if field.offset <= previous_offset {
            return Err(Error::Formatting);
        }
        previous_offset = field.offset;
        previous_index = Some(field.index);
    }
    Ok(())
}

pub struct CalltableFieldsIterator<'a> {
    index_in_fields_vec: usize,
    expected_size: usize,
    field: &'a Field,
    bytes: &'a [u8],
    parent: &'a CalltableSerializationEnvelope,
}

impl<'a> CalltableFieldsIterator<'a> {
    pub fn verify_index(&self, expected_index: u16) -> Result<(), Error> {
        let field = self.field;
        if field.index != expected_index {
            return Err(Error::Formatting);
        }
        Ok(())
    }

    /// Returns the calltable field index this iterator is currently positioned at.
    ///
    /// Used to detect optional trailing fields written by newer encoders.
    pub fn field_index(&self) -> u16 {
        self.field.index
    }

    pub fn deserialize_and_maybe_next<T: FromBytes>(
        &self,
    ) -> Result<(T, Option<CalltableFieldsIterator<'a>>), Error> {
        let (t, maybe_window) = self.step()?;
        Ok((t, maybe_window))
    }

    // The next window only borrows from the parent envelope, so the returned
    // iterator is tied to the envelope's data lifetime rather than to the
    // borrow of `self`. This lets callers keep iterating after the window
    // they inspected is dropped.
    fn step<T: FromBytes>(&self) -> Result<(T, Option<CalltableFieldsIterator<'a>>), Error> {
        let (t, remainder) = T::from_bytes(self.bytes)?;
        let parent_fields = &self.parent.fields;
        let parent_fields_len = parent_fields.len();
        let is_last_field = self.index_in_fields_vec == parent_fields_len - 1;
        if remainder.len() + self.expected_size != self.bytes.len() {
            //The field occupied different amount of bytes than expected
            return Err(Error::Formatting);
        }
        if !is_last_field {
            let next_field_index = self.index_in_fields_vec + 1;
            let next_field = &parent_fields[next_field_index]; // We already checked that this index exists
            let is_next_field_last = next_field_index == parent_fields_len - 1;
            let expected_size = if is_next_field_last {
                if remainder.is_empty() {
                    // We don't accept fields that have 0 length.
                    return Err(Error::Formatting);
                }
                remainder.len()
            } else {
                let next_offset = parent_fields[next_field_index + 1].offset;
                let current_offset = parent_fields[next_field_index].offset;
                if next_offset <= current_offset {
                    // Offsets must be strictly increasing; this also rejects 0-length fields.
                    // Since this is already checked, the subtraction below can't underflow.
                    return Err(Error::Formatting);
                }
                (next_offset - current_offset) as usize
            };
            let next_window = CalltableFieldsIterator {
                index_in_fields_vec: next_field_index,
                expected_size,
                field: next_field,
                bytes: remainder,
                parent: self.parent,
            };
            Ok((t, Some(next_window)))
        } else {
            if !remainder.is_empty() {
                //The payload of BinaryPayload should contain only the serialized, there should be
                // no trailing bytes after consuming all the fields.
                return Err(Error::Formatting);
            }
            Ok((t, None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CalltableSerializationEnvelope, CalltableSerializationEnvelopeBuilder, Field};
    use crate::bytesrepr::*;

    #[test]
    fn binary_payload_should_serialize_fields() {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U32_SERIALIZED_LENGTH,
            U16_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let bytes = binary_payload
            .add_field(0, &(254_u8))
            .unwrap()
            .add_field(1, &(u32::MAX))
            .unwrap()
            .add_field(2, &(555_u16))
            .unwrap()
            .binary_payload_bytes()
            .unwrap();
        let (payload, remainder) =
            CalltableSerializationEnvelope::try_from_bytes(3, &bytes).unwrap();
        assert!(remainder.is_empty());
        assert_eq!(
            payload.fields,
            vec![Field::new(0, 0), Field::new(1, 1), Field::new(2, 5)]
        );
        let bytes = &payload.bytes;
        let (first_value, remainder) = u8::from_bytes(bytes).unwrap();
        let (second_value, remainder) = u32::from_bytes(remainder).unwrap();
        let (third_value, remainder) = u16::from_bytes(remainder).unwrap();
        assert!(remainder.is_empty());
        assert_eq!(first_value, 254);
        assert_eq!(second_value, u32::MAX);
        assert_eq!(third_value, 555);
    }

    #[test]
    fn binary_payload_should_fail_to_deserialzie_if_more_then_expected_fields() {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U32_SERIALIZED_LENGTH,
            U16_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let bytes = binary_payload
            .add_field(0, &(254_u8))
            .unwrap()
            .add_field(1, &(u32::MAX))
            .unwrap()
            .add_field(2, &(555_u16))
            .unwrap()
            .binary_payload_bytes()
            .unwrap();
        let res = CalltableSerializationEnvelope::try_from_bytes(2, &bytes);
        assert!(res.is_err())
    }

    #[test]
    fn binary_payload_should_fail_to_serialize_if_field_indexes_not_unique() {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U32_SERIALIZED_LENGTH,
            U16_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let res = binary_payload
            .add_field(0, &(254_u8))
            .unwrap()
            .add_field(0, &(u32::MAX));
        assert!(res.is_err())
    }

    #[test]
    fn binary_payload_should_fail_to_serialize_if_field_indexes_not_sequential() {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U32_SERIALIZED_LENGTH,
            U16_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let res = binary_payload
            .add_field(1, &(254_u8))
            .unwrap()
            .add_field(0, &(u32::MAX));
        assert!(res.is_err())
    }

    #[test]
    fn binary_payload_should_fail_to_serialize_if_proposed_fields_size_is_smaller_than_declaration()
    {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U32_SERIALIZED_LENGTH,
            U16_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let res = binary_payload
            .add_field(0, &(254_u8))
            .unwrap()
            .add_field(1, &(u16::MAX));
        assert!(res.is_err())
    }

    #[test]
    fn binary_payload_should_fail_to_serialize_if_proposed_fields_size_is_greater_than_declaration()
    {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U16_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let res = binary_payload
            .add_field(0, &(254_u8))
            .unwrap()
            .add_field(1, &(u32::MAX));
        assert!(res.is_err())
    }

    #[test]
    fn binary_payload_should_fail_to_serialize_if_proposed_a_field_with_zero_bytes() {
        struct FunkyType {}
        impl ToBytes for FunkyType {
            fn to_bytes(&self) -> Result<Vec<u8>, Error> {
                Ok(Vec::new())
            }

            fn serialized_length(&self) -> usize {
                0
            }
        }
        let funky_instance = FunkyType {};
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            funky_instance.serialized_length(),
        ])
        .unwrap();
        let res = binary_payload
            .add_field(0, &(254_u8))
            .unwrap()
            .add_field(1, &(funky_instance));
        assert!(res.is_err())
    }

    #[test]
    fn from_bytes_rejects_non_monotonic_field_offsets_instead_of_panicking() {
        // Field 2's offset (0) is smaller than field 1's offset (100): computing field 1's
        // length as `fields[2].offset - fields[1].offset` would underflow.
        let fields = vec![Field::new(0, 0), Field::new(1, 100), Field::new(2, 0)];
        let bytes = call_table_bytes(fields, vec![0u8; 100]);
        let result = CalltableSerializationEnvelope::try_from_bytes(3, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_duplicate_field_offsets() {
        let fields = vec![Field::new(0, 0), Field::new(1, 0)];
        let bytes = call_table_bytes(fields, vec![0u8; 4]);
        let result = CalltableSerializationEnvelope::try_from_bytes(2, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_fields_not_starting_at_zero() {
        let fields = vec![Field::new(0, 4), Field::new(1, 8)];
        let bytes = call_table_bytes(fields, vec![0u8; 8]);
        let result = CalltableSerializationEnvelope::try_from_bytes(2, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_out_of_order_field_indexes() {
        // Offsets are well-formed, but index 1 comes before index 0 -- something
        // `CalltableSerializationEnvelopeBuilder::add_field` refuses to ever write.
        let fields = vec![Field::new(1, 0), Field::new(0, 4)];
        let bytes = call_table_bytes(fields, vec![0u8; 8]);
        let result = CalltableSerializationEnvelope::try_from_bytes(2, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_duplicate_field_indexes() {
        // Offsets are well-formed, but both fields claim index 0.
        let fields = vec![Field::new(0, 0), Field::new(0, 4)];
        let bytes = call_table_bytes(fields, vec![0u8; 8]);
        let result = CalltableSerializationEnvelope::try_from_bytes(2, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_field_index_out_of_range_for_max_expected_fields() {
        // Offsets and index ordering are both well-formed, but index 2 is out of range for a type
        // whose largest variant only ever has 2 fields (i.e. valid indexes are 0 and 1) -- no
        // legitimate encoder of this type could ever have produced it.
        let fields = vec![Field::new(0, 0), Field::new(2, 4)];
        let bytes = call_table_bytes(fields, vec![0u8; 8]);
        let result = CalltableSerializationEnvelope::try_from_bytes(2, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_accepts_well_formed_offsets() {
        let binary_payload = CalltableSerializationEnvelopeBuilder::new(vec![
            U8_SERIALIZED_LENGTH,
            U32_SERIALIZED_LENGTH,
        ])
        .unwrap();
        let bytes = binary_payload
            .add_field(0, &(1_u8))
            .unwrap()
            .add_field(1, &(2_u32))
            .unwrap()
            .binary_payload_bytes()
            .unwrap();
        assert!(CalltableSerializationEnvelope::try_from_bytes(2, &bytes).is_ok());
    }

    #[test]
    fn from_bytes_rejects_zero_length_middle_field() {
        // Field 1's offset (4) equals field 2's offset (4): field 1 would be a 0-length field.
        let fields = vec![Field::new(0, 0), Field::new(1, 4), Field::new(2, 4)];
        let bytes = call_table_bytes(fields, vec![0u8; 8]);
        let result = CalltableSerializationEnvelope::try_from_bytes(3, &bytes);
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_zero_length_last_field() {
        // The offset table ([0, 4]) is well-formed, but the raw payload is exactly 4 bytes, so
        // after consuming field 0 (a u32) nothing is left for field 1: it would be a 0-length
        // field, which no legitimate encoder can ever produce (`add_field` rejects 0-length
        // writes). `from_bytes` itself can't catch this -- it only looks at the `fields` table,
        // not at how many bytes actually get consumed -- so this has to be caught while walking
        // the fields via `start_consuming`/`deserialize_and_maybe_next`.
        let fields = vec![Field::new(0, 0), Field::new(1, 4)];
        let bytes = call_table_bytes(fields, vec![0u8; 4]);
        let (envelope, remainder) =
            CalltableSerializationEnvelope::try_from_bytes(2, &bytes).unwrap();
        assert!(remainder.is_empty());
        let window = envelope.start_consuming().unwrap().unwrap();
        let result = window.deserialize_and_maybe_next::<u32>();
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn from_bytes_rejects_zero_length_only_field() {
        let fields = vec![Field::new(0, 0)];
        let bytes = call_table_bytes(fields, vec![]);
        let (envelope, remainder) =
            CalltableSerializationEnvelope::try_from_bytes(1, &bytes).unwrap();
        assert!(remainder.is_empty());
        assert!(matches!(envelope.start_consuming(), Err(Error::Formatting)));
    }

    #[test]
    fn start_consuming_rejects_offsets_not_starting_at_zero_without_validate_fields() {
        let envelope = CalltableSerializationEnvelope {
            fields: vec![Field::new(0, 4), Field::new(1, 8)],
            bytes: Bytes::from(vec![0u8; 8]),
        };
        assert!(matches!(envelope.start_consuming(), Err(Error::Formatting)));
    }

    #[test]
    fn start_consuming_rejects_zero_length_first_field_without_validate_fields() {
        let envelope = CalltableSerializationEnvelope {
            fields: vec![Field::new(0, 0), Field::new(1, 0)],
            bytes: Bytes::from(vec![0u8; 4]),
        };
        assert!(matches!(envelope.start_consuming(), Err(Error::Formatting)));
    }

    #[test]
    fn step_rejects_non_monotonic_offsets_without_validate_fields() {
        let envelope = CalltableSerializationEnvelope {
            fields: vec![Field::new(0, 0), Field::new(1, 100), Field::new(2, 0)],
            bytes: Bytes::from(vec![0u8; 100]),
        };
        let window = envelope.start_consuming().unwrap().unwrap();
        let result = window.deserialize_and_maybe_next::<[u8; 100]>();
        assert!(matches!(result, Err(Error::Formatting)));
    }

    #[test]
    fn step_rejects_zero_length_last_field_without_validate_fields() {
        let envelope = CalltableSerializationEnvelope {
            fields: vec![Field::new(0, 0), Field::new(1, 4)],
            bytes: Bytes::from(vec![0u8; 4]),
        };
        let window = envelope.start_consuming().unwrap().unwrap();
        let result = window.deserialize_and_maybe_next::<u32>();
        assert!(matches!(result, Err(Error::Formatting)));
    }

    fn call_table_bytes(fields: Vec<Field>, payload: Vec<u8>) -> Vec<u8> {
        let mut bytes = fields.to_bytes().unwrap();
        bytes.extend(Bytes::from(payload).to_bytes().unwrap());
        bytes
    }
}
