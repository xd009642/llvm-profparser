use nom::number::Endianness;
use rustc_hash::FxHashMap;
use std::cmp::Ordering;
use std::convert::TryInto;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use tracing::warn;

/// ~VARIANT_MASKS_ALL & Header.version is the version number
pub(crate) const VARIANT_MASKS_ALL: u64 = 0xff00_0000_0000_0000;
/// This is taken from `llvm/include/llvm/ProfileData/InstrProfileData.inc`
pub(crate) const VARIANT_MASK_IR_PROF: u64 = 1u64 << 56;
/// This is taken from `llvm/include/llvm/ProfileData/InstrProfileData.inc`
pub(crate) const VARIANT_MASK_CSIR_PROF: u64 = 1u64 << 57;
/// This is taken from `llvm/include/llvm/ProfileData/InstrProfileData.inc`
pub(crate) const VARIANT_MASK_BYTE_COVERAGE: u64 = 1u64 << 60;
/// This is taken from `llvm/include/llvm/ProfileData/InstrProfileData.inc`
pub(crate) const VARIANT_MASK_FUNCTION_ENTRY_ONLY: u64 = 1u64 << 61;
/// This is taken from `llvm/include/llvm/ProfileData/InstrProfileData.inc`
pub(crate) const VARIANT_MASK_MEMORY_PROFILE: u64 = 1u64 << 62;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub enum ValueKind {
    IndirectCallTarget = 0,
    MemOpSize = 1,
}

impl ValueKind {
    pub const fn len() -> usize {
        2
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Symtab {
    pub names: FxHashMap<u64, Arc<str>>,
}

impl Symtab {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let mut names = FxHashMap::default();
        names.reserve(capacity);
        Self { names }
    }
}

pub fn compute_hash(data: impl AsRef<[u8]>) -> u64 {
    let hash = md5::compute(data).0[..8].try_into().unwrap_or_default();
    u64::from_le_bytes(hash)
}

fn compute_be_hash(data: impl AsRef<[u8]>) -> u64 {
    let hash = md5::compute(data).0[..8].try_into().unwrap_or_default();
    u64::from_be_bytes(hash)
}

impl Symtab {
    /// Number of symbols in the table
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// True if there are no symbols in the table
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Interpret the first eight MD5 bytes in the specified byte order.
    /// LLVM name references use the little-endian default on all targets.
    pub fn add_func_name(&mut self, name: Arc<str>, endianness: Option<Endianness>) {
        let hash = match endianness {
            Some(Endianness::Big) => compute_be_hash(name.as_bytes()),
            _ => compute_hash(name.as_bytes()),
        };
        self.names.insert(hash, name);
    }

    pub fn add_func_name_with_hash(&mut self, name: Arc<str>, hash: u64) {
        self.names.insert(hash, name);
    }

    pub fn contains(&self, hash: u64) -> bool {
        self.names.contains_key(&hash)
    }

    pub fn get(&self, hash: u64) -> Option<&str> {
        self.names.get(&hash).map(AsRef::as_ref)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&u64, &str)> {
        self.names.iter().map(|(hash, name)| (hash, name.as_ref()))
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub enum InstrumentationLevel {
    FrontEnd,
    Ir,
}

impl fmt::Display for InstrumentationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrontEnd => write!(f, "Front-end"),
            Self::Ir => write!(f, "IR"),
        }
    }
}

// LLVM 18 indexes the truth table, while LLVM 19+ numbers short-circuit
// paths. Raw and indexed versions overlap, so only the reader can tell.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum BitmapEncoding {
    TruthTable,
    Compact,
}

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct InstrumentationProfile {
    pub(crate) version: Option<u64>,
    // Text profiles and profiles without bitmaps impose no encoding.
    pub(crate) bitmap_encoding: Option<BitmapEncoding>,
    pub(crate) has_csir: bool,
    pub(crate) is_ir: bool,
    pub(crate) is_entry_first: bool,
    pub(crate) is_byte_coverage: bool,
    pub(crate) fn_entry_only: bool,
    pub(crate) memory_profiling: bool,
    records: Vec<NamedInstrProfRecord>,
    record_name_lookup: FxHashMap<Arc<str>, usize>,
    record_key_lookup: FxHashMap<(Arc<str>, Option<u64>), usize>,
    pub symtab: Symtab,
}

impl InstrumentationProfile {
    pub fn new(version: Option<u64>, has_csir: bool, is_ir: bool, is_entry_first: bool) -> Self {
        Self {
            version,
            has_csir,
            is_ir,
            is_entry_first,
            ..Default::default()
        }
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let mut record_name_lookup = FxHashMap::default();
        record_name_lookup.reserve(capacity);
        Self {
            records: Vec::with_capacity(capacity),
            record_name_lookup,
            record_key_lookup: FxHashMap::with_capacity_and_hasher(capacity, Default::default()),
            symtab: Symtab::with_capacity(capacity),
            ..Default::default()
        }
    }

    pub(crate) fn reserve_records(&mut self, additional: usize) {
        self.records.reserve(additional);
        self.record_name_lookup.reserve(additional);
        self.record_key_lookup.reserve(additional);
    }

    pub fn version(&self) -> Option<u64> {
        self.version
    }

    pub fn version_unchecked(&self) -> u64 {
        *self.version.as_ref().unwrap()
    }

    pub fn is_ir_level_profile(&self) -> bool {
        self.is_ir
    }

    pub fn has_csir_level_profile(&self) -> bool {
        self.has_csir
    }

    pub fn is_entry_first(&self) -> bool {
        self.is_entry_first
    }

    pub fn has_memory_profile(&self) -> bool {
        self.memory_profiling
    }

    pub fn get_level(&self) -> InstrumentationLevel {
        if self.is_ir_level_profile() {
            InstrumentationLevel::Ir
        } else {
            InstrumentationLevel::FrontEnd
        }
    }

    pub fn records(&self) -> &[NamedInstrProfRecord] {
        &self.records
    }

    /// Appends a record without merging counts and indexes its name hash when supplied.
    pub fn push_record(&mut self, record: NamedInstrProfRecord) {
        if let (Some(name), Some(hash)) = (&record.name, record.name_hash) {
            self.symtab.add_func_name_with_hash(name.clone(), hash);
        }
        self.push_record_without_symtab(record);
    }

    /// The raw reader and profile merges manage their own symbol table entries.
    pub(super) fn push_record_without_symtab(&mut self, record: NamedInstrProfRecord) {
        if let Some(name) = record.name.as_ref() {
            self.record_key_lookup
                .insert((name.clone(), record.hash), self.records.len());
            self.record_name_lookup
                .insert(name.clone(), self.records.len());
        }
        self.records.push(record);
    }

    /// Finds the most recently contributed structural version of a named function.
    /// Coverage mappings merge contributions and select the matching structural hash.
    pub fn find_record_by_name(&self, name: &str) -> Option<&NamedInstrProfRecord> {
        self.record_name_lookup.get(name).map(|x| &self.records[*x])
    }

    /// Finds the record matching both the name hash and structural function hash.
    /// Functions with different structural hashes have distinct counter layouts.
    pub(crate) fn find_record_by_hashes(
        &self,
        name_hash: u64,
        function_hash: u64,
    ) -> Option<&NamedInstrProfRecord> {
        let name = self.symtab.names.get(&name_hash)?;
        self.record_key_lookup
            .get(&(name.clone(), Some(function_hash)))
            .map(|index| &self.records[*index])
    }

    pub fn find_record_by_hash(&self, hash: u64) -> Option<&NamedInstrProfRecord> {
        let name = self.symtab.get(hash)?;
        self.find_record_by_name(name)
    }

    pub fn find_record_by_name_mut(&mut self, name: &str) -> Option<&mut NamedInstrProfRecord> {
        if let Some(index) = self.record_name_lookup.get(name) {
            Some(&mut self.records[*index])
        } else {
            None
        }
    }

    /// Byte coverage switches things around to make `0` equivalent to coverage and !0 uncovered it
    /// seems. This currently is not supported but also not output by any rust tools (to my
    /// knowledge)
    pub fn is_byte_coverage(&self) -> bool {
        self.is_byte_coverage
    }

    pub fn fn_entry_only(&self) -> bool {
        self.fn_entry_only
    }

    fn merge_metadata(&mut self, other: &Self) -> std::io::Result<()> {
        if let (Some(own), Some(incoming)) = (self.bitmap_encoding, other.bitmap_encoding) {
            if own != incoming {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "incompatible MC/DC bitmap encodings (LLVM 18 and LLVM 19+)",
                ));
            }
        }
        self.bitmap_encoding = self.bitmap_encoding.or(other.bitmap_encoding);
        // Text profiles can specify an instrumentation level without a format version.
        self.version = self.version.or(other.version);
        if self.is_empty() {
            self.is_ir |= other.is_ir;
            self.has_csir |= other.has_csir;
            self.is_entry_first |= other.is_entry_first;
            self.is_byte_coverage |= other.is_byte_coverage;
            self.fn_entry_only |= other.fn_entry_only;
            self.memory_profiling |= other.memory_profiling;
        }
        Ok(())
    }

    /// Merge compatible profiles, warning and skipping the incoming profile
    /// if its MC/DC encoding conflicts. Use [`Self::try_merge`] to handle errors.
    pub fn merge(&mut self, other: &Self) {
        if let Err(error) = self.merge_metadata(other) {
            warn!("Skipping profile during merge: {error}");
            return;
        }
        for func in &other.records {
            self.merge_record(func);
            self.merge_target_names(func, &other.symtab);
        }
        self.restore_latest_versions(other);
    }

    // merge_record indexes function names, but indirect calls may also name
    // targets that have no instrumentation record in either profile.
    fn merge_target_names(&mut self, record: &NamedInstrProfRecord, symbols: &Symtab) {
        if let Some(data) = &record.record.data {
            for target in data.indirect_callsites.iter().flatten() {
                if let Some(name) = symbols.names.get(&target.value) {
                    self.symtab
                        .names
                        .entry(target.value)
                        .or_insert_with(|| name.clone());
                }
            }
        }
    }

    fn restore_latest_versions(&mut self, other: &Self) {
        if other.record_name_lookup.len() == other.records.len() {
            return;
        }

        // Records stay in insertion order when a version receives more counts.
        // Resolve the source's latest version by key since our indices can differ.
        for &index in other.record_name_lookup.values() {
            let record = &other.records[index];
            if let Some(name) = &record.name {
                let merged = self.record_key_lookup[&(name.clone(), record.hash)];
                self.record_name_lookup.insert(name.clone(), merged);
            }
        }
    }

    /// Match by name and structural hash. A name hash is only needed for symbol lookup.
    /// Keep unresolved records separate because their counters cannot be matched by name.
    /// The caller must ensure compatible MC/DC encodings for individual records.
    pub fn merge_record(&mut self, record: &NamedInstrProfRecord) {
        if let Some(name) = &record.name {
            if let Some(hash) = record.name_hash {
                self.symtab.add_func_name_with_hash(name.clone(), hash);
            }
            if let Some(index) = self.record_key_lookup.get(&(name.clone(), record.hash)) {
                let existing = &mut self.records[*index];
                existing.name_hash = existing.name_hash.or(record.name_hash);
                existing.record.merge(&record.record);
                self.record_name_lookup.insert(name.clone(), *index);
                return;
            }
        }
        self.push_record_without_symtab(record.clone());
    }

    pub(crate) fn has_duplicate_records(&self) -> bool {
        self.record_key_lookup.len()
            < self
                .records
                .iter()
                .filter(|record| record.name.is_some())
                .count()
    }

    /// Merge records by function name and structural hash, adding counters and
    /// combining observed MC/DC vectors. Text profiles carry no encoding, so
    /// callers must ensure their bitmaps use the same encoding as the other inputs.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::InvalidData`] before changing the profile if
    /// known MC/DC encodings conflict. A counter count or bitmap size mismatch
    /// also returns this error, but metadata and earlier records may already
    /// have been merged.
    pub fn try_merge(&mut self, other: &Self) -> std::io::Result<()> {
        self.merge_metadata(other)?;
        for record in &other.records {
            self.try_merge_record(record)?;
            self.merge_target_names(record, &other.symtab);
        }
        self.restore_latest_versions(other);
        Ok(())
    }

    pub(crate) fn try_merge_record(
        &mut self,
        record: &NamedInstrProfRecord,
    ) -> std::io::Result<()> {
        if let Some(name) = record.name.as_ref() {
            if let Some(index) = self.record_key_lookup.get(&(name.clone(), record.hash)) {
                let existing = &self.records[*index].record;
                if existing.counts.len() != record.record.counts.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("counter count mismatch for function {name}"),
                    ));
                }
                if existing.bitmap_bytes.len() != record.record.bitmap_bytes.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("bitmap size mismatch for function {name}"),
                    ));
                }
            }
        }
        self.merge_record(record);
        Ok(())
    }

    /// Parsing retains individual records for `show`; merging and coverage need
    /// one summed contribution per function identity, including the first file.
    pub(crate) fn normalize(mut self) -> std::io::Result<Self> {
        let records = std::mem::take(&mut self.records);
        self.record_name_lookup.clear();
        self.record_key_lookup.clear();
        self.records.reserve(records.len());
        for record in records {
            if record.name.is_some() {
                self.try_merge_record(&record)?;
            } else {
                self.push_record(record);
            }
        }
        Ok(self)
    }

    /// Gets the instrumentation record for the give function
    pub fn get_record(&self, name: &str) -> Option<&NamedInstrProfRecord> {
        self.records.iter().find(|x| x.name() == Some(name))
    }

    /// Returns true if there are no instrumentation records associated with the profile
    pub fn is_empty(&self) -> bool {
        self.records.is_empty() && self.symtab.is_empty()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct NamedInstrProfRecord {
    pub name: Option<Arc<str>>,
    pub name_hash: Option<u64>,
    pub hash: Option<u64>,
    pub record: InstrProfRecord,
}

impl NamedInstrProfRecord {
    /// LLVM reserves bit 60 of the function hash for context-sensitive records.
    const CS_FLAG_MASK: u64 = 1 << 60;

    pub fn num_value_sites(&self, valuekind: ValueKind) -> usize {
        use ValueKind::*;
        let record_data = self.record.data.as_ref();
        match valuekind {
            IndirectCallTarget => record_data.map(|x| x.indirect_callsites.len()),
            MemOpSize => record_data.map(|x| x.mem_op_sizes.len()),
        }
        .unwrap_or_default()
    }

    pub fn has_cs_flag(&self) -> bool {
        self.hash.unwrap_or_default() & Self::CS_FLAG_MASK != 0
    }

    pub fn set_cs_flag(&mut self) {
        *self.hash.get_or_insert(0) |= Self::CS_FLAG_MASK;
    }

    pub fn counts(&self) -> &[u64] {
        &self.record.counts
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn hash_unchecked(&self) -> u64 {
        self.hash.unwrap_or_default()
    }

    pub fn name_unchecked(&self) -> String {
        self.name().unwrap_or_default().to_string()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct InstrProfRecord {
    pub counts: Vec<u64>,
    /// MC/DC test vectors observed for this function, without section padding.
    pub bitmap_bytes: Vec<u8>,
    pub data: Option<Box<ValueProfDataRecord>>,
}

impl InstrProfRecord {
    /// Adds counters and value observations, saturating counts on overflow.
    /// Bitmaps are ORed together and must use the same encoding. Use
    /// [`InstrumentationProfile::try_merge`] to check the source formats.
    /// Like LLVM, stop before adding counters if their lengths differ, or after
    /// adding them if bitmap sizes differ. A value-site mismatch skips only that kind.
    pub fn merge(&mut self, other: &Self) {
        if self.counts.len() != other.counts.len() {
            warn!("counter count mismatch while merging profile records");
            return;
        }
        for (own, other) in self.counts.iter_mut().zip(other.counts.iter()) {
            let res = own.checked_add(*other);
            *own = match res {
                Some(s) => s,
                None => u64::MAX, // TODO handle the warnings?
            };
        }
        if self.bitmap_bytes.len() != other.bitmap_bytes.len() {
            warn!("bitmap size mismatch while merging profile records");
            return;
        }
        // Each bit records whether a vector ever ran, independent of its frequency.
        for (own, other) in self.bitmap_bytes.iter_mut().zip(&other.bitmap_bytes) {
            *own |= other;
        }
        for kind in [ValueKind::IndirectCallTarget, ValueKind::MemOpSize] {
            let own = self.data.as_mut().map(|data| match kind {
                ValueKind::IndirectCallTarget => &mut data.indirect_callsites,
                ValueKind::MemOpSize => &mut data.mem_op_sizes,
            });
            let other = other.data.as_ref().map(|data| match kind {
                ValueKind::IndirectCallTarget => &data.indirect_callsites,
                ValueKind::MemOpSize => &data.mem_op_sizes,
            });
            let own_len = own.as_ref().map_or(0, |sites| sites.len());
            let other_len = other.map_or(0, |sites| sites.len());
            // Absent value data represents zero sites, not an empty observation list
            // at every site. LLVM skips mismatched kinds after merging counters.
            if own_len != other_len {
                warn!(
                    ?kind,
                    own_len, other_len, "function value site count mismatch"
                );
                continue;
            }
            if let Some((own, other)) = own.zip(other) {
                for (own, other) in own.iter_mut().zip(other) {
                    merge_site_records(own, other);
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ValueProfDataRecord {
    pub indirect_callsites: Vec<InstrProfValueSiteRecord>,
    pub mem_op_sizes: Vec<InstrProfValueSiteRecord>,
}

type InstrProfValueSiteRecord = Vec<InstrProfValueData>;

fn merge_site_records(dst: &mut InstrProfValueSiteRecord, src: &InstrProfValueSiteRecord) {
    dst.extend_from_slice(src);
    dst.sort_unstable();
    dst.dedup_by(|incoming, existing| {
        if incoming.value == existing.value {
            existing.count = existing.count.saturating_add(incoming.count);
            true
        } else {
            false
        }
    });
}

/// Equality, ordering and hashing use only `value` so observations can accumulate counts.
#[derive(Clone, Debug, Default, Eq)]
pub struct InstrProfValueData {
    pub value: u64,
    pub count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValueProfData {
    pub(crate) total_size: u32,
    pub(crate) num_value_kinds: u32,
}

/// TODO This is currently unused but unsure on if it's used in llvm coverage. Every file I've
/// tried has had the number of these set to zero.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValueProfRecord {
    kind: u32,
    num_value_sites: u32,
    site_count: u8,
}

impl PartialOrd for InstrProfValueData {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for InstrProfValueData {
    fn cmp(&self, other: &Self) -> Ordering {
        // Do the reverse here
        self.value.cmp(&other.value)
    }
}

impl PartialEq for InstrProfValueData {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl Hash for InstrProfValueData {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BranchParameters {
    pub id: i16,
    pub false_cond: i16,
    pub true_cond: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DecisionParameters {
    pub bitmap_idx: u32,
    pub num_conditions: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MCDCParams {
    Branch(BranchParameters),
    Decision(DecisionParameters),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Setting the context-sensitive flag changes only bit 60, even on repeated calls.
    #[test]
    fn set_cs_flag_preserves_function_hash() {
        for hash in [Some(0x1234), Some(0), None] {
            let mut record = NamedInstrProfRecord {
                hash,
                ..Default::default()
            };
            let expected = Some(hash.unwrap_or_default() | (1u64 << 60));
            assert!(!record.has_cs_flag());
            record.set_cs_flag();
            assert_eq!(record.hash, expected);
            assert!(record.has_cs_flag());
            record.set_cs_flag();
            assert_eq!(record.hash, expected);
        }
    }

    /// LLVM merges all observations at a site even when runs observe different sets of values.
    #[test]
    fn duplicate_value_sites_preserve_observations_in_first_file() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/profdata/duplicate-value-sites.proftext");
        let profile = crate::merge_profiles(&[fixture]).expect("valid duplicate value sites");
        assert_eq!(profile.records().len(), 1);
        let record = &profile.records()[0];
        assert_eq!(record.counts(), &[7]);
        let data = record
            .record
            .data
            .as_ref()
            .expect("memory size observations");
        assert_eq!(data.mem_op_sizes.len(), 1);
        assert_eq!(
            data.mem_op_sizes[0]
                .iter()
                .map(|entry| (entry.value, entry.count))
                .collect::<Vec<_>>(),
            [(8, 8), (16, 7)]
        );
    }

    /// Changing a count preserves the hash key of both the value and the enclosing record.
    #[test]
    fn value_profile_hash_ignores_observation_count() {
        use std::collections::HashSet;
        use std::hash::BuildHasher;

        let first = InstrProfValueData { value: 1, count: 0 };
        let second = InstrProfValueData { value: 1, count: 1 };
        let mut records = HashSet::new();
        let hasher = records.hasher();
        assert_eq!(first, second);
        assert_eq!(hasher.hash_one(&first), hasher.hash_one(&second));

        let with_observation = |observation| {
            let mut named = record(7, &[1]);
            named.record.data = Some(Box::new(ValueProfDataRecord {
                indirect_callsites: vec![vec![observation]],
                ..Default::default()
            }));
            named
        };
        records.insert(with_observation(first));
        let other = with_observation(second);
        assert!(records.contains(&other));
        assert!(!records.insert(other));
    }

    /// Site observations are keyed by value, independent of input ordering or cardinality.
    #[test]
    fn merge_value_site_observations_across_repeated_contributions() {
        let mut site = vec![
            InstrProfValueData {
                value: 300,
                count: 2,
            },
            InstrProfValueData {
                value: 100,
                count: 3,
            },
        ];
        merge_site_records(
            &mut site,
            &vec![
                InstrProfValueData {
                    value: 100,
                    count: 5,
                },
                InstrProfValueData {
                    value: 200,
                    count: 7,
                },
                InstrProfValueData {
                    value: 300,
                    count: 11,
                },
            ],
        );
        merge_site_records(
            &mut site,
            &vec![
                InstrProfValueData {
                    value: 200,
                    count: 17,
                },
                InstrProfValueData {
                    value: 100,
                    count: 19,
                },
            ],
        );
        assert_eq!(
            site.iter()
                .map(|entry| (entry.value, entry.count))
                .collect::<Vec<_>>(),
            [(100, 27), (200, 24), (300, 13)]
        );
        merge_site_records(&mut site, &vec![]);
        let mut empty = vec![];
        merge_site_records(&mut empty, &site);
        assert_eq!(
            empty
                .iter()
                .map(|entry| (entry.value, entry.count))
                .collect::<Vec<_>>(),
            [(100, 27), (200, 24), (300, 13)]
        );
        merge_site_records(
            &mut site,
            &vec![InstrProfValueData {
                value: 100,
                count: u64::MAX,
            }],
        );
        assert_eq!(site[0].count, u64::MAX);
    }

    /// Like LLVM, mismatched kinds retain destination observations while compatible kinds merge.
    #[test]
    fn merge_value_site_count_mismatch_preserves_other_kinds() {
        let mut base = InstrProfRecord {
            counts: vec![2],
            bitmap_bytes: Vec::new(),
            data: Some(Box::new(ValueProfDataRecord {
                indirect_callsites: vec![vec![InstrProfValueData {
                    value: 100,
                    count: 3,
                }]],
                mem_op_sizes: vec![vec![InstrProfValueData { value: 8, count: 5 }]],
            })),
        };
        let other = InstrProfRecord {
            counts: vec![7],
            bitmap_bytes: Vec::new(),
            data: Some(Box::new(ValueProfDataRecord {
                indirect_callsites: vec![],
                mem_op_sizes: vec![vec![InstrProfValueData {
                    value: 8,
                    count: 11,
                }]],
            })),
        };
        base.merge(&other);
        assert_eq!(base.counts, [9]);
        let data = base.data.as_ref().expect("existing observations retained");
        assert_eq!(data.indirect_callsites[0][0].count, 3);
        assert_eq!(data.mem_op_sizes[0][0].count, 16);

        let mut absent = InstrProfRecord {
            counts: vec![13],
            ..Default::default()
        };
        absent.merge(&base);
        assert_eq!(absent.counts, [22]);
        assert!(absent.data.is_none());
        base.merge(&InstrProfRecord {
            counts: vec![17],
            ..Default::default()
        });
        assert_eq!(base.counts, [26]);
        let data = base
            .data
            .as_ref()
            .expect("mismatched source does not erase observations");
        assert_eq!(data.indirect_callsites[0][0].count, 3);
        assert_eq!(data.mem_op_sizes[0][0].count, 16);
    }

    /// Merges value profile sites by profiled value so repeated targets are combined once.
    #[test]
    fn merge_value_profile_sites_combines_matching_values() {
        let mut base = InstrProfRecord {
            counts: vec![10, 20],
            bitmap_bytes: Vec::new(),
            data: Some(Box::new(ValueProfDataRecord {
                indirect_callsites: vec![vec![
                    InstrProfValueData { value: 1, count: 1 },
                    InstrProfValueData { value: 2, count: 2 },
                ]],
                mem_op_sizes: vec![vec![
                    InstrProfValueData {
                        value: 16,
                        count: 3,
                    },
                    InstrProfValueData {
                        value: 32,
                        count: 4,
                    },
                ]],
            })),
        };
        let other = InstrProfRecord {
            counts: vec![5, 7],
            bitmap_bytes: Vec::new(),
            data: Some(Box::new(ValueProfDataRecord {
                indirect_callsites: vec![vec![
                    InstrProfValueData { value: 2, count: 5 },
                    InstrProfValueData { value: 3, count: 8 },
                ]],
                mem_op_sizes: vec![vec![
                    InstrProfValueData {
                        value: 32,
                        count: 6,
                    },
                    InstrProfValueData {
                        value: 64,
                        count: 9,
                    },
                ]],
            })),
        };

        base.merge(&other);

        let value_data = base
            .data
            .as_ref()
            .expect("merged record should retain value profile data");
        assert_eq!(base.counts, vec![15, 27]);
        assert_eq!(
            value_data.indirect_callsites,
            vec![vec![
                InstrProfValueData { value: 1, count: 1 },
                InstrProfValueData { value: 2, count: 7 },
                InstrProfValueData { value: 3, count: 8 },
            ]]
        );
        assert_eq!(
            value_data.mem_op_sizes,
            vec![vec![
                InstrProfValueData {
                    value: 16,
                    count: 3,
                },
                InstrProfValueData {
                    value: 32,
                    count: 10,
                },
                InstrProfValueData {
                    value: 64,
                    count: 9,
                },
            ]]
        );
    }

    fn record(hash: u64, counts: &[u64]) -> NamedInstrProfRecord {
        NamedInstrProfRecord {
            name: Some(Arc::from("function")),
            name_hash: Some(compute_hash("function")),
            hash: Some(hash),
            record: InstrProfRecord {
                counts: counts.to_vec(),
                ..Default::default()
            },
        }
    }

    /// Name-hash lookup follows the latest version while coverage can select either layout.
    #[test]
    fn pushed_records_are_indexed_by_name_hash() {
        let mut profile = InstrumentationProfile::default();
        let first = record(7, &[2, 0]);
        let second = record(8, &[5]);
        profile.push_record(first.clone());
        profile.push_record(second.clone());

        let hash = compute_hash("function");
        assert_eq!(profile.find_record_by_hash(hash), Some(&second));
        assert_eq!(profile.find_record_by_hashes(hash, 7), Some(&first));
        assert_eq!(profile.find_record_by_hashes(hash, 8), Some(&second));
    }

    /// An unresolved raw record keeps its counters regardless of which profile is merged first.
    #[test]
    fn merging_preserves_unnamed_records_in_either_order() {
        use std::fs;
        use std::io::Write;

        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/profdata/llvm-15");
        let named = dir.join("bar3-1.proftext");
        let mut raw = fs::read(dir.join("basic.profraw")).expect("read raw profile");
        // Split the name in the names section without changing the record's reference.
        assert_eq!(&raw[146..150], b"main");
        raw[147] = 1;
        let unnamed = std::env::temp_dir().join(format!(
            "llvm-profparser-unnamed-{}.profraw",
            std::process::id()
        ));
        fs::File::create_new(&unnamed)
            .expect("create raw profile")
            .write_all(&raw)
            .expect("write raw profile");
        let first = crate::merge_profiles(&[&unnamed, &named]);
        let last = crate::merge_profiles(&[&named, &unnamed]);
        fs::remove_file(unnamed).expect("remove raw profile");

        let mut direct = crate::parse(&named).expect("parse named profile");
        direct.merge(&crate::parse_bytes(&raw).expect("parse unresolved record"));
        for merged in [
            first.expect("unnamed first"),
            last.expect("unnamed last"),
            direct,
        ] {
            assert_eq!(merged.records().len(), 2);
            let bar = merged.find_record_by_name("bar").expect("named record");
            assert_eq!(bar.counts(), &[1, 2, 3]);
            let unresolved = merged
                .records()
                .iter()
                .find(|r| r.name.is_none())
                .expect("unnamed record");
            assert_eq!(unresolved.counts(), &[1]);
        }
    }

    /// The optional name hash indexes a function but does not determine its counter layout.
    #[test]
    fn merging_named_records_with_one_missing_name_hash() {
        let hashed = record(7, &[2]);
        let mut unhashed = record(7, &[3]);
        unhashed.name_hash = None;
        let expected = record(7, &[5]);
        for (first, last) in [(&hashed, &unhashed), (&unhashed, &hashed)] {
            let mut base = InstrumentationProfile::default();
            base.push_record(first.clone());
            let mut other = InstrumentationProfile::default();
            other.push_record(last.clone());
            let mut combined = base.clone();
            combined.push_record(last.clone());
            base.merge(&other);
            for merged in [base, combined.normalize().expect("matching layouts")] {
                assert_eq!(merged.records(), std::slice::from_ref(&expected));
                assert_eq!(
                    merged.find_record_by_hash(compute_hash("function")),
                    Some(&expected)
                );
            }
        }
    }

    /// The most recently updated layout stays current when a profile without name hashes
    /// is merged again, even if that layout was inserted first.
    #[test]
    fn merging_without_name_hashes_preserves_the_latest_version() {
        let mut source = InstrumentationProfile::default();
        for mut contribution in [record(7, &[1]), record(8, &[2, 3]), record(7, &[4])] {
            contribution.name_hash = None;
            source.merge_record(&contribution);
        }
        let mut merged = InstrumentationProfile::default();
        merged.merge(&source);
        assert_eq!(merged.records().len(), 2);
        let latest = merged
            .find_record_by_name("function")
            .expect("merged function");
        assert_eq!(latest.hash, Some(7));
        assert_eq!(latest.counts(), &[5]);
    }

    /// Normalization combines duplicate contributions independent of ordering.
    #[test]
    fn duplicate_records_sum_counters_in_either_order() {
        let records = [record(7, &[2, 0]), record(7, &[0, 3])];
        for reverse in [false, true] {
            let mut profile = InstrumentationProfile::default();
            for index in if reverse { [1, 0] } else { [0, 1] } {
                profile.push_record(records[index].clone());
            }
            let profile = profile.normalize().expect("matching duplicate layouts");
            assert_eq!(profile.records().len(), 1);
            assert_eq!(
                profile
                    .find_record_by_name("function")
                    .expect("merged function")
                    .record
                    .counts,
                [2, 3]
            );
        }
    }

    /// Merging profiles must preserve different versions and merge only matching layouts.
    #[test]
    fn duplicate_records_preserve_structural_versions() {
        let mut profile = InstrumentationProfile::default();
        profile.merge_record(&record(7, &[2, 0]));
        profile.merge_record(&record(8, &[5]));
        let mut other = InstrumentationProfile::default();
        other.merge_record(&record(7, &[0, 3]));
        profile.merge(&other);
        let hash = compute_hash("function");
        assert_eq!(profile.records().len(), 2);
        assert_eq!(
            profile
                .find_record_by_hashes(hash, 7)
                .expect("first layout")
                .record
                .counts,
            [2, 3]
        );
        assert_eq!(
            profile
                .find_record_by_hashes(hash, 8)
                .expect("second layout")
                .record
                .counts,
            [5]
        );
        assert!(profile.find_record_by_hashes(hash, 9).is_none());
        assert_eq!(
            profile
                .find_record_by_name("function")
                .expect("legacy name lookup")
                .hash,
            Some(7)
        );
    }

    /// Revisiting a version makes it the latest contribution without moving its record.
    #[test]
    fn merging_a_profile_preserves_its_latest_version() {
        let mut source = InstrumentationProfile::default();
        source.merge_record(&record(1, &[1]));
        source.merge_record(&record(2, &[1, 1]));
        source.merge_record(&record(1, &[2]));
        let hash = compute_hash("function");
        let latest = record(1, &[3]);
        assert_eq!(source.find_record_by_name("function"), Some(&latest));

        let mut copy = InstrumentationProfile::default();
        copy.merge(&source);
        assert_eq!(copy.find_record_by_name("function"), Some(&latest));
        assert_eq!(copy.find_record_by_hash(hash), Some(&latest));
        assert_eq!(copy, source);

        // The destination can store the versions in a different order.
        let mut existing = InstrumentationProfile::default();
        existing.merge_record(&record(2, &[3, 4]));
        existing
            .try_merge(&source)
            .expect("matching counter layouts");
        assert_eq!(existing.find_record_by_name("function"), Some(&latest));
        assert_eq!(
            existing.find_record_by_hashes(hash, 2),
            Some(&record(2, &[4, 5]))
        );
    }

    /// Clang 18 and 23 instrumented `int either(int a, int b) { return a || b; }`
    /// with -fprofile-instr-generate -fcoverage-mapping -fcoverage-mcdc at -O0.
    /// Each run called either(1, 0) once. Matching llvm-profdata versions report
    /// 0x02 and 0x01 respectively. Combining them invents a false outcome.
    #[test]
    fn merge_requires_compatible_bitmap_encodings() {
        let legacy = "tests/data/profdata/misc/either18.profraw";
        let legacy_indexed = "tests/data/profdata/misc/either18.profdata";
        let compact = "tests/data/profdata/misc/either23.profraw";
        let compact_indexed = "tests/data/profdata/misc/either23.profdata";

        for (raw, indexed, byte) in [(legacy, legacy_indexed, 2), (compact, compact_indexed, 1)] {
            let merged = crate::merge_profiles(&[raw, indexed]).expect("same encoding");
            let either = merged.find_record_by_name("either").expect("merged either");
            assert_eq!(either.counts(), [2, 0, 0]);
            assert_eq!(either.record.bitmap_bytes, [byte]);
        }

        // Indexed v11 and raw v11 have the same version number but different encodings.
        for paths in [[legacy_indexed, compact], [compact_indexed, legacy]] {
            let error = crate::merge_profiles(&paths).expect_err("different bitmap encodings");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("bitmap encoding"));
        }
    }

    /// An intervening text profile can contribute observations but cannot
    /// erase the encoding established by the first binary profile.
    #[test]
    fn text_merge_preserves_known_bitmap_encoding() {
        let mut profile =
            crate::parse("tests/data/profdata/misc/either18.profraw").expect("LLVM 18 profile");
        let text =
            crate::parse_bytes(b"either\n1551\n3\n1\n1\n1\n$1\n0x1\n").expect("text profile");
        profile.try_merge(&text).expect("compatible text input");
        let either = profile.find_record_by_name("either").expect("either");
        assert_eq!(either.record.bitmap_bytes, [3]);

        let compact =
            crate::parse("tests/data/profdata/misc/either23.profraw").expect("LLVM 23 profile");
        let before = profile.clone();
        profile
            .try_merge(&compact)
            .expect_err("incompatible encoding");
        assert_eq!(profile, before);
        profile.merge(&compact);
        assert_eq!(profile, before);
    }

    /// As in llvm-profdata, an in-memory size mismatch preserves the destination
    /// bitmap and adds counters. Checked merges must diagnose the incompatible layout.
    #[test]
    fn incompatible_bitmap_sizes() {
        for bitmap in [vec![], vec![2, 4]] {
            let mut first = record(7, &[5]);
            first.record.bitmap_bytes = vec![1];
            let mut second = record(7, &[6]);
            second.record.bitmap_bytes = bitmap;
            let mut merged = first.record.clone();
            merged.merge(&second.record);
            assert_eq!(merged.counts, [11]);
            assert_eq!(merged.bitmap_bytes, [1]);

            let mut profile = InstrumentationProfile::default();
            profile.push_record(first);
            profile.push_record(second);
            let err = profile.normalize().expect_err("mismatched bitmap sizes");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("bitmap size mismatch"));
        }
    }

    /// LLVM's counter-mismatch fixture is displayable but cannot be merged safely.
    #[test]
    fn duplicate_records_reject_incompatible_counter_layouts() {
        let mut profile = InstrumentationProfile::new(Some(7), false, false, false);
        profile.push_record(record(7, &[1]));
        profile.push_record(record(7, &[2, 3]));
        assert_eq!(
            profile
                .clone()
                .normalize()
                .expect_err("mismatched counters")
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        let error = crate::CoverageMapping::new(&[], &profile, false)
            .expect_err("mapping must reject mismatched counters");
        assert!(error.to_string().contains("counter count mismatch"));
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/profdata/llvm-15/counter-mismatch-1.proftext");
        assert_eq!(
            crate::merge_profiles(&[fixture])
                .expect_err("invalid LLVM merge fixture")
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    /// Empty inputs must not change the instrumentation level or counter layout.
    #[test]
    fn empty_profile_preserves_ir_metadata() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/profdata/llvm-17");
        let empty = dir.join("empty.proftext");
        for file in [
            "basic.profraw",
            "IR_profile.proftext",
            "CSIR_profile.proftext",
            "header-directives-1.proftext",
        ] {
            let path = dir.join(file);
            let input = crate::parse(&path).expect("valid IR fixture");
            let mut direct = InstrumentationProfile::default();
            direct.merge(&input);
            for merged in [
                direct,
                crate::merge_profiles(&[&empty, &path]).expect("empty first"),
                crate::merge_profiles(&[&path, &empty]).expect("empty last"),
            ] {
                assert_eq!(merged.get_level(), InstrumentationLevel::Ir, "{file}");
                assert_eq!(merged.version(), input.version());
                assert_eq!(
                    merged.has_csir_level_profile(),
                    input.has_csir_level_profile()
                );
                assert_eq!(merged.is_entry_first(), input.is_entry_first());
                assert_eq!(merged.records(), input.records());
            }
        }
    }

    /// Text profiles omit the raw format version, which a later raw input supplies.
    #[test]
    fn checked_merge_retains_version_from_later_profile() {
        for version in [7, 8] {
            let mut text = InstrumentationProfile::default();
            text.merge_record(&record(7, &[1]));
            let mut raw = InstrumentationProfile::new(Some(version), false, false, false);
            raw.merge_record(&record(7, &[2]));
            text.try_merge(&raw).expect("matching counter layouts");
            assert_eq!(text.version(), Some(version));
            assert_eq!(text.records()[0].record.counts, [3]);
        }
    }
}
