use crate::instrumentation_profile::{types::*, ParseResult};
use indexmap::IndexMap;
use nom::{
    bytes::complete::take,
    combinator::{map_res, verify},
    error::{ErrorKind, ParseError},
    multi::count,
    number::complete::*,
    Parser,
};
use nom_language::error::{VerboseError, VerboseErrorKind};
use std::borrow::Cow;
use std::convert::TryFrom;
use std::mem::size_of;
use std::sync::Arc;
use tracing::debug;

#[derive(Copy, Clone, Debug)]
struct KeyDataLen {
    key_len: u64,
    data_len: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct HashTable(pub IndexMap<(u64, u64, Arc<str>), InstrProfRecord>);

fn read_key_data_len(input: &[u8]) -> ParseResult<'_, KeyDataLen> {
    let (bytes, key_len) = le_u64(input)?;
    let (bytes, data_len) = map_res(le_u64, usize::try_from).parse(bytes)?;
    let res = KeyDataLen { key_len, data_len };
    Ok((bytes, res))
}

fn read_key(input: &[u8], key_len: usize) -> ParseResult<'_, Cow<'_, str>> {
    if key_len > input.len() {
        Err(nom::Err::Failure(VerboseError::from_error_kind(
            &input[input.len()..],
            ErrorKind::Eof,
        )))
    } else {
        let res = String::from_utf8_lossy(&input[..key_len]);
        Ok((&input[key_len..], res))
    }
}

// Indexed v14 stores the bitmap and uniformity bits as separate word-aligned arrays.
fn read_packed_bytes(input: &[u8]) -> ParseResult<'_, &[u8]> {
    let (input, len) = map_res(le_u64, usize::try_from).parse(input)?;
    let (input, bytes) = take(len)(input)?;
    let (input, _) = take(len.next_multiple_of(8) - len)(input)?;
    Ok((input, bytes))
}

fn read_record(version: u64, input: &[u8]) -> ParseResult<'_, (u64, InstrProfRecord)> {
    let (input, hash) = le_u64(input)?;
    let (input, counts_len) = map_res(le_u64, usize::try_from).parse(input)?;
    if counts_len > input.len() / size_of::<u64>() {
        let errors = vec![(
            input,
            VerboseErrorKind::Context("hash_table value count length exceeds length of input"),
        )];
        return Err(nom::Err::Failure(VerboseError { errors }));
    }
    let (mut input, counts) = count(le_u64, counts_len).parse(input)?;

    let bitmap_bytes = if version >= 14 {
        let (bytes, bitmap) = read_packed_bytes(input)?;
        (input, _) = read_packed_bytes(bytes)?; // Uniformity bits
        bitmap.to_vec()
    } else if version >= 11 {
        // Older bitmaps store each byte in a separate word.
        let (bytes, len) = map_res(le_u64, usize::try_from).parse(input)?;
        let (rest, bitmap) = count(map_res(le_u64, u8::try_from), len).parse(bytes)?;
        input = rest;
        bitmap
    } else {
        Vec::new()
    };
    if version >= 3 {
        // TotalSize includes the eight-byte value profile header, even with no value kinds.
        let (_, total_size) = verify(le_u32, |size: &u32| *size >= 8).parse(input)?;
        (input, _) = take(total_size as usize)(input)?;
    }
    let record = InstrProfRecord {
        counts,
        bitmap_bytes,
        data: None,
    };
    Ok((input, (hash, record)))
}

impl HashTable {
    fn with_capacity(capacity: usize) -> Self {
        Self(IndexMap::with_capacity(capacity))
    }

    /// The record payload precedes the bucket index, whose offset is relative to `input`.
    pub(crate) fn parse(version: u64, input: &[u8], bucket_start: usize) -> ParseResult<'_, Self> {
        let (index, mut payload) = take(bucket_start)(input)?;
        let (bytes, num_buckets) = map_res(le_u64, usize::try_from).parse(index)?;
        debug!("Number of hashtable buckets: {}", num_buckets);
        // Each entry needs at least a name hash and two length fields.
        let max_entries = payload.len() / (3 * size_of::<u64>());
        let (bytes, mut num_entries) =
            verify(le_u64, |n: &u64| *n <= max_entries as u64).parse(bytes)?;
        debug!("Number of entries: {}", num_entries);
        // A sequential scan does not use the offsets, but the full index must be present.
        take(num_buckets.saturating_mul(size_of::<u64>()))(bytes)?;

        let mut result = Self::with_capacity(num_entries as usize);
        while num_entries > 0 {
            let (bytes, entries) = result.parse_bucket(version, payload, num_entries)?;
            payload = bytes;
            num_entries = entries;
        }
        let consumed = bucket_start - payload.len();
        Ok((&input[consumed..], result))
    }

    fn parse_bucket<'a>(
        &mut self,
        version: u64,
        input: &'a [u8],
        mut num_entries: u64,
    ) -> ParseResult<'a, u64> {
        let (bytes, num_items_in_bucket) =
            verify(le_u16, |items: &u16| u64::from(*items) <= num_entries).parse(input)?;
        debug!(
            "Number of items in bucket: {}, input remaining: {}",
            num_items_in_bucket,
            input.len()
        );
        let mut remaining = bytes;
        for _i in 0..num_items_in_bucket {
            let (bytes, name_hash) = le_u64(remaining)?;
            debug!("Name hash: {}", name_hash);
            let (bytes, lens) = read_key_data_len(bytes)?;
            let (bytes, key) = read_key(bytes, lens.key_len as usize)?;
            debug!("lengths: {:?} and key: {}", lens, key);
            if lens.data_len == 0 || lens.data_len % 8 != 0 {
                let errors = vec![(
                    bytes,
                    VerboseErrorKind::Context("expected nonempty, 8-byte aligned table data"),
                )];
                return Err(nom::Err::Failure(VerboseError { errors }));
            }
            // An entry counts one name, with a record for each structural hash.
            let (bytes, mut records) = take(lens.data_len)(bytes)?;
            let name: Arc<str> = Arc::from(key.as_ref());
            while !records.is_empty() {
                let (rest, (hash, value)) = read_record(version, records)?;
                debug!("hash: {}, value: {:?}", hash, value);
                self.0.insert((hash, name_hash, name.clone()), value);
                records = rest;
            }
            num_entries -= 1;

            remaining = bytes;
        }
        Ok((remaining, num_entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An indexed record ends with a value profile after all padded arrays.
    /// Neither uniformity bits nor alignment bytes are MC/DC observations.
    #[test]
    fn indexed_bitmap_layouts() {
        for version in 11..=14 {
            let mut words = vec![42u64, 1, 5, 3];
            if version < 14 {
                words.extend([0x80, 0, 0x29]);
            } else {
                words.extend([0x290080, 2, 0xabcd]);
            }
            words.push(8); // empty value profile
            let bytes: Vec<_> = words.into_iter().flat_map(u64::to_le_bytes).collect();
            let (rest, (_, record)) = read_record(version, &bytes).expect("valid indexed record");
            assert_eq!(record.bitmap_bytes, [0x80, 0, 0x29]);
            assert!(rest.is_empty());
            for end in 32..bytes.len() {
                assert!(read_record(version, &bytes[..end]).is_err());
            }
        }
    }
}
