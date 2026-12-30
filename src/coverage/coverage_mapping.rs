use crate::coverage::reporting::*;
use crate::coverage::*;
use crate::instrumentation_profile::types::*;
use crate::util::*;
use anyhow::{Context, Result};
use nom::error::Error as NomError;
use object::{
    AddressSize, Architecture, Endian, Endianness, Object, ObjectSection, ObjectSymbol, ReadCache,
    ReadRef, Section,
};
use rustc_hash::FxHashSet;
use std::borrow::Cow;
use std::convert::TryInto;
use std::error::Error;
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use tracing::{debug, error, warn};

/// Stores the instrumentation profile and information from the coverage mapping sections in the
/// object files in order to construct a coverage report. Inspired, from the LLVM implementation
/// with some differences/simplifications due to the fact this only hands instrumentation profiles
/// for coverage.
///
/// So what the LLVM one has that this one doesn't yet:
///
/// 1. std::vector<FunctionRecord> functions (this is probably taken straight from
/// InstrumentationProfile
/// 2. DenseMap<size_t, SmallVector<unsigned, 0>> FilenameHash2RecordIndices
/// 3. Vec<Pair<String, u64>> FuncHashMismatches
#[derive(Debug)]
pub struct CoverageMapping<'a> {
    profile: Cow<'a, InstrumentationProfile>,
    object_files: &'a [PathBuf],
    allow_parsing_failures: bool,
}

#[derive(Copy, Clone, Debug)]
pub enum LlvmSection {
    CoverageMap,
    ProfileNames,
    ProfileCounts,
    ProfileData,
    CoverageFunctions,
}

#[derive(Copy, Clone, Debug)]
pub enum SectionReadError {
    EmptySection(LlvmSection),
    MissingSection(LlvmSection),
    InvalidPathList,
}

impl fmt::Display for SectionReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySection(s) => write!(f, "empty section: {:?}", s),
            Self::MissingSection(s) => write!(f, "missing section: {:?}", s),
            Self::InvalidPathList => write!(f, "unable to read path list"),
        }
    }
}

impl Error for SectionReadError {}

/// Read coverage mappings using the format versions stored in the object.
/// The profile version argument is retained for compatibility and ignored.
pub fn read_object_file(object: &Path, _version: u64) -> Result<CoverageMappingInfo> {
    read_mapping_info(object)
}

fn read_mapping_info(object: &Path) -> Result<CoverageMappingInfo> {
    // I believe vnode sections added by llvm are unnecessary

    let binary_data = ReadCache::new(BufReader::new(fs::File::open(object)?));
    let object_file = object::File::parse(&binary_data)?;

    let prof_counts = object_file
        .section_by_name("__llvm_prf_cnts")
        .or(object_file.section_by_name(".lprfc"))
        .and_then(|x| parse_profile_counters(object_file.endianness(), &x).ok());

    debug!("Parsed prf_cnts: {:?}", prof_counts);

    let prof_data = object_file
        .section_by_name("__llvm_prf_data")
        .or(object_file.section_by_name(".lprfd"))
        .map(|section| {
            parse_profile_data(
                section.data()?,
                object_file.endianness(),
                object_file.architecture(),
                raw_profile_version(&object_file),
            )
        })
        .transpose()?;

    debug!("Parsed prf_data section: {:?}", prof_data);

    let cov_fun_section = object_file
        .section_by_name("__llvm_covfun")
        .or(object_file.section_by_name(".lcovfun"))
        .ok_or(SectionReadError::MissingSection(
            LlvmSection::CoverageFunctions,
        ))?;
    let cov_fun = parse_coverage_functions(
        object_file.endianness(),
        cov_fun_section
            .data()
            .map_err(|_| SectionReadError::EmptySection(LlvmSection::CoverageFunctions))?,
    )?;

    debug!("Parsed covfun section: {:?}", cov_fun);

    let cov_map = object_file
        .section_by_name("__llvm_covmap")
        .or(object_file.section_by_name(".lcovmap"))
        .map(|x| parse_coverage_mapping(object_file.endianness(), &x))
        .ok_or(SectionReadError::MissingSection(LlvmSection::CoverageMap))??;

    debug!("Parsed covmap section: {:?}", cov_map);

    let prof_names = object_file
        .section_by_name("__llvm_prf_names")
        .or(object_file.section_by_name(".lprfn"))
        .map(|x| parse_profile_names(&x))
        .transpose()?
        .unwrap_or_default();

    debug!("Parsed prf_names section: {} names", prof_names.len());

    Ok(CoverageMappingInfo {
        cov_map,
        cov_fun,
        prof_counts,
        prof_data,
        prof_names,
    })
}

impl<'a> CoverageMapping<'a> {
    pub fn new(
        object_files: &'a [PathBuf],
        profile: &'a InstrumentationProfile,
        allow_parsing_failures: bool,
    ) -> Result<Self> {
        let profile = if profile.has_duplicate_records() {
            Cow::Owned(profile.clone().normalize()?)
        } else {
            Cow::Borrowed(profile)
        };
        Ok(Self {
            profile,
            object_files,
            allow_parsing_failures,
        })
    }

    fn function_counts(&self, func: &FunctionRecordV3) -> Option<&[u64]> {
        self.profile
            .find_record_by_hashes(func.header.name_hash, func.header.fn_hash)
            .map(|record| record.record.counts.as_slice())
    }

    /// Unused functions absent from a sparse profile get zero hits. Warn and skip
    /// mappings with a mismatched structural hash or a missing counter.
    pub fn generate_subreport<P>(&self, mut predicate: P) -> Result<CoverageReport>
    where
        P: FnMut(&[PathBuf]) -> bool,
    {
        let mut report = CoverageReport::default();
        let mut seen_functions = FxHashSet::default();

        for result in self.mapping_info_iter() {
            let info = result?;
            // Many functions share a filename table. Filter each list once per
            // object before looking up counters for any of its functions.
            let mut accepted = FxHashMap::default();
            for func in &info.cov_fun {
                let id = func.header.filenames_ref;
                let Some(paths) = *accepted.entry(id).or_insert_with(|| {
                    info.cov_map
                        .get(&id)
                        .map(Vec::as_slice)
                        .filter(|paths| !paths.is_empty() && predicate(paths))
                }) else {
                    continue;
                };
                let key = function_mapping_key(func, paths);
                if seen_functions.contains(&key) {
                    continue;
                }

                let function_name = info
                    .prof_names
                    .get(&func.header.name_hash)
                    .map(String::as_str)
                    .unwrap_or("");

                match self.insert_function(&mut report, paths, function_name, func) {
                    Ok(()) => {
                        seen_functions.insert(key);
                    }
                    Err(err) => warn!("skipping function {function_name}: {err}"),
                }
            }
        }
        Ok(report)
    }

    pub fn generate_report(&self) -> Result<CoverageReport> {
        self.generate_subreport(|_| true)
    }

    pub fn mapping_info_iter(&self) -> impl Iterator<Item = Result<CoverageMappingInfo>> + '_ {
        self.object_files
            .iter()
            .filter_map(move |object| match read_mapping_info(object) {
                Err(e) if self.allow_parsing_failures => {
                    error!("{} couldn't be interpreted: {}", object.display(), e);
                    None
                }
                result => Some(result.with_context(|| format!("reading {}", object.display()))),
            })
    }

    fn insert_function(
        &self,
        report: &mut CoverageReport,
        paths: &[PathBuf],
        function_name: &str,
        func: &FunctionRecordV3,
    ) -> Result<()> {
        let counts = self.function_counts(func);
        // Optimisation can change the counter layout without changing the function
        // hash. Check the whole mapping before adding even the first region.
        if let Some(counts) = counts {
            let operands = func.expressions.iter().flat_map(|e| [e.lhs, e.rhs]);
            let regions = func.regions.iter().flat_map(|r| [r.count, r.false_count]);
            if let Some(counter) = operands
                .chain(regions)
                .find(|c| c.is_instrumentation() && c.id >= counts.len() as u64)
            {
                anyhow::bail!(
                    "counter #{} missing from profile with {} counters",
                    counter.id,
                    counts.len()
                );
            }
        } else if self
            .profile
            .find_record_by_hash(func.header.name_hash)
            .is_some()
        {
            anyhow::bail!(
                "no profile record matches function hash {:#x}",
                func.header.fn_hash
            );
        }

        // Keep intermediate differences signed even for full-width profile counters.
        let value = |counter: Counter, expressions: &[i128]| match counter.kind {
            CounterType::Zero => 0,
            // Sparse profiles omit unused functions entirely.
            CounterType::ProfileInstrumentation => {
                counts.map_or(0, |c| i128::from(c[counter.id as usize]))
            }
            CounterType::Expression(_) => expressions[counter.id as usize],
        };
        let mut expressions = vec![0; func.expressions.len()];
        visit_expressions(&func.expressions, |index, expr| {
            let lhs = value(expr.lhs, &expressions);
            let rhs = value(expr.rhs, &expressions);
            expressions[index] = match expr.kind {
                ExprKind::Subtract => lhs.saturating_sub(rhs),
                ExprKind::Add => lhs.saturating_add(rhs),
            };
        })
        .expect("expression graph validated during parsing");
        let count = |counter| value(counter, &expressions) as u64;
        for region in &func.regions {
            let result = report
                .files
                .entry(paths[region.file_id].clone())
                .or_default();
            if matches!(region.kind, RegionKind::Branch | RegionKind::MCDCBranch) {
                // llvm-cov export omits branches with both outcomes folded.
                if region.count.is_zero() && region.false_count.is_zero() {
                    continue;
                }
                result.branches.push(BranchRegion {
                    loc: region.loc.clone(),
                    function_name: strip_crate_hashes(function_name),
                    true_count: (!region.count.is_zero()).then(|| count(region.count)),
                    false_count: (!region.false_count.is_zero()).then(|| count(region.false_count)),
                });
            } else {
                result.insert(
                    function_name,
                    region.loc.clone(),
                    count(region.count) as usize,
                );
            }
        }
        Ok(())
    }
}

/// Visit dependencies first without recursing on the depth of an object's expression graph.
fn visit_expressions(
    expressions: &[Expression],
    mut visit: impl FnMut(usize, &Expression),
) -> Result<()> {
    #[derive(Clone, Copy)]
    enum State {
        Unseen,
        Visiting,
        Done,
    }
    let mut states = vec![State::Unseen; expressions.len()];
    let mut stack = Vec::new();
    for root in 0..expressions.len() {
        if matches!(states[root], State::Done) {
            continue;
        }
        stack.push(root);
        'resolve: while let Some(&index) = stack.last() {
            let expr = &expressions[index];
            states[index] = State::Visiting;
            for counter in [expr.lhs, expr.rhs] {
                if !counter.is_expression() {
                    continue;
                }
                let id = counter.id as usize;
                match states[id] {
                    State::Visiting => anyhow::bail!("cyclic coverage expression #{id}"),
                    State::Unseen => {
                        stack.push(id);
                        continue 'resolve;
                    }
                    State::Done => {}
                }
            }
            visit(index, expr);
            states[index] = State::Done;
            stack.pop();
        }
    }
    Ok(())
}

/// A shared function can appear in objects with different filename tables.
/// Combine its profile identity with just the source files mapped by its regions.
fn function_mapping_key(func: &FunctionRecordV3, paths: &[PathBuf]) -> (u64, u64, u64) {
    let mut filenames = DefaultHasher::new();
    for group in func.regions.chunk_by(|a, b| a.file_id == b.file_id) {
        paths[group[0].file_id].hash(&mut filenames);
    }
    (
        func.header.name_hash,
        func.header.fn_hash,
        filenames.finish(),
    )
}

fn parse_coverage_mapping<'data, R: ReadRef<'data>>(
    endian: Endianness,
    section: &Section<'data, '_, R>,
) -> Result<FxHashMap<u64, Vec<PathBuf>>, SectionReadError> {
    let data = section
        .data()
        .map_err(|_| SectionReadError::EmptySection(LlvmSection::CoverageMap))?;
    parse_filename_tables(endian, data)
}

fn parse_filename_tables(
    endian: Endianness,
    mut data: &[u8],
) -> Result<FxHashMap<u64, Vec<PathBuf>>, SectionReadError> {
    let mut result = FxHashMap::default();
    while !data.is_empty() {
        let data_len = data.len();
        // Read the number of affixed function records (now just 0 as not in this header)
        debug_assert_eq!(endian.read_i32(data[0..4].try_into().unwrap()), 0);
        let filename_data_len = endian.read_i32(data[4..8].try_into().unwrap());
        // Read the length of the affixed string that contains encoded coverage mapping data (now 0
        // as not in this header)
        debug_assert_eq!(endian.read_i32(data[8..12].try_into().unwrap()), 0);
        let format_version = endian.read_u32(data[12..16].try_into().expect("four version bytes"));

        let hash = md5::compute(&data[16..(filename_data_len as usize + 16)]);
        let hash = endian.read_u64(hash.0[..8].try_into().unwrap());

        let bytes = &data[16..];
        // Only encoded versions >= 5 have a compilation directory at index zero.
        // Resolve now, while we still know the version of this particular table.
        let (bytes, file_strings) = parse_path_list(bytes, format_version.into())
            .map_err(|_: nom::Err<NomError<_>>| SectionReadError::InvalidPathList)?;
        result.insert(hash, file_strings);
        let read_len = data_len - bytes.len();
        let padding = if !bytes.is_empty() && (read_len & 0x07) != 0 {
            8 - (read_len & 0x07)
        } else {
            0
        };
        if padding > bytes.len() {
            break;
        }
        data = &bytes[padding..];
    }
    Ok(result)
}

// Strictly speaking, parsing __llvm_covfun ought to depend on the version number
// observed in the __llvm_covmap headers.
//
// But in practice there haven’t been any non-additive changes to the covfun format
// in a long time, which is why you can get away with parsing them independently,
// at least for now.
fn parse_coverage_functions(endian: Endianness, mut bytes: &[u8]) -> Result<Vec<FunctionRecordV3>> {
    let mut functions = Vec::new();
    while !bytes.is_empty() {
        let (raw, data) = bytes
            .split_first_chunk::<28>()
            .context("truncated coverage function header")?;
        let header = FunctionRecordHeader {
            name_hash: endian.read_u64(raw[..8].try_into().expect("eight name hash bytes")),
            data_len: endian.read_u32(raw[8..12].try_into().expect("four length bytes")),
            fn_hash: endian.read_u64(raw[12..20].try_into().expect("eight function hash bytes")),
            filenames_ref: endian
                .read_u64(raw[20..].try_into().expect("eight filename hash bytes")),
        };
        let (payload, rest) = data
            .split_at_checked(header.data_len as usize)
            .context("truncated coverage function payload")?;
        functions.push(
            parse_function_mapping(header, payload).context("invalid coverage function mapping")?,
        );

        // Records start on eight-byte boundaries. The last record can omit padding.
        let len = raw.len() + payload.len();
        let padding = len.next_multiple_of(8) - len;
        bytes = &rest[padding.min(rest.len())..];
    }
    Ok(functions)
}

fn parse_function_mapping(
    header: FunctionRecordHeader,
    mut data: &[u8],
) -> Result<FunctionRecordV3> {
    use leb128::read::unsigned;

    let file_count = unsigned(&mut data)?;
    let mut filename_indices = Vec::new();
    for _ in 0..file_count {
        filename_indices.push(unsigned(&mut data)?);
    }

    // Check for at least one byte per operand before allocating the expression table.
    let expr_count = usize::try_from(unsigned(&mut data)?)?;
    anyhow::ensure!(
        expr_count <= data.len() / 2,
        "truncated coverage expressions"
    );
    let mut expressions = vec![Expression::default(); expr_count];
    for i in 0..expr_count {
        let lhs = parse_counter(unsigned(&mut data)?, &mut expressions)
            .context("invalid left expression reference")?;
        let rhs = parse_counter(unsigned(&mut data)?, &mut expressions)
            .context("invalid right expression reference")?;
        expressions[i].lhs = lhs;
        expressions[i].rhs = rhs;
    }

    let (_, regions) = parse_mapping_regions(data, &filename_indices, &mut expressions)
        .map_err(|_| anyhow::anyhow!("invalid coverage mapping regions"))?;

    // Reject cycles before any function from this object can affect the report
    // or suppress a valid duplicate from a later object.
    visit_expressions(&expressions, |_, _| {})?;

    // TODO: Propagate counters from the first region of each expanded file to its
    // expansion region. Nested expansions may require multiple passes.
    Ok(FunctionRecordV3 {
        header,
        regions,
        expressions,
    })
}

/// Parses `__llvm_prf_names`: a sequence of length-prefixed, optionally zlib-compressed chunks
/// (see `parse_string_ref`), each containing one or more `\x01`-separated raw function names.
/// Returns a map from each name's `compute_hash` to the name itself.
fn parse_profile_names<'data, R: ReadRef<'data>>(
    section: &Section<'data, '_, R>,
) -> Result<FxHashMap<u64, String>, SectionReadError> {
    let Ok(mut input) = section.data() else {
        return Err(SectionReadError::EmptySection(LlvmSection::ProfileNames));
    };
    let mut result = FxHashMap::default();
    while !input.is_empty() {
        // COFF sections include zero-valued sentinels
        // and may have padding between chunks.
        if input[0] == 0 {
            input = &input[1..];
            continue;
        }
        let Ok((rest, names)) = parse_string_ref::<NomError<_>>(input) else {
            break;
        };
        for name in names.split(crate::instrumentation_profile::raw_profile::INSTR_PROF_NAME_SEP) {
            if !name.is_empty() {
                result.insert(compute_hash(name.as_bytes()), name.to_string());
            }
        }
        input = rest;
    }
    Ok(result)
}

/// This code is ported from `RawCoverageMappingReader::readMappingRegionsSubArray`
fn parse_mapping_regions<'a>(
    mut bytes: &'a [u8],
    file_indices: &[u64],
    expressions: &mut [Expression],
) -> IResult<&'a [u8], Vec<CounterMappingRegion>> {
    const GAP_REGION_BIT: u64 = 1 << 31;

    let mut mapping = vec![];
    for i in file_indices {
        let (data, regions_len) = parse_leb128(bytes)?;
        bytes = data;
        let mut last_line = 0;
        for _ in 0..regions_len {
            let mut mcdc_params = None;

            let mut false_count = Counter::default();
            let mut kind = RegionKind::Code;
            let (data, raw_header) = parse_leb128(bytes)?;
            bytes = data;
            let mut expanded_file_id = 0;
            let mut decode_counter = |value| {
                parse_counter(value, expressions).ok_or_else(|| {
                    nom::Err::Failure(NomError::new(data, nom::error::ErrorKind::Verify))
                })
            };
            let mut counter = decode_counter(raw_header)?;
            if counter.is_zero() {
                if raw_header & Counter::ENCODING_EXPANSION_REGION_BIT > 0 {
                    kind = RegionKind::Expansion;
                    expanded_file_id = raw_header >> Counter::ENCODING_TAG_AND_EXP_REGION_BITS;
                    if expanded_file_id >= file_indices.len() as u64 {
                        panic!("expanded_file_id is invalid");
                    }
                } else {
                    let shifted_counter = raw_header >> Counter::ENCODING_TAG_AND_EXP_REGION_BITS;
                    match shifted_counter.try_into() {
                        Ok(RegionKind::Code) => {}
                        Ok(RegionKind::Skipped) => {
                            kind = RegionKind::Skipped;
                            counter = Counter::default();
                        }
                        Ok(RegionKind::Branch) => {
                            kind = RegionKind::Branch;
                            let (data, c1) = parse_leb128(bytes)?;
                            let (data, c2) = parse_leb128(data)?;

                            counter = decode_counter(c1)?;
                            false_count = decode_counter(c2)?;
                            bytes = data;
                        }
                        Ok(RegionKind::MCDCBranch) => {
                            kind = RegionKind::MCDCBranch;
                            let (data, c1) = parse_leb128(bytes)?;
                            let (data, c2) = parse_leb128(data)?;

                            counter = decode_counter(c1)?;
                            false_count = decode_counter(c2)?;

                            let (data, id1) = parse_leb128(data)?;
                            let (data, tid1) = parse_leb128(data)?;
                            let (data, fid1) = parse_leb128(data)?;
                            bytes = data;

                            mcdc_params = Some(MCDCParams::Branch(BranchParameters {
                                id: id1.try_into().unwrap(),
                                false_cond: fid1.try_into().unwrap(),
                                true_cond: tid1.try_into().unwrap(),
                            }));
                        }
                        Ok(RegionKind::MCDCDecision) => {
                            kind = RegionKind::MCDCDecision;
                            let (data, bidx) = parse_leb128(data)?;
                            let (data, nc) = parse_leb128(data)?;
                            bytes = data;

                            mcdc_params = Some(MCDCParams::Decision(DecisionParameters {
                                bitmap_idx: bidx.try_into().unwrap(),
                                num_conditions: nc.try_into().unwrap(),
                            }));
                        }
                        e => panic!("Malformed: {:?}", e),
                    }
                }
            }

            let (data, delta_line) = parse_leb128(bytes)?;
            let (data, column_start) = parse_leb128(data)?;
            let (data, lines_len) = parse_leb128(data)?;
            let (data, mut column_end) = parse_leb128(data)?;
            bytes = data;

            if column_end & GAP_REGION_BIT != 0 {
                kind = RegionKind::Gap;
                column_end &= !GAP_REGION_BIT;
            }

            let (column_start, column_end) = if column_start == 0 && column_end == 0 {
                (1usize, usize::MAX)
            } else {
                (column_start as usize, column_end as usize)
            };

            let line_start = last_line + delta_line as usize;
            let line_end = line_start + lines_len as usize;
            last_line = line_start;

            // Add region working-out-stuff
            mapping.push(CounterMappingRegion {
                kind,
                count: counter,
                false_count,
                file_id: *i as usize,
                expanded_file_id: expanded_file_id as _,
                loc: SourceLocation {
                    line_start,
                    line_end,
                    column_start,
                    column_end,
                },
                mcdc_params,
            });
        }
    }
    Ok((bytes, mapping))
}

// Linked binaries can carry the raw layout version even when the supplied profile
// is indexed or textual. Relocatable objects and stripped binaries may lack it.
fn raw_profile_version<'data>(file: &impl Object<'data>) -> Option<u64> {
    let symbol = file.symbol_by_name("__llvm_profile_raw_version")?;
    let section = file.section_by_index(symbol.section_index()?).ok()?;
    let bytes = section.data_range(symbol.address(), 8).ok()??;
    Some(file.endianness().read_u64(bytes.try_into().ok()?) & !VARIANT_MASKS_ALL)
}

fn parse_profile_data(
    data: &[u8],
    endian: Endianness,
    arch: Architecture,
    version: Option<u64>,
) -> Result<Vec<ProfileData>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }

    // (record stride, NumCounters offset) for raw versions through v8, v9–10
    // (BitmapPtr) and v11 (UniformCounterPtr). The first two hashes are always u64.
    let layouts = match arch.address_size() {
        Some(AddressSize::U64) => [(48, 40), (64, 48), (72, 56)],
        Some(AddressSize::U32) => [(40, 28), (48, 32), (56, 36)],
        _ => anyhow::bail!("unsupported profile data architecture: {arch:?}"),
    };
    let candidates = match version {
        Some(..=8) => &layouts[..1],
        Some(9 | 10) => &layouts[1..2],
        Some(11) => &layouts[2..],
        Some(v) => anyhow::bail!("unsupported raw profile data version {v}"),
        None => &layouts[..],
    };

    // On i386 the final record can lack four bytes of linker padding. In v10
    // the third value-site count fills that space, so all 48 bytes are required.
    let tail = if arch == Architecture::I386 && version != Some(10) && data.len() % 8 == 4 {
        4
    } else {
        0
    };
    let count = |record: &[u8], offset: usize| {
        endian.read_u32(
            record[offset..offset + 4]
                .try_into()
                .expect("four counter count bytes"),
        )
    };
    // Without a version, the section length alone can fit several layouts.
    // Each instrumented function must have at least one counter.
    let mut matching = candidates.iter().copied().filter(|&(stride, offset)| {
        (data.len() + tail) % stride == 0
            && data.chunks(stride).all(|record| count(record, offset) != 0)
    });
    let Some((stride, offset)) = matching.next() else {
        anyhow::bail!("invalid profile data section ({} bytes)", data.len());
    };
    anyhow::ensure!(matching.next().is_none(), "ambiguous profile data layout");

    Ok(data
        .chunks(stride)
        .map(|record| ProfileData {
            name_md5: endian.read_u64(record[..8].try_into().expect("eight name hash bytes")),
            structural_hash: endian
                .read_u64(record[8..16].try_into().expect("eight function hash bytes")),
            counters_len: count(record, offset),
        })
        .collect())
}

fn parse_profile_counters<'data, R: ReadRef<'data>>(
    endian: Endianness,
    section: &Section<'data, '_, R>,
) -> Result<Vec<u64>, SectionReadError> {
    if let Ok(data) = section.data() {
        let mut result = vec![];
        for i in (0..data.len()).step_by(8) {
            if data.len() < (i + 8) {
                break;
            }
            result.push(endian.read_u64(data[i..(i + 8)].try_into().unwrap()));
        }
        Ok(result)
    } else {
        Err(SectionReadError::EmptySection(LlvmSection::ProfileCounts))
    }
}

/// LLVM encodes the operation on the reference, so a forward reference sets the
/// kind of an expression whose operands may still be unread.
fn parse_counter(input: u64, exprs: &mut [Expression]) -> Option<Counter> {
    let ty = (Counter::ENCODING_TAG_MASK & input) as u8;
    let id = input >> 2; // For zero we don't actually care about this but we'll still do it
    let kind = match ty {
        0 => CounterType::Zero,
        1 => CounterType::ProfileInstrumentation,
        2 | 3 => {
            let expr_kind = if ty == 2 {
                ExprKind::Subtract
            } else {
                ExprKind::Add
            };
            let index = usize::try_from(id).ok()?;
            exprs.get_mut(index)?.set_kind(expr_kind);
            CounterType::Expression(expr_kind)
        }
        _ => unreachable!(),
    };
    Some(Counter { kind, id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrumentation_profile::types::{
        compute_hash, InstrProfRecord, NamedInstrProfRecord,
    };
    use std::sync::Arc;

    /// An empty section has no functions. Every nonempty record needs a full header and mapping.
    #[test]
    fn truncated_coverage_functions_return_errors() {
        let parse = |bytes: &[u8]| parse_coverage_functions(Endianness::Little, bytes);
        assert!(parse(&[]).expect("empty section").is_empty());
        for len in 1..=28 {
            assert!(parse(&[0; 28][..len]).is_err(), "accepted {} bytes", len);
        }

        // First mapping from tests/data/cov/simple_project, without its alignment padding.
        let mapping = [1, 1, 0, 1, 1, 4, 1, 3, 2];
        let mut record = vec![0; 28];
        record[8] = mapping.len() as u8;
        record.extend_from_slice(&mapping);
        assert_eq!(parse(&record).expect("complete record").len(), 1);

        // The declared payload must fit, and the decoder must stop at its boundary
        // even when the rest of the section contains bytes that would complete it.
        assert!(parse(&record[..record.len() - 1]).is_err());
        for len in 1..mapping.len() {
            record[8] = len as u8;
            assert!(parse(&record).is_err(), "accepted {} mapping bytes", len);
        }
    }

    /// Expression references may point forward, but must stay in the declared table.
    #[test]
    fn coverage_expression_references_must_be_declared() {
        let parse = |mapping: &[u8]| {
            let mut record = vec![0; 28];
            record[8] = mapping.len() as u8;
            record.extend_from_slice(mapping);
            parse_coverage_functions(Endianness::Little, &record)
        };
        // Counter tag 3 is addition. Encoded counters 3 and 7 refer to expressions 0 and 1.
        let valid = [
            1, 1, 2, 7, 1, 1, 5, // two expressions, the first referring to the second
            1, 3, 1, 16, 0, 33, // one code region referring to the first
        ];
        let functions = parse(&valid).expect("valid forward reference");
        assert_eq!(functions[0].expressions[1].kind, ExprKind::Add);
        // Both references are in bounds, but neither expression can be evaluated.
        let mut cyclic = valid;
        cyclic[5] = 3;
        assert!(parse(&cyclic).is_err());
        assert!(parse(&[1, 1, 0, 1, 3, 1, 16, 0, 33]).is_err());
        assert!(parse(&[1, 1, 1, 7, 1, 1, 3, 1, 16, 0, 33]).is_err());
        assert!(parse(&[1, 1, 0, 1, 32, 1, 3, 1, 16, 0, 33]).is_err());
    }

    /// Even when NumCounters fits, the rest of the record must be present.
    #[test]
    fn incomplete_profile_data_records_return_errors() {
        let mut data = [0; 96];
        data[40] = 2;
        data[48] = 1; // The next name hash could look like NumCounters in a 64-byte layout.
        data[88] = 3;
        for len in [1, 40, 41, 44, 47, 49, 64, 95] {
            assert!(
                parse_profile_data(
                    &data[..len],
                    Endianness::Little,
                    Architecture::X86_64,
                    Some(8)
                )
                .is_err(),
                "accepted a partial record at length {}",
                len
            );
        }
    }

    /// Clang 18's i386 object ends immediately after NumBitmapBytes.
    #[test]
    fn i386_profile_record_can_end_before_alignment_padding() {
        let mut data = [0; 44];
        data[32] = 2;
        let records = parse_profile_data(&data, Endianness::Little, Architecture::I386, None)
            .expect("complete i386 record");
        assert_eq!(records[0].counters_len, 2);
    }

    /// Clang 22 emits 48-byte records on 32-bit targets with NumCounters
    /// at byte 32, unlike a 48-byte record from an older 64-bit object.
    #[test]
    fn profile_data_uses_target_pointer_width_and_byte_order() {
        let mut data = [0; 48];
        data[..8].copy_from_slice(&0x1234u64.to_be_bytes());
        data[8..16].copy_from_slice(&0x5678u64.to_be_bytes());
        data[32..36].copy_from_slice(&3u32.to_be_bytes());
        let records = parse_profile_data(&data, Endianness::Big, Architecture::PowerPc, None)
            .expect("32-bit big-endian profile data");
        assert_eq!(
            records,
            [ProfileData {
                name_md5: 0x1234,
                structural_hash: 0x5678,
                counters_len: 3,
            }]
        );
    }

    /// A stripped binary can have a section length divisible by both 48 and 64.
    #[test]
    fn profile_data_without_version_checks_record_boundaries() {
        let mut data = [0; 192];
        for (record, count) in data.chunks_exact_mut(64).zip([2u32, 1, 3]) {
            record[48..52].copy_from_slice(&count.to_le_bytes());
        }
        let records = parse_profile_data(&data, Endianness::Little, Architecture::X86_64, None)
            .expect("three complete 64-byte records");
        assert_eq!(
            records.iter().map(|r| r.counters_len).collect::<Vec<_>>(),
            [2, 1, 3]
        );
    }

    /// The object owns the filename encoding, independent of the profile used for counts.
    #[test]
    fn coverage_filenames_are_independent_of_profile_version() {
        let object = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov/simple_project");
        let expected = read_object_file(&object, 8).expect("valid coverage mapping");
        for file in ["src/lib.rs", "src/unused.rs"] {
            assert!(expected
                .cov_map
                .values()
                .flatten()
                .any(|p| p.ends_with(file)));
        }
        for version in [1, 2, 4] {
            let info = read_object_file(&object, version).expect("valid coverage mapping");
            assert_eq!(info.cov_map, expected.cov_map);
        }
    }

    /// Copying individual records must preserve coverage without a duplicate to trigger merging.
    #[test]
    fn pushed_records_preserve_coverage() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov");
        let objects = [dir.join("simple_project")];
        let parsed = crate::parse(dir.join("simple_project.profraw")).expect("valid profile");
        let mut built = InstrumentationProfile::new(
            parsed.version(),
            false,
            parsed.is_ir_level_profile(),
            false,
        );
        for record in parsed.records() {
            built.push_record(record.clone());
        }

        let report = |profile: &InstrumentationProfile| {
            CoverageMapping::new(&objects, profile, false)
                .expect("valid profile")
                .generate_report()
                .expect("valid coverage mapping")
        };
        let expected = report(&parsed);
        assert!(expected.files.values().any(|file| file.max_hits() > 0));
        let actual = report(&built);
        assert_eq!(actual.files.len(), expected.files.len());
        for (path, file) in expected.files {
            assert_eq!(actual.files[&path].hits, file.hits, "{}", path.display());
        }
    }

    /// A text profile has no format version but still supplies counters for the object.
    #[test]
    fn coverage_uses_counters_from_text_profiles() {
        let objects = [Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov/simple_project")];
        let profile = crate::parse_bytes(
            b"_RNvCsfLp1rpBGC7M_14simple_project15branch_test_one\n0xbb0488a626862285\n3\n5\n0\n0\n",
        )
        .expect("valid text profile");
        let report = CoverageMapping::new(&objects, &profile, false)
            .expect("text profile should support coverage")
            .generate_report()
            .expect("valid coverage mapping");
        let (_, result) = report
            .files
            .iter()
            .find(|(path, _)| path.ends_with("src/lib.rs"))
            .expect("mapped library source");
        assert_eq!(result.hits_for_line(4), Some(5));
    }

    fn filename_table(version: u32, names: &[&str]) -> CoverageMappingInfo {
        let mut payload = Vec::new();
        for name in names {
            leb128::write::unsigned(&mut payload, name.len() as u64).expect("write length");
            payload.extend(name.as_bytes());
        }
        let mut table = vec![names.len() as u8];
        leb128::write::unsigned(&mut table, payload.len() as u64).expect("write table length");
        table.push(0); // uncompressed
        table.extend(payload);
        let mut section = Vec::new();
        for field in [0, table.len() as u32, 0, version] {
            section.extend(field.to_le_bytes());
        }
        section.extend(table);
        CoverageMappingInfo {
            cov_map: parse_filename_tables(Endianness::Little, &section).expect("valid map"),
            cov_fun: vec![],
            prof_counts: None,
            prof_data: None,
            prof_names: FxHashMap::default(),
        }
    }

    /// Before encoded version 5 entry zero is itself a source file.
    #[test]
    fn legacy_filenames_keep_their_indices_and_paths() {
        let info = filename_table(4, &["a.c", "src/b.c"]);
        let id = *info.cov_map.keys().next().expect("filename table");
        assert_eq!(
            info.get_files_from_id(id),
            [PathBuf::from("a.c"), PathBuf::from("src/b.c")]
        );
    }

    /// An absolute source in the middle of a table never changes the compilation directory.
    #[test]
    fn relative_files_use_the_compilation_directory() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let external = root.join("library/core/src/fmt.rs");
        for dir in [PathBuf::from("."), PathBuf::from("work"), root.join("work")] {
            let info = filename_table(
                5,
                &[
                    dir.to_str().expect("fixture directory"),
                    "src/lib.rs",
                    external.to_str().expect("fixture path"),
                    "src/main.rs",
                ],
            );
            let id = *info.cov_map.keys().next().expect("filename table");
            assert_eq!(
                info.get_files_from_id(id),
                [
                    dir.clone(),
                    dir.join("src/lib.rs"),
                    external.clone(),
                    dir.join("src/main.rs"),
                ]
            );
        }
    }

    /// Missing and malformed objects follow the same policy alone or alongside a valid object.
    #[test]
    fn object_errors_respect_the_policy_in_any_position() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov");
        let good = dir.join("simple_project");
        let profile_path = dir.join("simple_project.profraw");
        let profile = crate::parse(&profile_path).expect("fixture profile");
        let report = |objects: &[PathBuf], allow_parsing_failures| {
            CoverageMapping::new(objects, &profile, allow_parsing_failures)
                .expect("valid profile")
                .generate_report()
        };
        let expected = report(std::slice::from_ref(&good), false).expect("valid object");
        assert!(expected.files.values().any(|file| file.max_hits() > 0));

        for bad in [dir.join("missing-object"), profile_path] {
            let alone = std::slice::from_ref(&bad);
            assert!(report(alone, false).is_err(), "accepted {:?}", bad);
            let empty = report(alone, true).expect("skip the only object");
            assert!(empty.files.is_empty());

            for objects in [[bad.clone(), good.clone()], [good.clone(), bad]] {
                assert!(report(&objects, false).is_err(), "accepted {:?}", objects);
                let actual = report(&objects, true).expect("skip invalid object");
                assert_eq!(actual.files.len(), expected.files.len());
                for (path, file) in &expected.files {
                    assert_eq!(actual.files[path].hits, file.hits);
                    assert_eq!(actual.files[path].hits_by_function, file.hits_by_function);
                }
            }
        }
    }

    fn function_coverage(data: &[u8], profile: &[u8]) -> Result<CoverageResult> {
        let paths = [PathBuf::from("b.c")];
        let header = FunctionRecordHeader {
            name_hash: compute_hash("main"),
            fn_hash: 1,
            data_len: data.len() as u32,
            filenames_ref: 0,
        };
        let func = parse_function_mapping(header, data).expect("valid function mapping");
        let profile = crate::parse_bytes(profile).expect("valid counters");
        let mapping = CoverageMapping::new(&[], &profile, false).expect("valid profile");
        let mut report = CoverageReport::default();
        mapping
            .insert_function(&mut report, &paths, "main", &func)
            .inspect_err(|_| assert!(report.files.is_empty(), "partial function coverage"))?;
        Ok(report.files.remove(&paths[0]).expect("mapped source file"))
    }

    /// Only an absent function gets zero hits. A different structural hash or
    /// a short counter list means the profile came from an incompatible build.
    #[test]
    fn missing_and_incompatible_records_are_distinct() {
        for data in [
            // A valid code region precedes a branch whose false counter is missing.
            &[1, 0, 0, 2, 1, 1, 1, 0, 8, 32, 1, 5, 0, 4, 0, 5][..],
            // Only the expression for the false outcome references #1.
            &[1, 0, 1, 1, 5, 1, 32, 1, 2, 1, 4, 0, 5],
        ] {
            assert!(function_coverage(data, b"main\n1\n1\n1\n").is_err());
            assert!(function_coverage(data, b"main\n2\n2\n3\n1\n").is_err());
            let unused = function_coverage(data, b"other\n1\n1\n1\n").expect("unused function");
            assert_eq!(unused.branches[0].true_count, Some(0));
            assert_eq!(unused.branches[0].false_count, Some(0));
        }
    }

    /// Direct and computed outcomes can both exceed the pointer width on i686.
    #[test]
    fn branch_counts_preserve_64_bits() {
        let data = [1, 0, 1, 1, 5, 1, 32, 5, 2, 1, 4, 0, 5]; // #1 and #0 - #1
        let result = function_coverage(&data, b"main\n1\n2\n9223372036854775808\n4294967296\n")
            .expect("mapped branch");
        let branch = &result.branches[0];
        assert_eq!(branch.true_count, Some(1 << 32));
        assert_eq!(branch.false_count, Some((1 << 63) - (1 << 32)));
    }

    /// Clang maps both the condition and its branch outcomes to the same source span.
    #[test]
    fn branch_outcomes_do_not_add_to_condition_hits() {
        for branch in [
            &[32, 5, 2][..],      // branch with true and false counters
            &[48, 5, 2, 1, 0, 0], // MC/DC branch with additional condition IDs
        ] {
            let bytes = [
                &[1, 0, 1, 1, 5][..], // one file, expression 0 = #0 - #1 (false hits)
                &[3, 1, 2, 7, 0, 15], // three regions, condition at 2:7..2:15
                branch,
                &[0, 7, 0, 15],    // same span as the condition
                &[5, 1, 5, 0, 13], // true arm at 3:5..3:13
            ]
            .concat();
            let result =
                function_coverage(&bytes, b"main\n1\n2\n10\n3\n").expect("mapped function");
            let condition = SourceLocation {
                line_start: 2,
                column_start: 7,
                line_end: 2,
                column_end: 15,
            };
            assert_eq!(
                result.branches,
                [BranchRegion {
                    loc: condition.clone(),
                    function_name: "main".into(),
                    true_count: Some(3),
                    false_count: Some(7),
                }]
            );
            assert_eq!(result.hits[&condition], 10);
            assert_eq!(result.hits_by_function["main"][&condition], 10);
            assert_eq!(result.hits_for_line(2), Some(10));
            let true_arm = SourceLocation {
                line_start: 3,
                column_start: 5,
                line_end: 3,
                column_end: 13,
            };
            assert_eq!(result.hits[&true_arm], 3);
        }
    }

    /// In a short-circuit OR the second operand runs only when the first was false.
    /// Both counters of a branch can depend on other expressions.
    #[test]
    fn branch_expressions_on_the_same_line() {
        let data = [
            1, 0, 2, 1, 5, 2, 9, // e0 = #0 - #1, e1 = e0 - #2
            2, // two branches on line 2
            32, 5, 2, 2, 7, 0, 8, // #1 true, e0 false
            32, 6, 9, 0, 12, 0, 13, // e1 true, #2 false
        ];
        let result = function_coverage(&data, b"main\n1\n3\n10\n3\n2\n").expect("mapped function");
        let mut outcomes: Vec<_> = result
            .branches
            .iter()
            .map(|b| (b.loc.column_start, b.true_count, b.false_count))
            .collect();
        outcomes.sort_unstable();
        assert_eq!(outcomes, [(7, Some(3), Some(7)), (12, Some(5), Some(2))]);
        assert_eq!(result.hits_for_line(2), None);
    }

    /// llvm-cov omits fully folded branches. A runtime count of zero still
    /// represents an instrumented outcome, even when its sibling was folded.
    #[test]
    fn distinguishes_folded_and_untaken_outcomes() {
        let data = [
            1, 0, 0, 3, // one file, no expressions, three branches
            32, 0, 0, 1, 1, 0, 2, // both folded
            32, 0, 1, 1, 1, 0, 2, // true folded
            32, 1, 0, 1, 1, 0, 2, // false folded
        ];
        let result = function_coverage(&data, b"main\n1\n1\n0\n").expect("mapped function");
        let mut outcomes: Vec<_> = result
            .branches
            .iter()
            .map(|b| (b.loc.line_start, b.true_count, b.false_count))
            .collect();
        outcomes.sort_unstable();
        assert_eq!(outcomes, [(2, None, Some(0)), (3, Some(0), None)]);
    }

    /// Clang emits a skipped region for an #if 0 block inside an instrumented function.
    #[test]
    fn skipped_region_inside_function() {
        let bytes = [
            2, // region count
            1, 1, 16, 6, 2, // function body at 1:16..7:2
            16, 1, 1, 3, 7, // #if 0 through #endif at 2:1..5:7
        ];
        let (_, regions) =
            parse_mapping_regions(&bytes, &[0], &mut []).expect("valid mapping regions");
        assert_eq!(regions[0].kind, RegionKind::Code);
        assert_eq!(regions[0].count, Counter::instrumentation(0));
        assert_eq!(regions[1].kind, RegionKind::Skipped);
        assert_eq!(regions[1].count, Counter::default());
    }

    /// Clang marks the gap between an if condition and its body in the end column.
    /// The body uses the same counter but remains a code region.
    #[test]
    fn gap_flag_is_removed_from_end_column() {
        let bytes = [
            2, // region count
            5, 2, 13, 0, 0x8e, 0x80, 0x80, 0x80, 0x08, // gap 2:13..2:14
            5, 0, 14, 2, 4, // code 2:14..4:4
        ];
        let (_, regions) =
            parse_mapping_regions(&bytes, &[0], &mut []).expect("valid mapping regions");
        assert_eq!(regions[0].kind, RegionKind::Gap);
        assert_eq!(regions[0].loc.column_end, 14);
        assert_eq!(regions[1].kind, RegionKind::Code);
        assert_eq!(regions[1].loc.column_end, 4);
    }

    /// Two binaries can assign different file IDs to a shared definition, while
    /// identically named functions in different source files remain distinct.
    #[test]
    fn shared_function_identity_uses_resolved_source_paths() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov");
        let profile = crate::parse(dir.join("simple_project.profraw")).expect("valid profile");
        let mut info = read_object_file(
            &dir.join("simple_project"),
            profile.version().expect("fixture profile version"),
        )
        .expect("valid coverage mapping");
        let mut func = info.cov_fun.pop().expect("fixture function");
        let mut paths = info.get_files_from_id(func.header.filenames_ref);
        let original = function_mapping_key(&func, &paths);

        paths.insert(0, PathBuf::from("other.rs"));
        func.header.filenames_ref = compute_hash("other file table");
        for region in &mut func.regions {
            region.file_id += 1;
        }
        assert_eq!(function_mapping_key(&func, &paths), original);

        paths[func.regions[0].file_id] = PathBuf::from("different.rs");
        assert_ne!(function_mapping_key(&func, &paths), original);
    }

    /// Mapping counters belong to a structural version, not merely a function name.
    #[test]
    fn coverage_mapping_selects_matching_function_hash() {
        let mut profile = InstrumentationProfile::new(Some(7), false, false, false);
        let name_hash = compute_hash("function");
        for (hash, count) in [(7, 2), (8, 5), (7, 1)] {
            profile.push_record(NamedInstrProfRecord {
                name: Some(Arc::from("function")),
                name_hash: Some(name_hash),
                hash: Some(hash),
                record: InstrProfRecord {
                    counts: vec![count],
                    ..Default::default()
                },
            });
        }
        let mapping = CoverageMapping::new(&[], &profile, false).expect("valid profile version");
        for (hash, expected) in [(7, Some(3)), (8, Some(5)), (9, None)] {
            let function = FunctionRecordV3 {
                header: FunctionRecordHeader {
                    name_hash,
                    fn_hash: hash,
                    data_len: 0,
                    filenames_ref: 0,
                },
                regions: vec![],
                expressions: vec![],
            };
            assert_eq!(
                mapping.function_counts(&function).map(|counts| counts[0]),
                expected
            );
        }
    }
}
