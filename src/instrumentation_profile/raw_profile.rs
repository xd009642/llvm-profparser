use crate::instrumentation_profile::*;
use crate::util::parse_string_ref;
use core::hash::Hash;
use nom::bytes::complete::take;
use nom::combinator::{eof, verify};
use nom::error::{ErrorKind, ParseError};
use nom::number::complete::{u16 as nom_u16, u32 as nom_u32, u64 as nom_u64};
use nom::number::Endianness;
use nom::{Err, Input, Parser};
use rustc_hash::FxHashMap;
use std::convert::TryInto;
use std::fmt::{Debug, Display};
use std::mem::size_of;
use std::sync::Arc;
use tracing::{debug, trace};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum RawProfileError {
    Eof,
    UnrecognizedFormat,
    BadMagic(u64),
    UnsupportedVersion(usize),
    UnsupportedHashType,
    TooLarge,
    Truncated,
    Malformed,
    UnknownFunction,
    HashMismatch,
    CountMismatch,
    CounterOverflow,
    ValueSiteCountMismatch,
    CompressFailed,
    UncompressFailed,
    EmptyRawProfile,
}

pub(crate) const INSTR_PROF_NAME_SEP: char = '\u{1}';

pub type RawInstrProf32 = RawInstrProf<u32>;
pub type RawInstrProf64 = RawInstrProf<u64>;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RawInstrProf<T>
where
    T: MemoryWidthExt,
{
    header: Header,
    data: Vec<ProfileData<T>>,
    records: Vec<InstrProfRecord>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Header {
    endianness: Endianness,
    pub version: u64,
    pub binary_ids_len: u64,
    pub data_len: u64,
    pub padding_bytes_before_counters: u64,
    pub counters_len: u64,
    pub padding_bytes_after_counters: u64,
    pub names_len: u64,
    pub counters_delta: u64,
    pub names_delta: u64,
    pub value_kind_last: u64,
    pub num_bitmap_bytes: u64,
    pub padding_bytes_after_bitmap_bytes: u64,
    pub bitmap_delta: u64,
    pub num_vtables: u64,
    pub vnames_size: u64,
    /// Raw profile version 11 (LLVM 23) added uniform-counter fields.
    pub num_uniform_counters: u64,
    pub padding_bytes_after_uniform_counters: u64,
    pub uniform_counters_delta: u64,
}

impl Header {
    #[inline(always)]
    fn version(&self) -> u64 {
        self.version & !VARIANT_MASKS_ALL
    }

    #[inline(always)]
    fn has_byte_coverage(&self) -> bool {
        (self.version & VARIANT_MASK_BYTE_COVERAGE) != 0
    }

    #[inline(always)]
    fn ir_profile(&self) -> bool {
        (self.version & VARIANT_MASK_IR_PROF) != 0
    }

    #[inline(always)]
    fn csir_profile(&self) -> bool {
        (self.version & VARIANT_MASK_CSIR_PROF) != 0
    }

    #[inline(always)]
    fn function_entry_only(&self) -> bool {
        (self.version & VARIANT_MASK_FUNCTION_ENTRY_ONLY) != 0
    }

    #[inline(always)]
    fn memory_profile(&self) -> bool {
        (self.version & VARIANT_MASK_MEMORY_PROFILE) != 0
    }

    #[inline(always)]
    fn counter_size(&self) -> usize {
        if self.has_byte_coverage() {
            1
        } else {
            8
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ProfileData<T> {
    name_ref: u64,
    func_hash: u64,
    counter_ptr: T,
    /// Raw profile version 11 (LLVM 23).
    uniform_counter_ptr: Option<T>,
    bitmap_ptr: Option<T>,
    function_addr: T,
    values_ptr_expr: T,
    num_counters: u32,
    // Indirect calls, memory operation sizes, and (since v10) vtable targets.
    num_value_sites: [u16; 3],
    /// Raw profile version 11 (LLVM 23).
    offload_device_wave_size: u16,
    num_bitmap_bytes: u32,
}

impl Header {
    pub fn max_counters_len(&self) -> i64 {
        ((8 * self.counters_len) + self.padding_bytes_after_counters) as i64
    }
}

/// Trait to represent memory widths. Currently just 32 or 64 bit. This implements Into<u64> so if
/// we ever move beyond 64 bit systems this code will have to change to Into<u128> or whatever the
/// next thing is.
pub trait MemoryWidthExt:
    Debug + Copy + Clone + Eq + PartialEq + Hash + Ord + PartialOrd + Display + Into<u64>
{
    const MAGIC: u64;

    // Select a function pointer up front. nom's endian-aware parsers capture
    // the byte order in a closure, which cannot be returned as a fn pointer.
    fn nom_parse_fn<I>(endianness: Endianness) -> fn(_: I) -> IResult<I, Self, VerboseError<I>>
    where
        I: Input<Item = u8>;
}

impl MemoryWidthExt for u32 {
    const MAGIC: u64 = (255 << 56)
        | ('l' as u64) << 48
        | ('p' as u64) << 40
        | ('r' as u64) << 32
        | ('o' as u64) << 24
        | ('f' as u64) << 16
        | ('R' as u64) << 8
        | 129;

    fn nom_parse_fn<I>(endianness: Endianness) -> fn(_: I) -> IResult<I, Self, VerboseError<I>>
    where
        I: Input<Item = u8>,
    {
        match endianness {
            Endianness::Big => nom::number::complete::be_u32,
            Endianness::Little => nom::number::complete::le_u32,
            Endianness::Native => |input| nom_u32(Endianness::Native)(input),
        }
    }
}
impl MemoryWidthExt for u64 {
    const MAGIC: u64 = (255 << 56)
        | ('l' as u64) << 48
        | ('p' as u64) << 40
        | ('r' as u64) << 32
        | ('o' as u64) << 24
        | ('f' as u64) << 16
        | ('r' as u64) << 8
        | 129;

    fn nom_parse_fn<I>(endianness: Endianness) -> fn(_: I) -> IResult<I, Self, VerboseError<I>>
    where
        I: Input<Item = u8>,
    {
        match endianness {
            Endianness::Big => nom::number::complete::be_u64,
            Endianness::Little => nom::number::complete::le_u64,
            Endianness::Native => |input| nom_u64(Endianness::Native)(input),
        }
    }
}

fn file_endianness<T>(magic: &[u8; 8]) -> Endianness
where
    T: MemoryWidthExt,
{
    // native endian and reversed endian
    let provided = u64::from_le_bytes(*magic);
    if provided == T::MAGIC {
        Endianness::Little
    } else if provided.swap_bytes() == T::MAGIC {
        Endianness::Big
    } else {
        unreachable!("Invalid magic provided");
    }
}

impl<T> RawInstrProf<T>
where
    T: MemoryWidthExt,
{
    fn read_raw_counts<'a>(
        header: &Header,
        data: &ProfileData<T>,
        bytes: &'a [u8],
    ) -> ParseResult<'a, InstrProfRecord> {
        let num_counters = data.num_counters as usize;
        let width = header.counter_size();
        if num_counters == 0 || num_counters > bytes.len() / width {
            return Err(Err::Failure(VerboseError::from_error_kind(
                bytes,
                ErrorKind::Satisfy,
            )));
        }
        let (raw, rest) = bytes.split_at(num_counters * width);
        let counts = if header.has_byte_coverage() {
            raw.iter().map(|&byte| u64::from(byte == 0)).collect()
        } else {
            raw.chunks_exact(size_of::<u64>())
                .map(|chunk| {
                    let counter = chunk.try_into().expect("exactly eight counter bytes");
                    match header.endianness {
                        Endianness::Little => u64::from_le_bytes(counter),
                        Endianness::Big => u64::from_be_bytes(counter),
                        Endianness::Native => u64::from_ne_bytes(counter),
                    }
                })
                .collect()
        };
        Ok((
            rest,
            InstrProfRecord {
                counts,
                ..Default::default()
            },
        ))
    }

    fn read_value_profiling_data<'a>(
        header: &Header,
        data: &ProfileData<T>,
        bytes: &'a [u8],
        targets: &FxHashMap<u64, u64>,
    ) -> ParseResult<'a, Option<Box<ValueProfDataRecord>>> {
        let mut remaining_sites = data.num_value_sites;
        if remaining_sites == [0; 3] {
            return Ok((bytes, None));
        }

        // TotalSize includes the header. Bound all reads to this function's block.
        let endian = header.endianness;
        let (bytes, size) = verify(nom_u32(endian), |&size| size >= 8).parse(bytes)?;
        let (rest, block) = take((size - 4) as usize)(bytes)?;
        let kinds = remaining_sites.iter().filter(|&&n| n != 0).count();
        let (mut input, _) = verify(nom_u32(endian), |&n| n as usize == kinds).parse(block)?;
        let mut values = ValueProfDataRecord::default();
        for _ in 0..kinds {
            let (bytes, kind) =
                verify(nom_u32(endian), |&k| (k as usize) < remaining_sites.len()).parse(input)?;
            // Each kind must appear once with the site count from the data record.
            let expected = std::mem::take(&mut remaining_sites[kind as usize]);
            let (bytes, n) =
                verify(nom_u32(endian), |&n| n > 0 && n == u32::from(expected)).parse(bytes)?;
            let (bytes, counts) = take(n as usize)(bytes)?;
            (input, _) = take(get_num_padding_bytes(n.into()))(bytes)?;

            let output = match kind {
                0 => &mut values.indirect_callsites,
                1 => &mut values.mem_op_sizes,
                _ => {
                    // Vtable targets have no representation in ValueProfDataRecord.
                    let entries: usize = counts.iter().map(|&n| usize::from(n)).sum();
                    (input, _) = take(entries * 16)(input)?;
                    continue;
                }
            };
            for &count in counts {
                let mut site = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let (bytes, raw) = nom_u64(endian)(input)?;
                    let (bytes, count) = nom_u64(endian)(bytes)?;
                    input = bytes;
                    // Match text profiles' name hashes and zero for external callees.
                    let value = if kind == ValueKind::IndirectCallTarget as u32 {
                        targets.get(&raw).copied().unwrap_or(0)
                    } else {
                        raw
                    };
                    site.push(InstrProfValueData { value, count });
                }
                output.push(site);
            }
        }
        eof(input)?;
        Ok((rest, Some(Box::new(values))))
    }
}

impl<T> InstrProfReader for RawInstrProf<T>
where
    T: MemoryWidthExt,
{
    type Header = Header;

    fn parse_bytes(mut input: &[u8]) -> ParseResult<'_, InstrumentationProfile> {
        if !input.is_empty() {
            let (bytes, header) = Self::parse_header(input)?;
            let mut result = InstrumentationProfile::with_capacity(header.data_len as usize);
            // LLVM 11 and 12 are version 5. LLVM 13 is version 7
            let version_num = header.version();
            result.version = Some(version_num);
            result.is_ir = header.ir_profile();
            result.has_csir = header.csir_profile();
            if version_num > 7 {
                result.is_byte_coverage = header.has_byte_coverage();
                result.fn_entry_only = header.function_entry_only();
                result.memory_profiling = header.memory_profile();
            }
            if bytes.len() < header.binary_ids_len as usize {
                return Err(nom::Err::Failure(VerboseError::from_error_kind(
                    &bytes[bytes.len()..],
                    ErrorKind::Eof,
                )));
            }
            input = &bytes[(header.binary_ids_len as usize)..];
            let data_start = input.len();
            let mut data_section = Vec::with_capacity(header.data_len as usize);
            for _ in 0..header.data_len {
                let (bytes, data) = ProfileData::<T>::parse(input, &header)?;
                debug!("Parsed data section {:?}", data);
                data_section.push((data, data_start - input.len()));
                // LLVM aligns each ProfileData record to eight bytes even with 32-bit
                // pointers. Its tail padding also counts towards the next record's offset.
                let padding = get_num_padding_bytes((input.len() - bytes.len()) as u64);
                (input, _) = take(padding)(bytes)?;
            }
            let (bytes, _) = take(header.padding_bytes_before_counters as usize)(input)?;
            let width = header.counter_size();
            if header.counters_len > (bytes.len() / width) as u64 {
                return Err(Err::Failure(VerboseError::from_error_kind(
                    bytes,
                    ErrorKind::Eof,
                )));
            }
            let (counter_section, bytes) = bytes.split_at(header.counters_len as usize * width);
            let (bytes, _) = take(header.padding_bytes_after_counters as usize)(bytes)?;
            if header.num_bitmap_bytes > bytes.len() as u64 {
                return Err(Err::Failure(VerboseError::from_error_kind(
                    bytes,
                    ErrorKind::Eof,
                )));
            }
            let (bitmap_section, bytes) = bytes.split_at(header.num_bitmap_bytes as usize);
            let (bytes, _) = take(header.padding_bytes_after_bitmap_bytes as usize)(bytes)?;

            let mut counters = Vec::with_capacity(data_section.len());
            for (data, data_offset) in &data_section {
                // Before v8 both pointers are absolute. Since v8 CounterPtr is
                // relative to this record and CountersDelta to the first one.
                let delta = if version_num >= 8 {
                    header.counters_delta.wrapping_sub(*data_offset as u64)
                } else {
                    header.counters_delta
                };
                let offset = data.counter_ptr.into().wrapping_sub(delta);
                trace!("Reading raw counts at offset {}", offset);
                if offset > counter_section.len() as u64 {
                    return Err(Err::Failure(VerboseError::from_error_kind(
                        counter_section,
                        ErrorKind::Satisfy,
                    )));
                }
                let (_, mut record) =
                    Self::read_raw_counts(&header, data, &counter_section[offset as usize..])?;
                if data.num_bitmap_bytes != 0 {
                    result.bitmap_encoding = Some(if version_num == 9 {
                        BitmapEncoding::TruthTable
                    } else {
                        BitmapEncoding::Compact
                    });
                    // BitmapPtr is relative to this record, BitmapDelta to the first.
                    // Functions without MC/DC have no usable pointer.
                    let ptr = data
                        .bitmap_ptr
                        .expect("bitmap size and pointer introduced together");
                    let delta = header.bitmap_delta.wrapping_sub(*data_offset as u64);
                    let offset = ptr.into().wrapping_sub(delta);
                    let len = u64::from(data.num_bitmap_bytes);
                    if offset.saturating_add(len) > header.num_bitmap_bytes {
                        return Err(Err::Failure(VerboseError::from_error_kind(
                            bitmap_section,
                            ErrorKind::Verify,
                        )));
                    }
                    record.bitmap_bytes =
                        bitmap_section[offset as usize..][..len as usize].to_vec();
                }
                debug!("Read counter record {:?}", record);
                counters.push(record);
            }

            // Raw v11 places uniform counters between the padded bitmap and the names.
            let uniform_counters_size =
                (header.num_uniform_counters as usize).saturating_mul(size_of::<u64>());
            let (bytes, _) = take(uniform_counters_size)(bytes)?;
            let (bytes, _) = take(header.padding_bytes_after_uniform_counters as usize)(bytes)?;

            let (bytes, mut names_section) = take(header.names_len as usize)(bytes)?;
            // The linker can reorder records independently of the names, even
            // when both sections have the same number of entries. NameRef uses
            // the first eight MD5 bytes as a little-endian u64 on every target.
            while !names_section.is_empty() {
                // Windows ARM profiles can include zero padding at name block boundaries.
                if names_section[0] == 0 {
                    names_section = &names_section[1..];
                    continue;
                }
                let (rest, names) = parse_string_ref(names_section)?;
                debug!(
                    "Complete names string: '{}'. Read {} bytes",
                    names,
                    names_section.len() - rest.len()
                );
                names_section = rest;
                for name in names.split(INSTR_PROF_NAME_SEP) {
                    debug!("Symbol name parsed: '{}'", name);
                    result
                        .symtab
                        .add_func_name(Arc::from(name), Some(Endianness::Little));
                }
            }
            let padding = get_num_padding_bytes(header.names_len);
            let (bytes, _) = take(padding)(bytes)?;
            // Vtable records (hash, pointer, size) and their names precede value data.
            let vtable_size = (8 + size_of::<T>() + 4).next_multiple_of(8);
            let (bytes, _) =
                take((header.num_vtables as usize).saturating_mul(vtable_size))(bytes)?;
            let (bytes, _) = take(header.vnames_size as usize)(bytes)?;
            (input, _) = take(get_num_padding_bytes(header.vnames_size))(bytes)?;

            let mut targets = FxHashMap::default();
            if data_section
                .iter()
                .any(|(data, _)| data.num_value_sites[0] != 0)
            {
                for (data, _) in &data_section {
                    let address = data.function_addr.into();
                    if address != 0 {
                        targets.insert(address, data.name_ref);
                    }
                }
            }
            for ((data, _), mut record) in data_section.iter().zip(counters.drain(..)) {
                (input, record.data) =
                    Self::read_value_profiling_data(&header, data, input, &targets)?;
                let name = result.symtab.names.get(&data.name_ref).cloned();
                let (hash, name_hash) = if name.is_some() {
                    (Some(data.func_hash), Some(data.name_ref))
                } else {
                    (None, None)
                };
                debug!("Parsed record: {:?} {:?} {:?}", name, hash, record);

                result.push_record_without_symtab(NamedInstrProfRecord {
                    name,
                    name_hash,
                    hash,
                    record,
                });
            }
            Ok((input, result))
        } else {
            // Okay return an error here
            todo!()
        }
    }

    fn parse_header(input: &[u8]) -> ParseResult<'_, Self::Header> {
        if Self::has_format(input) {
            let endianness = file_endianness::<T>(&input[..8].try_into().unwrap());
            let (bytes, version) = nom_u64(endianness)(&input[8..])?;
            debug!("Profraw version: {}", version & !VARIANT_MASKS_ALL);
            let (bytes, binary_ids_len) = if (version & !VARIANT_MASKS_ALL) >= 7 {
                nom_u64(endianness)(bytes)?
            } else {
                (bytes, 0)
            };
            let (bytes, data_len) = nom_u64(endianness)(bytes)?;
            let (bytes, padding_bytes_before_counters) = nom_u64(endianness)(bytes)?;
            let (bytes, counters_len) = nom_u64(endianness)(bytes)?;
            let (bytes, padding_bytes_after_counters) = nom_u64(endianness)(bytes)?;

            let (bytes, num_bitmap_bytes, padding_bytes_after_bitmap_bytes) =
                if (version & !VARIANT_MASKS_ALL) >= 9 {
                    let (bytes, num_bitmap_bytes) = nom_u64(endianness)(bytes)?;
                    let (bytes, num_bitmap_padding_bytes) = nom_u64(endianness)(bytes)?;
                    (bytes, num_bitmap_bytes, num_bitmap_padding_bytes)
                } else {
                    (bytes, 0, 0)
                };

            // Raw profile version 11 (LLVM 23) inserts three uint64 fields here, before
            // NamesSize. Without reading them every subsequent field is off by 24 bytes.
            let (
                bytes,
                num_uniform_counters,
                padding_bytes_after_uniform_counters,
                uniform_counters_delta,
            ) = if (version & !VARIANT_MASKS_ALL) >= 11 {
                let (bytes, num_uniform_counters) = nom_u64(endianness)(bytes)?;
                let (bytes, padding_after) = nom_u64(endianness)(bytes)?;
                let (bytes, uniform_delta) = nom_u64(endianness)(bytes)?;
                (bytes, num_uniform_counters, padding_after, uniform_delta)
            } else {
                (bytes, 0, 0, 0)
            };

            let (bytes, names_len) = nom_u64(endianness)(bytes)?;
            let (bytes, counters_delta) = nom_u64(endianness)(bytes)?;

            let (bytes, bitmap_delta) = if (version & !VARIANT_MASKS_ALL) >= 9 {
                let (bytes, bitmap_delta) = nom_u64(endianness)(bytes)?;
                (bytes, bitmap_delta)
            } else {
                (bytes, 0)
            };

            let (bytes, names_delta) = nom_u64(endianness)(bytes)?;

            let (bytes, num_vtables, vnames_size) = if (version & !VARIANT_MASKS_ALL) >= 10 {
                let (bytes, num_vtables) = nom_u64(endianness)(bytes)?;
                let (bytes, vnames_len) = nom_u64(endianness)(bytes)?;
                (bytes, num_vtables, vnames_len)
            } else {
                (bytes, 0, 0)
            };

            let (bytes, value_kind_last) = nom_u64(endianness)(bytes)?;

            let result = Header {
                endianness,
                version,
                binary_ids_len,
                data_len,
                padding_bytes_before_counters,
                counters_len,
                padding_bytes_after_counters,
                names_len,
                counters_delta,
                names_delta,
                value_kind_last,
                num_bitmap_bytes,
                padding_bytes_after_bitmap_bytes,
                bitmap_delta,
                num_vtables,
                vnames_size,
                num_uniform_counters,
                padding_bytes_after_uniform_counters,
                uniform_counters_delta,
            };
            debug!("Read header {:?}", result);
            Ok((bytes, result))
        } else {
            //Err(Err::Failure(Error::new(input, ErrorKind::IsNot)))
            Err(Err::Failure(VerboseError::from_error_kind(
                input,
                ErrorKind::IsNot,
            )))
        }
    }

    fn has_format(mut input: impl Read) -> bool {
        let mut buffer: [u8; 8] = [0; 8];
        if input.read_exact(&mut buffer).is_ok() {
            let magic = u64::from_ne_bytes(buffer);
            T::MAGIC == magic || T::MAGIC == magic.swap_bytes()
        } else {
            false
        }
    }
}

impl<T> ProfileData<T>
where
    T: MemoryWidthExt,
{
    fn parse<'a>(
        bytes: &'a [u8],
        header: &Header,
    ) -> IResult<&'a [u8], Self, VerboseError<&'a [u8]>> {
        let endianness = header.endianness;
        let parse = T::nom_parse_fn(endianness);

        let (bytes, name_ref) = nom_u64(endianness)(bytes)?;
        let (bytes, func_hash) = nom_u64(endianness)(bytes)?;
        let (bytes, counter_ptr) = parse(bytes)?;
        // v11 (LLVM 23) inserts UniformCounterPtr between CounterPtr and BitmapPtr.
        let (bytes, uniform_counter_ptr) = if header.version() >= 11 {
            let (bytes, p) = parse(bytes)?;
            (bytes, Some(p))
        } else {
            (bytes, None)
        };
        let (bytes, bitmap_ptr) = if header.version() > 8 {
            let (bytes, bitmap_ptr) = parse(bytes)?;
            (bytes, Some(bitmap_ptr))
        } else {
            (bytes, None)
        };
        let (bytes, function_addr) = parse(bytes)?;
        let (bytes, values_ptr_expr) = parse(bytes)?;
        let (bytes, num_counters) = nom_u32(endianness)(bytes)?;
        let sites_start = bytes.len();
        let (bytes, calls) = nom_u16(endianness)(bytes)?;
        let (bytes, mem_ops) = nom_u16(endianness)(bytes)?;
        let (bytes, vtables) = if header.version() >= 10 && header.value_kind_last >= 2 {
            nom_u16(endianness)(bytes)?
        } else {
            (bytes, 0)
        };
        let (bytes, offload_device_wave_size) = if header.version() >= 11 {
            nom_u16(endianness)(bytes)?
        } else {
            (bytes, 0)
        };
        let (bytes, num_bitmap_bytes) = if header.version() > 8 {
            // Align NumBitmapBytes after the optional uint16 fields.
            let len = sites_start - bytes.len();
            let (bytes, _) = take(len.next_multiple_of(4) - len)(bytes)?;
            nom_u32(endianness)(bytes)?
        } else {
            (bytes, 0)
        };

        Ok((
            bytes,
            Self {
                name_ref,
                func_hash,
                counter_ptr,
                uniform_counter_ptr,
                bitmap_ptr,
                function_addr,
                values_ptr_expr,
                num_counters,
                num_value_sites: [calls, mem_ops, vtables],
                offload_device_wave_size,
                num_bitmap_bytes,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pointer fields use the profile's width and byte order, even when they
    /// differ from the host's.
    #[test]
    fn pointer_width_and_byte_order() {
        let short = 0x12345678u32;
        let long = 0x123456789abcdef0u64;
        for (order, word, bytes) in [
            (Endianness::Big, short.to_be_bytes(), long.to_be_bytes()),
            (Endianness::Little, short.to_le_bytes(), long.to_le_bytes()),
            (Endianness::Native, short.to_ne_bytes(), long.to_ne_bytes()),
        ] {
            let input = word.as_slice();
            assert_eq!(u32::nom_parse_fn(order)(input), Ok((&input[4..], short)));
            let input = bytes.as_slice();
            assert_eq!(u64::nom_parse_fn(order)(input), Ok((&input[8..], long)));
        }
    }

    /// Raw indirect targets are process addresses. The same callees must be
    /// identifiable by name hash across runs, in their respective call sites.
    #[test]
    fn raw_indirect_calls_resolve_target_names() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/profdata/llvm-22/thinlto_indirect_call_promotion.profraw");
        let profile = crate::parse(path).expect("parse ThinLTO profile");
        let caller = profile
            .find_record_by_name("_Z11global_funcv")
            .expect("profiled caller");
        let data = caller.record.data.as_ref().expect("indirect calls");
        assert_eq!(data.indirect_callsites.len(), 2);
        for (site, name) in data
            .indirect_callsites
            .iter()
            .zip(["lib.cc;_ZL7callee0v", "_Z7callee1v"])
        {
            assert_eq!(site.len(), 1);
            assert_eq!((site[0].value, site[0].count), (compute_hash(name), 1));
        }
    }

    /// A v7 function with an external call and two memory operation sites.
    /// The first memory site has no observations but still occupies a slot.
    #[test]
    fn raw_value_kinds_preserve_counters_and_empty_sites() {
        let mut bytes = Vec::new();
        for word in [u64::MAGIC, 7, 0, 1, 0, 2, 0, 10, 48, 0, 1] {
            bytes.extend(word.to_le_bytes());
        }
        for word in [compute_hash("function"), 7, 48, 0, 0] {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend(2u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(5u64.to_le_bytes());
        bytes.extend(3u64.to_le_bytes());
        bytes.extend(b"\x08\x00function\0\0\0\0\0\0");
        let block_start = bytes.len();
        for word in [72u32, 2, 0, 1] {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend([1, 0, 0, 0, 0, 0, 0, 0]);
        bytes.extend(0x1234u64.to_le_bytes());
        bytes.extend(3u64.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        bytes.extend([0, 1, 0, 0, 0, 0, 0, 0]);
        bytes.extend(16u64.to_le_bytes());
        bytes.extend(4u64.to_le_bytes());

        let profile = crate::parse_bytes(&bytes).expect("valid raw value profile");
        let record = &profile.records()[0];
        assert_eq!(record.counts(), &[5, 3]);
        let data = record.record.data.as_ref().expect("value data");
        let call = &data.indirect_callsites[0][0];
        assert_eq!((call.value, call.count), (0, 3));
        assert!(data.mem_op_sizes[0].is_empty());
        let size = &data.mem_op_sizes[1][0];
        assert_eq!((size.value, size.count), (16, 4));

        // A short block must not borrow a count from the next record.
        bytes[block_start..block_start + 4].copy_from_slice(&64u32.to_le_bytes());
        assert!(crate::parse_bytes(&bytes).is_err());
    }

    /// Once the magic identifies a raw profile, a short read anywhere in this
    /// single-profile fixture must return an error.
    #[test]
    fn truncated_raw_profile_returns_error() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/profdata/llvm-15/basic.profraw");
        let bytes = std::fs::read(path).expect("read raw profile fixture");
        crate::parse_bytes(&bytes).expect("complete raw profile");
        for len in 8..bytes.len() {
            assert!(
                crate::parse_bytes(&bytes[..len]).is_err(),
                "prefix length {}",
                len
            );
        }
    }

    /// Windows ARM can include zero padding around and between name blocks (#35).
    #[test]
    fn padded_raw_profile_names() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/profdata/llvm-15/basic.profraw");
        let mut bytes = std::fs::read(path).expect("read v8 profile");
        // The fixture has an 88-byte header, one 48-byte record and one counter.
        let names_start = 88 + 48 + 8;
        assert_eq!(&bytes[names_start..], b"\x04\0main\0\0");
        for names in [
            &b"\0\0\0\x04\0main\0\0\0"[..],
            &b"\x03\0foo\0\x04\0main"[..],
        ] {
            bytes[56..64].copy_from_slice(&(names.len() as u64).to_le_bytes());
            bytes.truncate(names_start);
            bytes.extend_from_slice(names);
            bytes.resize(bytes.len().next_multiple_of(8), 0);

            let profile = crate::parse_bytes(&bytes).expect("padded names section");
            let main = profile.find_record_by_name("main").expect("resolved main");
            assert_eq!(main.counts(), &[1]);
            assert!(!profile.symtab.contains(compute_hash("")));
        }
    }

    /// A linker can reorder data records independently of the names section.
    /// Two structural versions can also share a NameRef while another name is unused.
    #[test]
    fn raw_record_names_follow_name_refs() {
        for (second_name, names) in [("bar", b"bar\x01foo"), ("foo", b"foo\x01bar")] {
            // LLVM v7, two 48-byte records and one counter per record.
            let mut bytes = Vec::new();
            for value in [u64::MAGIC, 7, 0, 2, 0, 2, 0, 9, 0x1000, 0, 1] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            for (name, hash, ptr) in [("foo", 1, 0x1000), (second_name, 2, 0x1008)] {
                for value in [compute_hash(name), hash, ptr, 0, 0] {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                bytes.extend_from_slice(&1u32.to_le_bytes());
                bytes.extend_from_slice(&[0; 4]);
            }
            bytes.extend_from_slice(&10u64.to_le_bytes());
            bytes.extend_from_slice(&20u64.to_le_bytes());
            bytes.extend_from_slice(&[7, 0]);
            bytes.extend_from_slice(names);
            bytes.extend_from_slice(&[0; 7]);

            let profile = crate::parse_bytes(&bytes).expect("valid v7 raw profile");
            let records = profile.records();
            assert_eq!(records[0].name(), Some("foo"));
            assert_eq!(records[0].hash, Some(1));
            assert_eq!(records[0].counts(), &[10]);
            assert_eq!(records[1].name(), Some(second_name));
            assert_eq!(records[1].hash, Some(2));
            assert_eq!(records[1].counts(), &[20]);
            assert_eq!(profile.symtab.get(compute_hash("bar")), Some("bar"));
        }
    }

    /// In v7 the two absolute counter pointers can select disjoint ranges out of order.
    #[test]
    fn raw_v7_counters_follow_absolute_pointers() {
        let mut bytes = Vec::new();
        for word in [u64::MAGIC, 7, 0, 2, 0, 3, 0, 5, 0x1000, 0, 1] {
            bytes.extend(word.to_le_bytes());
        }
        for (name, ptr, len) in [("a", 0x1008, 2u32), ("b", 0x1000, 1)] {
            for word in [compute_hash(name), 7, ptr, 0, 0] {
                bytes.extend(word.to_le_bytes());
            }
            bytes.extend(len.to_le_bytes());
            bytes.extend([0; 4]);
        }
        for count in [23u64, 2, 5] {
            bytes.extend(count.to_le_bytes());
        }
        bytes.extend(b"\x03\x00a\x01b\0\0\0");
        let profile = crate::parse_bytes(&bytes).expect("valid raw profile");
        assert_eq!(
            profile.find_record_by_name("a").expect("record a").counts(),
            &[2, 5]
        );
        assert_eq!(
            profile.find_record_by_name("b").expect("record b").counts(),
            &[23]
        );
    }

    /// NameRef has the same value on both targets even though the raw profile
    /// stores it in the target's byte order.
    #[test]
    fn big_endian_raw_profile_resolves_names_with_unused_symbols() {
        // LLVM v7, one 48-byte record. Clang emits this NameRef for foo on s390x.
        let name_ref: u64 = 0x5cf8_c24c_db18_bdac;
        let mut bytes = Vec::new();
        for value in [u64::MAGIC, 7, 0, 1, 0, 1, 0, 12, 48, 0, 1] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        for value in [name_ref, 0x1234, 48, 0, 0] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&42u64.to_be_bytes());
        bytes.extend_from_slice(b"\x0a\x00unused\x01foo\0\0\0\0");

        let profile = crate::parse_bytes(&bytes).expect("valid big-endian raw profile");
        let record = &profile.records()[0];
        assert_eq!(record.name(), Some("foo"));
        assert_eq!(record.hash, Some(0x1234));
        assert_eq!(record.counts(), &[42]);
        assert_eq!(profile.find_record_by_hash(name_ref), Some(record));
    }

    /// On 32-bit targets these records have 36 bytes of fields and four bytes
    /// of padding before the next record or the counter section.
    #[test]
    fn raw32_records_include_tail_padding() {
        // CounterPtr became record-relative in v8.
        for (version, second_ptr) in [(5u64, 0x1008u32), (7, 0x1008), (8, 0x1008 - 40)] {
            let mut bytes = Vec::new();
            bytes.extend(u32::MAGIC.to_le_bytes());
            bytes.extend(version.to_le_bytes());
            if version >= 7 {
                bytes.extend(0u64.to_le_bytes()); // BinaryIdsSize
            }
            for word in [2u64, 0, 2, 0, 5, 0x1000, 0x2000, 1] {
                bytes.extend(word.to_le_bytes());
            }
            for (name, hash, ptr) in [("a", 0x100u64, 0x1000), ("b", 0x101, second_ptr)] {
                bytes.extend(compute_hash(name).to_le_bytes());
                bytes.extend(hash.to_le_bytes());
                bytes.extend(ptr.to_le_bytes());
                bytes.extend([0; 8]); // FunctionPointer and Values
                bytes.extend(1u32.to_le_bytes());
                bytes.extend([0; 4]); // NumValueSites
                bytes.extend([0; 4]); // Tail padding
            }
            bytes.extend(5u64.to_le_bytes());
            bytes.extend(7u64.to_le_bytes());
            bytes.extend(b"\x03\x00a\x01b\0\0\0");

            let profile = crate::parse_bytes(&bytes).expect("valid 32-bit raw profile");
            let records = profile.records();
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].name(), Some("a"));
            assert_eq!(records[0].counts(), &[5]);
            assert_eq!(records[1].name(), Some("b"));
            assert_eq!(records[1].counts(), &[7]);
        }
    }

    // Two 64-byte v10 records, followed by five counters and the names "a" and "b".
    // Offsets are in bytes from the counter section, but CounterPtr is record-relative.
    fn v10_profile(a_offset: u64, b_offset: u64, counts: [u64; 5]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let delta = 2 * 64u64;
        let header = [u64::MAGIC, 10, 0, 2, 0, 5, 0, 0, 0, 5, delta, 0, 0, 0, 0, 1];
        for value in header {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for (name, ptr, num_counters) in [
            ("a", delta + a_offset, 2u32),
            ("b", delta - 64 + b_offset, 3),
        ] {
            for value in [compute_hash(name), 0x99, ptr, 0, 0, 0] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&num_counters.to_le_bytes());
            bytes.extend_from_slice(&[0; 12]);
        }
        for count in counts {
            bytes.extend_from_slice(&count.to_le_bytes());
        }
        bytes.extend_from_slice(b"\x03\x00a\x01b\x00\x00\x00");
        bytes
    }

    /// The bitmap is ordered b, a even though the 32-bit data records are a, b.
    /// The bytes retain their order on a big-endian target.
    #[test]
    fn raw_bitmaps_follow_relative_pointers() {
        // LLVM 18 raw v9, two 48-byte records, two counters and three bitmap bytes.
        let mut bytes = Vec::new();
        for word in [u32::MAGIC, 9, 0, 2, 0, 2, 0, 3, 5, 5, 96, 112, 0, 1] {
            bytes.extend(word.to_be_bytes());
        }
        for (name, counter, bitmap, len) in [("a", 96u32, 113, 2), ("b", 104 - 48, 112 - 48, 1)] {
            bytes.extend(compute_hash(name).to_be_bytes());
            bytes.extend(7u64.to_be_bytes());
            for word in [counter, bitmap, 0, 0, 1, 0, len, 0] {
                bytes.extend(word.to_be_bytes());
            }
        }
        bytes.extend(2u64.to_be_bytes());
        bytes.extend(3u64.to_be_bytes());
        bytes.extend([0x80, 0x29, 0x04, 0, 0, 0, 0, 0]);
        bytes.extend(b"\x03\x00a\x01b\0\0\0");

        let profile = crate::parse_bytes(&bytes).expect("valid MC/DC profile");
        let a = profile.find_record_by_name("a").expect("record a");
        let b = profile.find_record_by_name("b").expect("record b");
        assert_eq!(a.record.bitmap_bytes, [0x29, 0x04]);
        assert_eq!(b.record.bitmap_bytes, [0x80]);

        // Move a's two-byte range before the bitmap or into its padding.
        let ptr = 14 * 8 + 16 + 4;
        for invalid in [111u32, 114] {
            bytes[ptr..ptr + 4].copy_from_slice(&invalid.to_be_bytes());
            assert!(crate::parse_bytes(&bytes).is_err());
        }
    }

    /// Linkers may place counter groups in a different order from the data records.
    #[test]
    fn raw_counters_follow_record_pointers() {
        for bytes in [
            v10_profile(0, 16, [1, 2, 10, 20, 30]),
            v10_profile(24, 0, [10, 20, 30, 1, 2]),
        ] {
            let profile = crate::parse_bytes(&bytes).expect("valid raw profile");
            let a = profile.find_record_by_name("a").expect("record a");
            let b = profile.find_record_by_name("b").expect("record b");
            assert_eq!(a.counts(), &[1, 2]);
            assert_eq!(b.counts(), &[10, 20, 30]);
        }
    }

    /// A counter range must end within the counter section even if more data follows.
    #[test]
    fn raw_counters_cannot_extend_into_names() {
        let bytes = v10_profile(0, 24, [1, 2, 10, 20, 30]);
        assert!(crate::parse_bytes(&bytes).is_err());
    }

    /// Duplicate records in the first (and only) raw profile must already be merged.
    #[test]
    fn duplicate_records_in_single_raw_profile() {
        // LLVM raw v7: eleven u64 header fields, two 48-byte data records,
        // four u64 counters, and an uncompressed ULEB128-prefixed names block.
        for counts in [[2u64, 0, 0, 3], [0, 3, 2, 0]] {
            let mut bytes = Vec::new();
            for value in [
                <u64 as MemoryWidthExt>::MAGIC,
                7,
                0,
                2,
                0,
                4,
                0,
                10,
                96,
                0,
                1,
            ] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            let name_hash = compute_hash("function");
            for index in 0..2 {
                for value in [name_hash, 7, 96 + index * 16, 0, 0] {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                bytes.extend_from_slice(&2u32.to_le_bytes());
                bytes.extend_from_slice(&[0; 4]);
            }
            for count in counts {
                bytes.extend_from_slice(&count.to_le_bytes());
            }
            bytes.extend_from_slice(b"\x08\x00function");
            bytes.extend_from_slice(&[0; 6]);
            let profile = crate::parse_bytes(&bytes).expect("valid duplicate-record raw profile");
            let path = std::env::temp_dir().join(format!(
                "llvm-profparser-duplicates-{}-{}.profraw",
                std::process::id(),
                counts[0]
            ));
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .expect("create unique raw profile fixture");
            file.write_all(&bytes).expect("write raw profile fixture");
            drop(file);
            let merged = crate::merge_profiles(&[&path]).expect("merge single raw profile");
            std::fs::remove_file(path).expect("remove raw profile fixture");
            assert_eq!(profile.records().len(), 2);

            assert_eq!(merged.records().len(), 1);
            assert_eq!(
                merged
                    .find_record_by_hash(name_hash)
                    .expect("merged function")
                    .record
                    .counts,
                [2, 3]
            );
        }
    }
}
