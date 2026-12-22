use crate::coverage::*;
use std::collections::{btree_map::Entry, BTreeMap};
use std::str::FromStr;
use thiserror::Error;

mod v0;

#[derive(Clone, Debug, Default)]
pub struct CoverageReport {
    pub files: BTreeMap<PathBuf, CoverageResult>,
}

/// One condition in an ordinary or MC/DC branch region.
/// A constant-folded outcome has no counter (`None`). An instrumented
/// outcome that was never taken has a count of `Some(0)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRegion {
    pub loc: SourceLocation,
    /// Compiled name normalized as in [`CoverageResult::hits_by_function`].
    pub function_name: String,
    pub true_count: Option<usize>,
    pub false_count: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct CoverageResult {
    pub hits: BTreeMap<SourceLocation, usize>,
    /// key is a compiled function name with crate-disambiguator hashes
    /// stripped out
    pub hits_by_function: BTreeMap<String, BTreeMap<SourceLocation, usize>>,
    /// Branches retain separate records even when instantiations share a source span.
    pub branches: Vec<BranchRegion>,
}

/// Strips crate-disambiguator hashes from a v0-mangled name and updates
/// backreferences to point to the same paths, types and constants.
/// Turns
/// `_RNvMs6_NtCs7JbMdGCVdSh_4core3numm8abs_diff`
/// into
/// `_RNvMs6_NtC4core3numm8abs_diff`.
///
/// These hashes are different for each compilation run, and when running
/// coverage tests Cargo reuses some previously built object files from prior
/// compilations.
pub fn strip_crate_hashes(name: &str) -> String {
    v0::strip_hashes(name).unwrap_or_else(|| name.to_owned())
}

impl CoverageReport {
    /// Remap each original path once, combining coverage at shared destinations.
    pub fn apply_remapping(&mut self, remapping: &PathRemapping) {
        for (path, result) in std::mem::take(&mut self.files) {
            let dest = match path.strip_prefix(&remapping.source) {
                // Joining an empty suffix would append a directory separator to a file path.
                Ok(suffix) if suffix.as_os_str().is_empty() => remapping.dest.clone(),
                Ok(suffix) => remapping.dest.join(suffix),
                Err(_) => path,
            };
            match self.files.entry(dest) {
                Entry::Vacant(entry) => {
                    entry.insert(result);
                }
                Entry::Occupied(mut entry) => entry.get_mut().merge(result),
            }
        }
    }
}

fn add_hits(hits: &mut BTreeMap<SourceLocation, usize>, loc: SourceLocation, count: usize) {
    let total = hits.entry(loc).or_default();
    *total = total.saturating_add(count);
}

impl CoverageResult {
    pub fn max_hits(&self) -> usize {
        self.hits.values().max().copied().unwrap_or_default()
    }

    pub fn insert(&mut self, function_linkage_name: &str, loc: SourceLocation, count: usize) {
        add_hits(&mut self.hits, loc.clone(), count);
        let function_hits = self
            .hits_by_function
            .entry(strip_crate_hashes(function_linkage_name))
            .or_default();
        add_hits(function_hits, loc, count);
    }

    fn merge(&mut self, other: Self) {
        self.branches.extend(other.branches);
        for (loc, count) in other.hits {
            add_hits(&mut self.hits, loc, count);
        }
        for (name, hits) in other.hits_by_function {
            let function_hits = self.hits_by_function.entry(name).or_default();
            for (loc, count) in hits {
                add_hits(function_hits, loc, count);
            }
        }
    }

    /// Take the largest count among regions starting on this line and the
    /// innermost region continuing from the preceding line.
    pub fn hits_for_line(&self, line: usize) -> Option<usize> {
        let mut wrapped = None;
        let mut starting = None;
        let mut previous_start = None;
        for (loc, &count) in &self.hits {
            if loc.line_start > line {
                break;
            }
            // SourceLocation sorts by start, then end. At a shared start the
            // first region still covering this line is the innermost one.
            let start = (loc.line_start, loc.column_start);
            if loc.line_end < line || previous_start == Some(start) {
                continue;
            }
            previous_start = Some(start);
            if loc.line_start == line {
                starting = starting.max(Some(count));
            } else {
                wrapped = Some(count);
            }
        }
        wrapped.max(starting)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Error)]
pub enum RemappingParseError {
    #[error("Path remapping is empty")]
    EmptyRemapping,
    #[error("Missing source path (remapping should be 'source,dest'")]
    MissingSourcePath,
    #[error("Missing destination path (remapping should be 'source,dest'")]
    MissingDestinationPath,
    #[error("Too many paths, two expected")]
    TooManyPaths,
}

/// Map the paths in the coverage data to local source file paths. This allows
/// you to generate the coverage data on one machine, and then use llvm-cov on a
/// different machine where you have the same files on a different path.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PathRemapping {
    /// Path used on source machine
    source: PathBuf,
    /// Path used in destination machine
    dest: PathBuf,
}

impl FromStr for PathRemapping {
    type Err = RemappingParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (source, dest) = s.split_once(',').unwrap_or((s, ""));
        if dest.contains(',') {
            Err(Self::Err::TooManyPaths)
        } else if source.is_empty() {
            Err(Self::Err::MissingSourcePath)
        } else if dest.is_empty() {
            Err(Self::Err::MissingDestinationPath)
        } else {
            Ok(Self {
                source: source.into(),
                dest: dest.into(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(start: (usize, usize), end: (usize, usize)) -> SourceLocation {
        SourceLocation {
            line_start: start.0,
            column_start: start.1,
            line_end: end.0,
            column_end: end.1,
        }
    }

    /// On a shared `} else {` line either branch may have the larger count.
    #[test]
    fn shared_line_uses_the_larger_branch_count() {
        for (then_hits, else_hits) in [(0, 5), (5, 0), (2, 3)] {
            let mut result = CoverageResult::default();
            result.insert("f", region((1, 1), (3, 2)), then_hits);
            result.insert("f", region((3, 3), (5, 2)), else_hits);

            assert_eq!(result.hits_for_line(2), Some(then_hits));
            assert_eq!(result.hits_for_line(3), Some(then_hits.max(else_hits)));
            assert_eq!(result.hits_for_line(4), Some(else_hits));
        }
    }

    /// The enclosing function's count must not override the branch active at line start.
    #[test]
    fn nested_branch_supplies_the_wrapped_count() {
        let mut result = CoverageResult::default();
        result.insert("f", region((1, 1), (7, 2)), 5);
        result.insert("f", region((2, 10), (4, 4)), 2);
        result.insert("f", region((4, 10), (6, 4)), 3);

        assert_eq!(result.hits_for_line(3), Some(2));
        assert_eq!(result.hits_for_line(4), Some(3));
        assert_eq!(result.hits_for_line(7), Some(5));
        assert_eq!(result.hits_for_line(8), None);
    }

    /// Regions sharing a start position enter the innermost region first.
    #[test]
    fn shorter_region_shadows_parent_with_same_start() {
        let mut result = CoverageResult::default();
        result.insert("f", region((1, 1), (5, 2)), 5);
        result.insert("f", region((1, 1), (3, 2)), 0);

        assert_eq!(result.hits_for_line(1), Some(0));
        assert_eq!(result.hits_for_line(2), Some(0));
        assert_eq!(result.hits_for_line(4), Some(5));
    }

    #[test]
    fn strip_crate_hashes_normalizes_names_from_separate_compilations() {
        // Two real mangled names for `core::num::<impl u32>::abs_diff`,
        // taken from two separate compilations of `core`
        let name1 = "_RNvMs6_NtCslH8vsGE0CQU_4core3numm8abs_diff";
        let name2 = "_RNvMs6_NtCs7JbMdGCVdSh_4core3numm8abs_diff";

        assert_eq!(strip_crate_hashes(name1), strip_crate_hashes(name2));
    }

    /// Two builds of demo::foo::<demo::num::Bar, demo::num::Baz> with different
    /// -Cmetadata values. Only the reference to demo::num moves.
    #[test]
    fn backrefs_follow_their_targets_after_stripping() {
        let a = "_RINvCsgCNy0ZEKvPt_4demo3fooNtNtB2_3num3BarNtBr_3BazEB2_";
        let b = "_RINvCsIE1Peg3Knt_4demo3fooNtNtB2_3num3BarNtBq_3BazEB2_";
        let expected = "_RINvC4demo3fooNtNtB2_3num3BarNtBe_3BazEB2_";
        assert_eq!(strip_crate_hashes(a), expected);
        assert_eq!(strip_crate_hashes(b), expected);

        // A reference to demo::Baz instead of demo::num::Baz must stay distinct.
        let other = "_RINvCsgCNy0ZEKvPt_4demo3fooNtNtB2_3num3BarNtB2_3BazEB2_";
        assert_ne!(strip_crate_hashes(other), expected);
    }

    /// Only the final Bu_ refers to demo::num. Br_ and Cs are part of the function name.
    #[test]
    fn backref_markers_in_identifiers_are_literal() {
        let name = "_RINvCsgCNy0ZEKvPt_4demo6Br_CsvNtNtB2_3num3BarNtBu_3BazEB2_";
        assert_eq!(
            strip_crate_hashes(name),
            "_RINvC4demo6Br_CsvNtNtB2_3num3BarNtBh_3BazEB2_"
        );
    }

    /// Shortening B18_ to BV_ moves the target of the later reference by one more byte.
    #[test]
    fn shorter_backref_shifts_later_targets() {
        let name = "_RINvCs5ioTLfKCQhA_46example_crate_with_a_long_name_to_move_offsets3fooNtNtB2_3num3BarNtB18_3BazNtNtB2_6second4LeftNtB1x_5RightEB2_";
        assert_eq!(
            strip_crate_hashes(name),
            "_RINvC46example_crate_with_a_long_name_to_move_offsets3fooNtNtB2_3num3BarNtBV_3BazNtNtB2_6second4LeftNtB1j_5RightEB2_"
        );
    }

    /// A source on its own has the same missing destination as a trailing comma.
    #[test]
    fn invalid_path_remappings_report_the_missing_or_extra_path() {
        use RemappingParseError::*;

        for (input, error) in [
            ("/old/path", MissingDestinationPath),
            ("/old/path,", MissingDestinationPath),
            (",/new/path", MissingSourcePath),
            ("a,b,c", TooManyPaths),
        ] {
            assert_eq!(input.parse::<PathRemapping>(), Err(error), "{input:?}");
        }
    }

    /// A trailing separator prevents opening a file even though path equality ignores it.
    #[test]
    fn remapping_a_single_file_preserves_the_exact_destination() {
        let mut report = CoverageReport::default();
        report.files.entry("/root/src/lib.rs".into()).or_default();
        let remapping = "/root/src/lib.rs,/home/me/lib.rs"
            .parse()
            .expect("valid path pair");

        report.apply_remapping(&remapping);

        let path = report.files.keys().next().expect("remapped file");
        assert_eq!(path.as_os_str(), "/home/me/lib.rs");
    }

    /// A collision combines both files' coverage regardless of which path sorts first.
    #[test]
    fn remapping_merges_file_and_function_hits() {
        let first = region((1, 1), (1, 10));
        let second = region((2, 1), (2, 10));
        for mapping in ["/a,/b", "/b,/a"] {
            let remapping: PathRemapping = mapping.parse().expect("valid path pair");
            let mut report = CoverageReport::default();
            let source = report
                .files
                .entry(remapping.source.join("lib.rs"))
                .or_default();
            source.insert("f", first.clone(), 5);
            let dest = remapping.dest.join("lib.rs");
            let existing = report.files.entry(dest.clone()).or_default();
            existing.insert("g", second.clone(), 7);
            existing.insert("f", first.clone(), 3);

            report.apply_remapping(&remapping);

            assert_eq!(report.files.len(), 1);
            let result = &report.files[&dest];
            assert_eq!(result.hits[&first], 8);
            assert_eq!(result.hits[&second], 7);
            assert_eq!(result.hits_by_function["f"][&first], 8);
            assert_eq!(result.hits_by_function["g"][&second], 7);
        }
    }

    /// Remapping can put distinct functions at the same branch location.
    #[test]
    fn remapping_preserves_branches_at_shared_spans() {
        let mut report = CoverageReport::default();
        for (path, name, hits) in [("/a/lib.rs", "f", 3), ("/b/lib.rs", "g", 0)] {
            report
                .files
                .entry(path.into())
                .or_default()
                .branches
                .push(BranchRegion {
                    loc: region((1, 3), (1, 9)),
                    function_name: name.into(),
                    true_count: Some(hits),
                    false_count: Some(0),
                });
        }
        report.apply_remapping(&"/a,/b".parse().expect("valid path pair"));

        let branches = &report.files[&PathBuf::from("/b/lib.rs")].branches;
        let mut counts: Vec<_> = branches
            .iter()
            .map(|b| (b.function_name.as_str(), b.true_count))
            .collect();
        counts.sort_unstable();
        assert_eq!(counts, [("f", Some(3)), ("g", Some(0))]);
    }

    /// A destination inside the source directory applies once to each original path.
    #[test]
    fn nested_remapping_moves_each_file_once() {
        let mut report = CoverageReport::default();
        let loc = region((1, 1), (1, 10));
        for (path, count) in [("~/a.rs", 5), ("~/proj/a.rs", 7)] {
            report
                .files
                .entry(path.into())
                .or_default()
                .insert("f", loc.clone(), count);
        }

        report.apply_remapping(&"~,~/proj".parse().expect("valid path pair"));

        assert_eq!(report.files.len(), 2);
        assert_eq!(report.files[&PathBuf::from("~/proj/a.rs")].hits[&loc], 5);
        assert_eq!(
            report.files[&PathBuf::from("~/proj/proj/a.rs")].hits[&loc],
            7
        );
    }

    #[test]
    fn report_remapping() {
        let mut report = CoverageReport::default();

        report
            .files
            .insert(PathBuf::from("/root/src/lib.rs"), CoverageResult::default());
        report.files.insert(
            PathBuf::from("/home/root/src/lib.rs"),
            CoverageResult::default(),
        );

        let remapping = "/root/src,/home/me/src".parse().expect("valid path pair");

        report.apply_remapping(&remapping);

        assert_eq!(report.files.len(), 2);
        assert!(report
            .files
            .contains_key(&PathBuf::from("/home/me/src/lib.rs")));
        assert!(report
            .files
            .contains_key(&PathBuf::from("/home/root/src/lib.rs")));
    }
}
