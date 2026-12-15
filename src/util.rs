use flate2::read::ZlibDecoder;
use nom::{
    error::{ContextError, ErrorKind, ParseError},
    IResult,
};
use std::io::Read;
use std::path::{Path, PathBuf};
use tracing::debug;

pub fn parse_leb128<'a, E>(mut input: &'a [u8]) -> IResult<&'a [u8], u64, E>
where
    E: ParseError<&'a [u8]> + ContextError<&'a [u8]>,
{
    let start = input;
    let x = leb128::read::unsigned(&mut input).map_err(|e| {
        use leb128::read::Error as LebError;
        let kind = match e {
            LebError::Overflow => ErrorKind::Satisfy,
            // Here our Read impl is a slice so only one error possible
            LebError::IoError(_) => ErrorKind::Eof,
        };
        nom::Err::Error(E::from_error_kind(start, kind))
    })?;
    Ok((input, x))
}

pub fn parse_string_ref<'a, E>(input: &'a [u8]) -> IResult<&'a [u8], String, E>
where
    E: ParseError<&'a [u8]> + ContextError<&'a [u8]>,
{
    let (input, uncompressed_size) = parse_leb128::<E>(input)?;
    let (input, compressed_size) = parse_leb128::<E>(input)?;
    if compressed_size != 0 {
        if compressed_size as usize > input.len() {
            debug!("Unexpected EOF parsing a string ref");
            Err(nom::Err::Error(E::from_error_kind(input, ErrorKind::Eof)))
        } else {
            let compressed_size = compressed_size as usize;
            let mut decoder = ZlibDecoder::new(&input[..compressed_size]);
            let mut output = vec![];
            if decoder.read_to_end(&mut output).is_ok() {
                let name = String::from_utf8(output);
                let name = name.unwrap();
                Ok((&input[compressed_size..], name))
            } else {
                let inner = E::from_error_kind(input, ErrorKind::Satisfy);
                Err(nom::Err::Failure(E::add_context(
                    input,
                    "invalid deflate stream",
                    inner,
                )))
            }
        }
    } else {
        let uncompressed_size = uncompressed_size as usize;
        match String::from_utf8(input[..uncompressed_size].to_vec()) {
            Ok(name) => Ok((&input[uncompressed_size..], name)),
            Err(_e) => {
                debug!("Invalid UTF-8 string");
                let inner = E::from_error_kind(input, ErrorKind::Satisfy);
                Err(nom::Err::Error(E::add_context(
                    input,
                    "invalid utf-8 string",
                    inner,
                )))
            }
        }
    }
}

/// Parses a path list, resolving relative filenames against the compilation directory
/// for version 5 and later.
pub fn parse_path_list<'a, E>(input: &'a [u8], version: u64) -> IResult<&'a [u8], Vec<PathBuf>, E>
where
    E: ParseError<&'a [u8]> + ContextError<&'a [u8]>,
{
    parse_path_list_impl(input, version, version >= 5)
}

pub(crate) fn parse_path_list_impl<'a, E>(
    input: &'a [u8],
    version: u64,
    resolve: bool,
) -> IResult<&'a [u8], Vec<PathBuf>, E>
where
    E: ParseError<&'a [u8]> + ContextError<&'a [u8]>,
{
    let (input, list_length) = parse_leb128::<E>(input)?;

    if version < 3 {
        parse_uncompressed_file_list(input, list_length, resolve)
    } else {
        let (input, uncompressed_size) = parse_leb128::<E>(input)?;
        let (input, compressed_size) = parse_leb128::<E>(input)?;

        let compressed_size = compressed_size as usize;
        let uncompressed_size = uncompressed_size as usize;

        if compressed_size == 0 {
            parse_uncompressed_file_list(input, list_length, resolve)
        } else {
            let mut decoder = ZlibDecoder::new(&input[..compressed_size]);
            let mut output = Vec::with_capacity(uncompressed_size);
            decoder.read_to_end(&mut output).unwrap();
            let (_, values) = parse_uncompressed_file_list::<()>(&output, list_length, resolve)
                .map_err(|_| nom::Err::Failure(E::from_error_kind(input, ErrorKind::Fail)))?;
            Ok((&input[compressed_size..], values))
        }
    }
}

fn read_string<'a, E>(bytes: &'a [u8]) -> IResult<&'a [u8], String, E>
where
    E: ParseError<&'a [u8]> + ContextError<&'a [u8]>,
{
    let (bytes, len) = parse_leb128::<E>(bytes)?;
    let len = len as usize;
    let string = String::from_utf8_lossy(&bytes[..len]).to_string();
    Ok((&bytes[len..], string))
}

fn parse_uncompressed_file_list<'a, E>(
    mut input: &'a [u8],
    list_length: u64,
    resolve: bool,
) -> IResult<&'a [u8], Vec<PathBuf>, E>
where
    E: ParseError<&'a [u8]> + ContextError<&'a [u8]>,
{
    let mut res = vec![];
    if !resolve {
        for _ in 0..list_length {
            let (bytes, string) = read_string(input)?;
            res.push(PathBuf::from(string));
            input = bytes;
        }
        Ok((input, res))
    } else {
        let (bytes, cwd) = read_string(input)?;
        let cwd = Path::new(&cwd);
        res.push(cwd.to_path_buf());
        input = bytes;
        for _ in 1..list_length {
            let (bytes, path) = read_string(input)?;
            input = bytes;
            let tmp = Path::new(&path);
            if tmp.is_absolute() {
                res.push(tmp.to_path_buf());
            } else {
                // NB here the llvm code sometimes has the compilation dir available and joins
                // paths onto that instead.
                res.push(cwd.join(tmp));
            }
        }
        Ok((input, res))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write;

    /// Both encodings use the first entry as the compilation directory starting in version 5.
    #[test]
    fn path_resolution_is_independent_of_compression() {
        for dir in ["/work", "build"] {
            let body = format!("\x05{dir}\x08src/a.rs");
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder
                .write_all(body.as_bytes())
                .expect("encode filenames");
            let compressed = encoder.finish().expect("finish filename list");

            for (size, payload) in [
                (0, body.as_bytes()),
                (compressed.len(), compressed.as_slice()),
            ] {
                let mut bytes = vec![2, body.len() as u8, size as u8];
                bytes.extend_from_slice(payload);
                bytes.push(0xff); // next section
                let raw = [PathBuf::from(dir), PathBuf::from("src/a.rs")];
                let resolved = [PathBuf::from(dir), Path::new(dir).join("src/a.rs")];
                for (version, expected) in [(4, &raw), (5, &resolved), (6, &resolved)] {
                    let (rest, paths) =
                        parse_path_list::<()>(&bytes, version).expect("valid path list");
                    assert_eq!(rest, &[0xff]);
                    assert_eq!(paths, *expected);
                }

                // Object readers defer resolution to CoverageMappingInfo::get_files_from_id.
                let (_, paths) = parse_path_list_impl::<()>(&bytes, 6, false).expect("raw paths");
                assert_eq!(paths, raw);
            }
        }
    }
}
