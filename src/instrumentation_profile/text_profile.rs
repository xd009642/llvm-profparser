use crate::instrumentation_profile::types::*;
use crate::instrumentation_profile::{InstrProfReader, ParseResult};
use nom::branch::alt;
use nom::bytes::{is_a, tag, take_while1};
use nom::character::complete::{line_ending, not_line_ending, u64 as decimal_u64};
use nom::combinator::{eof, map_opt, map_res, value};
use nom::error::{ErrorKind, ParseError};
use nom::multi::{many0, many0_count};
use nom::sequence::*;
use nom::{AsChar, Err, Parser};
use nom_language::error::VerboseError;
use std::convert::TryFrom;
use std::io::Read;
use std::sync::Arc;

const IR_TAG: &[u8] = b"ir";
const FE_TAG: &[u8] = b"fe";
const CSIR_TAG: &[u8] = b"csir";
const ENTRY_TAG: &[u8] = b"entry_first";
const NOT_ENTRY_TAG: &[u8] = b"not_entry_first";
const EXTERNAL_SYMBOL: &str = "** External Symbol **";

#[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct TextInstrProf;

#[derive(Debug, Default, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Header {
    is_ir_level: bool,
    has_csir: bool,
    entry_first: bool,
}

fn check_tag(data: &[u8], tag: &[u8]) -> bool {
    if let Ok(data) = std::str::from_utf8(data) {
        let tag = std::str::from_utf8(tag).unwrap_or_default();
        data == tag || data == tag.to_uppercase()
    } else {
        false
    }
}

fn read_hexadecimal(input: &[u8]) -> ParseResult<'_, u64> {
    preceded(
        alt((tag("0x"), tag("0X"))),
        take_while1(AsChar::is_hex_digit),
    )
    .parse_complete(input)
    .map(|(b, v)| unsafe {
        // We know this is okay because it's just the bytes that pass `is_hex_digit`
        (
            b,
            u64::from_str_radix(std::str::from_utf8_unchecked(v), 16).unwrap(),
        )
    })
}

fn valid_name_char(character: u8) -> bool {
    let c = character as char;
    // Whitespace is allowed!
    c.is_ascii() && c != '\n' && c != '\r'
}

fn skip_to_content(s: &[u8]) -> ParseResult<'_, ()> {
    // Keep the alternatives inside many0_count so nom can skip constructing
    // verbose errors each time it reaches the next token.
    let whitespace = is_a(" \n\r\t");
    let comment = delimited(tag("#"), not_line_ending, alt((line_ending, eof)));
    value((), many0_count(alt((whitespace, comment)))).parse_complete(s)
}

fn parse_header_tags(s: &[u8]) -> ParseResult<'_, Vec<&[u8]>> {
    many0(delimited(
        preceded(skip_to_content, tag(":")),
        not_line_ending,
        alt((line_ending, eof)),
    ))
    .parse_complete(s)
}

fn read_line(s: &[u8]) -> ParseResult<'_, &[u8]> {
    terminated(take_while1(valid_name_char), line_ending).parse_complete(s)
}

fn read_digit(s: &[u8]) -> ParseResult<'_, u64> {
    alt((
        terminated(decimal_u64, alt((line_ending, eof))),
        read_hexadecimal,
    ))
    .parse_complete(s)
}

// LLVM auto-detects the radix for both the bitmap length and each byte.
fn bitmap_number(input: &[u8]) -> ParseResult<'_, u64> {
    let line = terminated(not_line_ending, alt((line_ending, eof)));
    map_opt(line, |line: &[u8]| {
        let (radix, digits) = match line.trim_ascii() {
            [b'0', b'x' | b'X', digits @ ..] => (16, digits),
            [b'0', b'b' | b'B', digits @ ..] => (2, digits),
            [b'0', b'o', digits @ ..] => (8, digits),
            [b'0', digits @ ..] if !digits.is_empty() => (8, digits),
            digits => (10, digits),
        };
        if digits.starts_with(b"+") {
            return None;
        }
        u64::from_str_radix(std::str::from_utf8(digits).ok()?, radix).ok()
    })
    .parse_complete(input)
}

fn read_bitmap(input: &[u8]) -> ParseResult<'_, Vec<u8>> {
    let Some(length) = input.strip_prefix(b"$") else {
        return Ok((input, Vec::new()));
    };
    // Older profiles can have a dollar-prefixed symbol (e.g. Swift) here.
    // Commit to parsing numeric declarations so malformed lengths still fail.
    if !matches!(
        length.trim_ascii_start().first(),
        Some(b'0'..=b'9' | b'+' | b'-') | None
    ) {
        return Ok((input, Vec::new()));
    }
    let (input, len) = map_res(bitmap_number, usize::try_from).parse(length)?;
    let (input, _) = skip_to_content(input)?;
    let byte = terminated(map_res(bitmap_number, u8::try_from), skip_to_content);
    nom::multi::count(byte, len).parse(input)
}

fn indirect_value_site(s: &[u8]) -> ParseResult<'_, (&str, u64)> {
    // Internal-linkage targets can include a filename prefix such as "bar.cc:bar".
    let (_, line) = map_res(not_line_ending, std::str::from_utf8).parse_complete(s)?;
    let separator = line
        .rfind(':')
        .ok_or_else(|| Err::Error(VerboseError::from_error_kind(s, ErrorKind::Tag)))?;
    let (rest, count) = decimal_u64(&s[separator + 1..])?;
    Ok((rest, (&line[..separator], count)))
}

fn memop_value_site(s: &[u8]) -> ParseResult<'_, (u64, u64)> {
    separated_pair(decimal_u64, tag(":"), decimal_u64).parse_complete(s)
}

fn read_value_profile_data<'a>(
    mut input: &'a [u8],
    symtab: &mut Symtab,
) -> ParseResult<'a, Option<Box<ValueProfDataRecord>>> {
    if let Ok((bytes, n_kinds)) = read_digit(input) {
        let mut record = Box::<ValueProfDataRecord>::default();
        // We have value profiling data!
        if n_kinds == 0 || n_kinds > ValueKind::len() as u64 {
            // TODO I am malformed
            return Err(nom::Err::Failure(VerboseError::from_error_kind(
                bytes,
                ErrorKind::Satisfy,
            )));
        }
        input = bytes;
        for _i in 0..n_kinds {
            let (bytes, _) = skip_to_content(input)?;
            let (bytes2, kind) = read_digit(bytes)?;
            let kind = match kind {
                0 => ValueKind::IndirectCallTarget,
                1 => ValueKind::MemOpSize,
                _ => {
                    return Err(nom::Err::Failure(VerboseError::from_error_kind(
                        bytes,
                        ErrorKind::OneOf,
                    )));
                }
            };
            let (bytes, _) = skip_to_content(bytes2)?;
            let (bytes, n_sites) = read_digit(bytes)?;
            input = bytes;
            for _j in 0..n_sites {
                let (bytes, _) = skip_to_content(input)?;
                let (bytes, n_val_data) = read_digit(bytes)?;
                input = bytes;
                let mut site_records = vec![];
                for _k in 0..n_val_data {
                    let (bytes, _) = skip_to_content(input)?;
                    input = match kind {
                        ValueKind::IndirectCallTarget => {
                            let (bytes, (sym, count)) = indirect_value_site(bytes)?;
                            let value = if sym == EXTERNAL_SYMBOL {
                                0
                            } else {
                                // A target may have no record of its own. Retain its
                                // spelling so a merged text profile can name it again.
                                let hash = compute_hash(sym);
                                symtab.names.entry(hash).or_insert_with(|| Arc::from(sym));
                                hash
                            };
                            site_records.push(InstrProfValueData { value, count });
                            bytes
                        }
                        ValueKind::MemOpSize => {
                            let (bytes, (value, count)) = memop_value_site(bytes)?;
                            site_records.push(InstrProfValueData { value, count });
                            bytes
                        }
                    };
                }
                match kind {
                    ValueKind::IndirectCallTarget => record.indirect_callsites.push(site_records),
                    ValueKind::MemOpSize => record.mem_op_sizes.push(site_records),
                }
            }
        }
        Ok((input, Some(record)))
    } else {
        Ok((input, None))
    }
}

impl InstrProfReader for TextInstrProf {
    type Header = Header;
    fn parse_bytes(mut input: &[u8]) -> ParseResult<'_, InstrumentationProfile> {
        let (bytes, header) = Self::parse_header(input)?;
        let (bytes, _) = skip_to_content(bytes)?;
        input = bytes;
        let mut result = InstrumentationProfile::new(
            None,
            header.has_csir,
            header.is_ir_level,
            header.entry_first,
        );
        while !input.is_empty() {
            // function name (demangled)
            let (bytes, name) = read_line(input)?;
            let (bytes, _) = skip_to_content(bytes)?;
            // function hash
            let (bytes, hash) = read_digit(bytes)?;
            let (bytes, _) = skip_to_content(bytes)?;
            // number of counters
            let (bytes, num_counters) = read_digit(bytes)?;
            let (bytes, _) = skip_to_content(bytes)?;
            let mut counters = vec![];
            // counter values
            input = bytes;
            for i in 0..num_counters {
                let (bytes, counter) = read_digit(input)?;
                counters.push(counter);
                match skip_to_content(bytes) {
                    Ok((bytes, _)) => {
                        input = bytes;
                    }
                    Err(_) if i + 1 == num_counters => {
                        input = &bytes[(bytes.len())..];
                        break;
                    }
                    Err(e) => {
                        Err(e)?;
                    }
                }
            }
            let (bytes, bitmap_bytes) = read_bitmap(input)?;
            let (bytes, data) = read_value_profile_data(bytes, &mut result.symtab)?;
            let record = InstrProfRecord {
                counts: counters,
                bitmap_bytes,
                data,
            };
            let name = std::str::from_utf8(name).map(Arc::<str>::from).ok();
            result.push_record(NamedInstrProfRecord {
                name_hash: name.as_deref().map(compute_hash),
                name,
                hash: Some(hash),
                record,
            });
            input = match skip_to_content(bytes) {
                Ok((bytes, _)) => bytes,
                Err(_) => &bytes[(bytes.len())..],
            };
        }
        Ok((bytes, result))
    }

    fn parse_header(input: &[u8]) -> ParseResult<'_, Self::Header> {
        let (input, _) = skip_to_content(input)?;
        let (bytes, names) = parse_header_tags(input)?;
        let mut is_ir_level = false;
        let mut has_csir = false;
        let mut entry_first = false;
        for name in &names {
            if check_tag(name, IR_TAG) {
                is_ir_level = true;
            } else if check_tag(name, CSIR_TAG) {
                has_csir = true;
                is_ir_level = true;
            } else if check_tag(name, ENTRY_TAG) {
                entry_first = true;
            } else if check_tag(name, NOT_ENTRY_TAG) {
                entry_first = false;
            } else if !check_tag(name, FE_TAG) {
                return Err(Err::Failure(VerboseError::from_error_kind(
                    bytes,
                    ErrorKind::Tag,
                )));
            }
        }
        Ok((
            bytes,
            Header {
                is_ir_level,
                has_csir,
                entry_first,
            },
        ))
    }

    fn has_format(mut input: impl Read) -> bool {
        // looking at the code it looks like with file memory buffers in llvm it sets the buffer
        // size to the size of the file meaning it checks all the characters
        let mut s = String::new();
        if input.read_to_string(&mut s).is_ok() {
            s.is_ascii()
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LLVM 17 text profiles can have consecutive Swift symbols. The second
    /// dollar sign starts a function name even immediately after a counter.
    #[test]
    fn swift_symbols_after_counters() {
        let input = b"$s4demo3baryyF\n7\n1\n1\n$s4demo3fooyyF\n8\n1\n2\n$ 1\n0x4\n";
        let profile = crate::parse_bytes(input).expect("two Swift symbols");
        let bar = profile.find_record_by_name("$s4demo3baryyF").expect("bar");
        let foo = profile.find_record_by_name("$s4demo3fooyyF").expect("foo");
        assert!(bar.record.bitmap_bytes.is_empty());
        assert_eq!(foo.counts(), [2]);
        assert_eq!(foo.record.bitmap_bytes, [4]);
    }

    /// A bitmap ends before the value sites and belongs only to this record.
    #[test]
    fn bitmap_precedes_value_sites() {
        let input = b"foo\n1\n1\n5\n# Num Bitmap Bytes:\n$0x4\n# Bitmap Byte Values:\n\
                      0xFF\n0b11\n010\n10\n\n1\n1\n1\n1\n8:3\nbar\n2\n1\n4\n";
        let profile = crate::parse_bytes(input).expect("bitmap and memory profile");
        let foo = &profile.find_record_by_name("foo").expect("foo").record;
        assert_eq!(foo.bitmap_bytes, [255, 3, 8, 10]);
        let sites = &foo.data.as_ref().expect("value profile").mem_op_sizes;
        let observation = &sites[0][0];
        assert_eq!((observation.value, observation.count), (8, 3));
        let bar = &profile.find_record_by_name("bar").expect("bar").record;
        assert!(bar.bitmap_bytes.is_empty());
    }

    /// Invalid lengths or bytes cannot be silently truncated to a partial bitmap.
    #[test]
    fn malformed_text_bitmaps() {
        for bitmap in [
            "$",
            "$8.9\n1\n1\n1",
            "$2\n1",
            "$1\n256",
            "$1\n0x100",
            "$1\n0x1g",
            "$1\n0x10000000000000000",
        ] {
            let text = format!("foo\n1\n1\n5\n{bitmap}");
            assert!(crate::parse_bytes(text.as_bytes()).is_err(), "{}", bitmap);
        }
    }

    #[test]
    fn parse_header() {
        let csir_header = b"# CSIR flag\n:csir\n";
        let (_, header) = TextInstrProf::parse_header(&csir_header[..]).unwrap();
        assert!(header.is_ir_level);
        assert!(header.has_csir);

        let csir_header = b"# CSIR flag\n:CSIR\n";
        let (_, header) = TextInstrProf::parse_header(&csir_header[..]).unwrap();
        assert!(header.is_ir_level);
        assert!(header.has_csir);

        let ir_header = b"# IR flag\n\n:ir\n";
        let (_, header) = TextInstrProf::parse_header(&ir_header[..]).unwrap();
        assert!(header.is_ir_level);
        assert!(!header.has_csir);

        let ir_header = b"# IR flag\n\n:IR\n";
        let (_, header) = TextInstrProf::parse_header(&ir_header[..]).unwrap();
        assert!(header.is_ir_level);
        assert!(!header.has_csir);

        let fe_header = b"# FE flag\n\n:fe\n";
        let (_, header) = TextInstrProf::parse_header(&fe_header[..]).unwrap();
        assert!(!header.is_ir_level);
        assert!(!header.has_csir);

        let fe_header = b"# FE flag\n\n:FE\n";
        let (_, header) = TextInstrProf::parse_header(&fe_header[..]).unwrap();
        assert!(!header.is_ir_level);
        assert!(!header.has_csir);

        let no_header = b"# Straight to funcs\nfoobar";
        let (_, header) = TextInstrProf::parse_header(&no_header[..]).unwrap();
        assert!(!header.is_ir_level);
        assert!(!header.has_csir);
    }

    #[test]
    fn parse_multiline_header() {
        let header = b":entry_first\n:ir\n#content";
        let (_, header) = TextInstrProf::parse_header(&header[..]).unwrap();
        assert!(header.is_ir_level);
        assert!(header.entry_first);
    }

    /// llvm-profdata can write a comment before each header tag.
    #[test]
    fn comments_between_header_tags() {
        for separator in [
            "",
            "# Always instrument the function entry block\n",
            "\r\n# Entry\r\n\n",
        ] {
            let input = format!(":ir\n{separator}:entry_first\nfoo\n1111\n1\n5\n");
            let profile = crate::parse_bytes(input.as_bytes()).expect("valid text profile");
            assert!(profile.is_ir_level_profile());
            assert!(profile.is_entry_first());
            assert_eq!(profile.records().len(), 1);
            assert_eq!(profile.records()[0].name.as_deref(), Some("foo"));
            assert_eq!(profile.records()[0].counts(), &[5]);
        }
    }

    /// A final header tag sets the same flags with or without a line ending.
    #[test]
    fn final_header_tag_without_newline() {
        for (header, ir, entry_first) in [
            (":ir", true, false),
            ("# Instrument function entry\n:entry_first", false, true),
            (":ir\n:entry_first\n:not_entry_first", true, false),
        ] {
            for ending in ["", "\n", "\r\n"] {
                let text = format!("{header}{ending}");
                let profile =
                    crate::parse_bytes(text.as_bytes()).expect("valid header-only profile");
                assert!(profile.records().is_empty());
                assert_eq!(profile.is_ir_level_profile(), ir, "{text:?}");
                assert_eq!(profile.is_entry_first(), entry_first, "{text:?}");
            }
        }
    }

    /// The last entry-order directive wins without changing the instrumentation level.
    #[test]
    fn entry_order_preserves_instrumentation_level() {
        for (directives, ir, entry_first) in [
            (":not_entry_first", false, false),
            (":fe\n:not_entry_first", false, false),
            (":ir\n:entry_first\n:not_entry_first", true, false),
            (":ir\n:not_entry_first\n:entry_first", true, true),
        ] {
            let input = format!("{directives}\nfoo\n1\n1\n5\n");
            let profile = crate::parse_bytes(input.as_bytes()).expect("valid text profile");
            assert_eq!(profile.is_ir_level_profile(), ir, "{directives:?}");
            assert_eq!(profile.is_entry_first(), entry_first, "{directives:?}");
        }
    }

    #[test]
    fn invalid_header() {
        assert!(crate::parse_bytes(b":entry_firs").is_err());
        let bad_header = b"# CSIR flag\n:\n";
        let header = TextInstrProf::parse_header(&bad_header[..]);
        assert!(header.is_err(), "Valid header: {:?}", header);
        let bad_header = b"# CSIR flag\n:CSI\n";
        let header = TextInstrProf::parse_header(&bad_header[..]);
        assert!(header.is_err(), "Valid header: {:?}", header);
    }

    #[test]
    fn content_strip() {
        let empty = b"\n";
        let (bytes, _) = skip_to_content(empty).expect("whitespace");
        assert_eq!(bytes.len(), 0);

        let comment = b"# I am a comment\n";
        let (bytes, _) = skip_to_content(comment).expect("comment");
        assert_eq!(bytes.len(), 0);

        let mixed = b"\r\n# Counter Values:\r\n\nfoo\n";
        let (bytes, _) = skip_to_content(mixed).expect("blank lines and comment");
        assert_eq!(bytes, b"foo\n");
    }

    /// A later CRLF must not extend an LF comment across intervening records.
    #[test]
    fn comments_stop_at_the_first_line_ending() {
        for separator in ["# d\r\n", ""] {
            let text = format!("# c\nfoo\n1\n1\n5\n\n{separator}bar\r\n2\r\n1\r\n7\r\n");
            let profile = crate::parse_bytes(text.as_bytes()).expect("mixed line endings");
            let records: Vec<_> = profile
                .records()
                .iter()
                .map(|r| (r.name(), r.counts()))
                .collect();
            assert_eq!(records, [(Some("foo"), &[5][..]), (Some("bar"), &[7][..])]);
        }
    }

    /// The last comment can end at EOF without a trailing newline.
    #[test]
    fn final_comment_without_newline() {
        let profile =
            crate::parse_bytes(b"foo\n1\n1\n5\n# last comment").expect("valid trailing comment");
        assert_eq!(profile.records().len(), 1);
        assert_eq!(profile.records()[0].name(), Some("foo"));
    }

    /// Functions with the same control flow can share a structural hash.
    #[test]
    fn text_symbols_are_keyed_by_name_hash() {
        let text = b":ir\nfoo\n10\n1\n5\n\nfoo2\n10\n1\n7\n\nmain\n16650\n1\n2\n";
        let profile = crate::parse_bytes(text).expect("valid text profile");
        assert_eq!(profile.symtab.len(), 3);
        for (name, hash, count) in [("foo", 10, 5), ("foo2", 10, 7), ("main", 16650, 2)] {
            let name_hash = compute_hash(name);
            assert_eq!(profile.symtab.get(name_hash), Some(name));
            let record = profile
                .find_record_by_hash(name_hash)
                .expect("named record");
            assert_eq!(record.name(), Some(name));
            assert_eq!(record.hash, Some(hash));
            assert_eq!(record.counts(), &[count]);
        }
    }

    /// LLVM accepts the full u64 range for decimal hashes and counters and rejects overflow.
    #[test]
    fn decimal_hash_and_counter_limits() {
        let max = u64::MAX;
        let overflow = u128::from(max) + 1;
        for ending in ["\n", ""] {
            let text = format!("foo\n{max}\n1\n{max}{ending}");
            let profile = crate::parse_bytes(text.as_bytes()).expect("maximum hash and counter");
            let record = &profile.records()[0];
            assert_eq!(record.hash, Some(max));
            assert_eq!(record.counts(), &[max]);

            let bad_counter = format!("foo\n10\n1\n{overflow}{ending}");
            let bad_hash = format!("foo\n{overflow}\n1\n5{ending}");
            assert!(crate::parse_bytes(bad_counter.as_bytes()).is_err());
            assert!(crate::parse_bytes(bad_hash.as_bytes()).is_err());
        }
    }

    /// Once a value kind has been read, its site count cannot start a new function.
    #[test]
    fn overflowing_site_count_is_not_a_function_name() {
        let overflow = u128::from(u64::MAX) + 1;
        for kind in [0, 1] {
            let text = format!("foo\n10\n1\n5\n1\n{kind}\n{overflow}\n1\n1\n2\n");
            assert!(crate::parse_bytes(text.as_bytes()).is_err());
        }
    }

    /// Overflow in a value site must not turn a count or memory size into zero.
    #[test]
    fn decimal_value_site_overflow() {
        let overflow = u128::from(u64::MAX) + 1;
        for (kind, site) in [
            (0, format!("target:{overflow}")),
            (1, format!("8:{overflow}")),
            (1, format!("{overflow}:5")),
        ] {
            let text = format!("foo\n10\n1\n5\n1\n{kind}\n1\n1\n{site}\n");
            assert!(
                crate::parse_bytes(text.as_bytes()).is_err(),
                "accepted {:?}",
                site
            );
        }
    }

    #[test]
    fn simple_hex_parse() {
        let simple = "main\n0x0\n1\n100";
        let (_buf, report) = TextInstrProf::parse_bytes(simple.as_bytes()).expect("valid hex hash");

        assert_eq!(report.get_level(), InstrumentationLevel::FrontEnd);
        assert_eq!(report.records().len(), 1);
        assert_eq!(report.symtab.len(), 1);
        assert_eq!(report.symtab.get(compute_hash("main")), Some("main"));

        let rec = &report.records()[0];

        assert_eq!(rec.name(), Some("main"));
        assert_eq!(rec.hash, Some(0));
        assert_eq!(rec.record.counts, vec![100]);
        assert_eq!(rec.record.data, None);
    }

    /// Parses LLVM text-format indirect call target records, including a site with no values.
    #[test]
    fn parse_text_value_profile_indirect_call_sites() {
        let profile = b"main
# Func Hash:
16650
# Num Counters:
4
# Counter Values:
2
2000
2000000
999000
# NumValueKinds
1
# Value Kind IPVK_IndirectCallTarget
0
# NumSites
3
# Values for each site
0
2
foo:100
foo2:1000
1
foo2:20000
";

        let (_, report) = TextInstrProf::parse_bytes(profile)
            .expect("text profile with indirect call targets should parse");
        let record = report
            .find_record_by_name("main")
            .expect("main record should be present");
        let value_data = record
            .record
            .data
            .as_ref()
            .expect("value profile data should be present");

        assert_eq!(record.record.counts, vec![2, 2000, 2000000, 999000]);
        assert_eq!(value_data.indirect_callsites.len(), 3);
        assert_eq!(value_data.indirect_callsites[0], vec![]);
        assert_eq!(
            value_data.indirect_callsites[1],
            vec![
                InstrProfValueData {
                    value: compute_hash("foo"),
                    count: 100
                },
                InstrProfValueData {
                    value: compute_hash("foo2"),
                    count: 1000
                },
            ]
        );
        assert_eq!(
            value_data.indirect_callsites[2],
            vec![InstrProfValueData {
                value: compute_hash("foo2"),
                count: 20000
            }]
        );
        assert!(value_data.mem_op_sizes.is_empty());
    }

    /// Only the last colon on each target line separates the name from its count.
    #[test]
    fn indirect_call_targets_can_contain_colons() {
        let profile = crate::parse_bytes(
            b"main\n16650\n1\n2\n1\n0\n1\n2\nbar.cc:bar:100\r\nother.cc:ns::target:42",
        )
        .expect("parse indirect targets with qualified names");
        let data = profile.records()[0]
            .record
            .data
            .as_ref()
            .expect("value data");
        let targets: Vec<_> = data.indirect_callsites[0]
            .iter()
            .map(|target| (target.value, target.count))
            .collect();
        assert_eq!(
            targets,
            [
                (compute_hash("bar.cc:bar"), 100),
                (compute_hash("other.cc:ns::target"), 42)
            ]
        );
    }

    /// Parses LLVM text-format memory operation size value profile records.
    #[test]
    fn parse_text_value_profile_memop_sites() {
        let profile = b"foo
# Func Hash:
35277121310
# Num Counters:
3
# Counter Values:
20
556
1
# Num Value Kinds:
1
# ValueKind = IPVK_MemOPSize:
1
# NumValueSites:
1
3
1:99
9:72
4:66
";

        let (_, report) = TextInstrProf::parse_bytes(profile)
            .expect("text profile with memop sizes should parse");
        let record = report
            .find_record_by_name("foo")
            .expect("foo record should be present");
        let value_data = record
            .record
            .data
            .as_ref()
            .expect("value profile data should be present");

        assert_eq!(record.record.counts, vec![20, 556, 1]);
        assert!(value_data.indirect_callsites.is_empty());
        assert_eq!(
            value_data.mem_op_sizes,
            vec![vec![
                InstrProfValueData {
                    value: 1,
                    count: 99
                },
                InstrProfValueData {
                    value: 9,
                    count: 72
                },
                InstrProfValueData {
                    value: 4,
                    count: 66
                },
            ]]
        );
    }
}
