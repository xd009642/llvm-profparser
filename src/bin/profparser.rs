use anyhow::{ensure, Context, Result};
use clap::Parser;
use llvm_profparser::instrumentation_profile::summary::*;
use llvm_profparser::instrumentation_profile::types::*;
use llvm_profparser::*;
use rustc_hash::FxHashMap;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::{Layer, Registry};

#[derive(Clone, Debug, Eq, PartialEq, Parser)]
pub enum Command {
    Show {
        #[command(flatten)]
        show: ShowCommand,
    },
    Merge {
        #[command(flatten)]
        merge: MergeCommand,
    },
    Overlap {
        #[command(flatten)]
        overlap: OverlapCommand,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Parser)]
pub struct ShowCommand {
    /// Input profraw file to show some information about
    #[structopt(name = "<filename...>", long = "input", short = 'i')]
    input: PathBuf,
    /// Show counter values for shown functions
    #[structopt(long = "counts")]
    show_counts: bool,
    /// Details for every function
    #[structopt(long = "all-functions")]
    all_functions: bool,
    /// Show instr profile data in text dump format
    #[structopt(long = "text")]
    text: bool,
    /// Show detailed profile summary
    #[structopt(long = "show_detailed_summary")]
    show_detailed_summary: bool,
    /// Cutoff percentages (times 10000) for generating detailed summary
    #[structopt(long = "detailed_summary_cutoffs")]
    detailed_summary_cutoffs: Vec<usize>,
    /// Show profile summary of a list of hot functions
    #[structopt(long = "show_hot_fn_list")]
    show_hot_fn_list: bool,
    /// Show context sensitive counts
    #[structopt(long = "showcs")]
    showcs: bool,
    /// Details for matching functions
    #[structopt(long = "function")]
    function: Option<String>,
    /// Output file
    #[structopt(long = "output", short = 'o')]
    output: Option<String>,
    /// Show the list of functions with the largest internal counts
    #[structopt(long = "topn")]
    topn: Option<usize>,
    /// Set the count value cutoff. Functions with the maximum count less than
    /// this value will not be printed out. (Default is 0)
    #[structopt(long = "value_cutoff", default_value = "0")]
    value_cutoff: u64,
    /// Set the count value cutoff. Functions with the maximum count below the
    /// cutoff value
    #[structopt(long = "only_list_below")]
    only_list_below: bool,
    /// Show profile symbol list if it exists in the profile.
    #[structopt(long = "show_profile_sym_list")]
    show_profile_sym_list: bool,
    /// Show the information of each section in the sample profile. The flag is
    /// only usable when the sample profile is in extbinary format
    #[structopt(long = "show_section_info_only")]
    show_section_info_only: bool,
    /// Turn on debug logging
    #[structopt(long)]
    debug: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Parser)]
pub struct MergeCommand {
    /// Input files to merge
    #[structopt(name = "<filename...>", long = "input", short = 'i')]
    input: Vec<PathBuf>,
    /// LLVM text profile output file, or - for stdout
    #[structopt(long = "output", short = 'o')]
    output: PathBuf,
    /// List of weights and filenames in `<weight>,<filename>` format
    #[structopt(long = "weighted-input", value_parser=try_parse_weighted)]
    weighted_input: Vec<(u64, String)>,
    /// Number of merge threads to use (will autodetect by default)
    #[structopt(long = "num-threads", short = 'j')]
    jobs: Option<usize>,
    /// Turn on debug logging
    #[structopt(long)]
    debug: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Parser)]
pub struct OverlapCommand {
    #[structopt(name = "<base profile file>")]
    base_file: PathBuf,
    #[structopt(name = "<test profile file>")]
    test_file: PathBuf,
    #[structopt(long = "output", short = 'o')]
    output: Option<PathBuf>,
    /// For context sensitive counts
    #[structopt(long = "cs")]
    context_sensitive_counts: bool,
    /// Function level overlap information for every function in test profile with max count value
    /// greater than the parameter value
    #[structopt(long = "value-cutoff")]
    value_cutoff: Option<usize>,
    /// Function level overlap information for matching functions
    #[structopt(long = "function")]
    function: Option<String>,
    /// Generate a sparse profile
    #[structopt(long = "sparse")]
    sparse: bool,
    /// Turn on debug logging
    #[structopt(long)]
    debug: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Parser)]
pub struct Opts {
    #[command(subcommand)]
    cmd: Command,
}

impl Opts {
    fn debug(&self) -> bool {
        match &self.cmd {
            &Command::Show { ref show } => show.debug,
            &Command::Merge { ref merge } => merge.debug,
            &Command::Overlap { ref overlap } => overlap.debug,
        }
    }
}

fn try_parse_weighted(input: &str) -> Result<(u64, String), String> {
    if !input.contains(',') {
        Ok((1, input.to_string()))
    } else {
        let parts = input.split(',').collect::<Vec<_>>();
        if parts.len() != 2 {
            Err("Unexpected weighting format, expected $weight,$name or just $name".to_string())
        } else {
            let weight = parts[0]
                .parse()
                .map_err(|e| format!("Invalid weight: {}", e))?;
            if weight < 1 {
                Err("Weight must be positive integer".to_string())
            } else {
                Ok((weight, parts[1].to_string()))
            }
        }
    }
}

fn check_function(name: Option<&str>, pattern: Option<&String>) -> bool {
    match pattern {
        Some(pat) => name.map(|x| x.contains(pat)).unwrap_or(false),
        None => false,
    }
}

#[derive(Clone, Debug, Eq)]
struct HotFn {
    name: String,
    count: u64,
}

impl PartialOrd for HotFn {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HotFn {
    fn cmp(&self, other: &Self) -> Ordering {
        // Do the reverse here
        other.count.cmp(&self.count)
    }
}

impl PartialEq for HotFn {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count
    }
}

impl ShowCommand {
    pub fn run(&self) -> Result<()> {
        let profile = parse(&self.input)?;
        let mut summary = ProfileSummary::new();

        let is_ir_instr = profile.is_ir_level_profile();
        let mut hotties =
            BinaryHeap::<HotFn>::with_capacity(self.topn.unwrap_or_default() as usize);
        let mut shown_funcs = 0;
        let mut below_cutoff_funcs = 0;
        let topn = self.topn.unwrap_or_default();
        for func in profile.records() {
            let Some(name) = func.name() else {
                continue;
            };
            if func.hash.is_none() {
                continue;
            }
            if is_ir_instr && func.has_cs_flag() != self.showcs {
                continue;
            }
            let show = self.all_functions || check_function(Some(name), self.function.as_ref());

            if show && self.text {
                // TODO text format dump
                continue;
            }
            summary.add_record(&func.record);

            let (func_max, func_sum) = func.counts().iter().fold((0, 0u64), |acc, x| {
                (*x.max(&acc.0), acc.1.saturating_add(*x))
            });
            if func_max < self.value_cutoff {
                below_cutoff_funcs += 1;
                if self.only_list_below {
                    println!("  {}: (Max = {} Sum = {})", name, func_max, func_sum);
                    continue;
                }
            } else if self.only_list_below {
                continue;
            }
            if topn > 0 {
                if hotties.len() == topn {
                    let top = hotties.peek().unwrap();
                    if top.count < func_max {
                        hotties.pop();
                        hotties.push(HotFn {
                            name: name.to_string(),
                            count: func_max,
                        });
                    }
                } else {
                    hotties.push(HotFn {
                        name: name.to_string(),
                        count: func_max,
                    });
                }
            }
            if show {
                if shown_funcs == 0 {
                    println!("Counters:");
                }
                shown_funcs += 1;
                println!("  {}:", name);
                println!("    Hash: {:#018x}", func.hash.unwrap());
                println!("    Counters: {}", func.counts().len());
                if !is_ir_instr {
                    let counts = if func.counts().is_empty() {
                        0
                    } else {
                        func.counts()[0]
                    };
                    println!("    Function count: {}", counts);
                }
                if self.show_counts {
                    let start = if is_ir_instr { 0 } else { 1 };
                    let counts = func
                        .counts()
                        .iter()
                        .skip(start)
                        .map(|x| x.to_string())
                        .collect::<Vec<String>>()
                        .join(", ");
                    println!("    Block counts: [{}]", counts);
                }
            }
        }
        if profile.get_level() == InstrumentationLevel::Ir {
            println!(
                "Instrumentation level: {}  entry_first = {}",
                profile.get_level(),
                // NOTE: in llvm 11 this is always false
                profile.is_entry_first() as usize
            );
        } else {
            println!("Instrumentation level: {}", profile.get_level());
        }
        if self.all_functions || self.function.is_some() {
            println!("Functions shown: {}", shown_funcs);
        }
        println!("Total functions: {}", summary.num_functions());
        if self.value_cutoff > 0 {
            println!(
                "Number of functions with maximum count (< {} ): {}",
                self.value_cutoff, below_cutoff_funcs
            );
            println!(
                "Number of functions with maximum count (>= {}): {}",
                self.value_cutoff,
                summary.num_functions() - below_cutoff_funcs
            );
        }
        println!("Maximum function count: {}", summary.max_function_count());
        println!(
            "Maximum internal block count: {}",
            summary.max_internal_block_count()
        );
        if let Some(topn) = self.topn {
            println!(
                "Top {} functions with the largest internal block counts: ",
                topn
            );
            let hotties = hotties.into_sorted_vec();
            for f in hotties.iter() {
                println!("  {}, max count = {}", f.name, f.count);
            }
        }

        if self.show_detailed_summary {
            println!("Total number of blocks: ?");
            println!("Total count: ?");
        }
        Ok(())
    }
}

impl MergeCommand {
    fn merge(&self) -> Result<InstrumentationProfile> {
        ensure!(
            !self.input.is_empty() || !self.weighted_input.is_empty(),
            "No input files selected. See merge --help"
        );
        let mut merged = merge_profiles(&self.input)?;
        if self.weighted_input.is_empty() {
            return Ok(merged);
        }

        // In-memory merge only warns about incompatible layouts. File merges
        // must reject a mismatched layout for the same structural version.
        let mut layouts = FxHashMap::default();
        let mut check_layouts = |profile: &InstrumentationProfile| -> Result<()> {
            for record in profile.records() {
                if let Some(name) = &record.name {
                    let counters = record.counts().len();
                    let bitmap = record.record.bitmap_bytes.len();
                    let previous = layouts
                        .entry((name.clone(), record.hash))
                        .or_insert((counters, bitmap));
                    ensure!(
                        previous.0 == counters,
                        "counter count mismatch for function {name}"
                    );
                    ensure!(
                        previous.1 == bitmap,
                        "bitmap size mismatch for function {name}"
                    );
                }
            }
            Ok(())
        };
        check_layouts(&merged)?;
        for (weight, path) in &self.weighted_input {
            let input = parse(path)?;
            check_layouts(&input)?;
            // Merge once to carry over profile metadata, then add the remaining
            // contributions in one pass regardless of the weight.
            merged.merge(&input);
            if *weight > 1 {
                for record in input.records() {
                    let mut extra = record.clone();
                    scale_counts(&mut extra.record, weight - 1);
                    merged.merge_record(&extra);
                }
            }
        }
        Ok(merged)
    }

    fn run(&self) -> Result<()> {
        let profile = self.merge()?;
        // Validate before truncating a file or emitting a partial profile on stdout.
        validate_text_profile(&profile)?;
        if self.output == Path::new("-") {
            write_text_profile(&profile, io::stdout().lock())
        } else {
            let file = File::create(&self.output)
                .with_context(|| format!("creating {}", self.output.display()))?;
            write_text_profile(&profile, file)
                .with_context(|| format!("writing {}", self.output.display()))
        }
    }
}

fn validate_text_profile(profile: &InstrumentationProfile) -> Result<()> {
    for function in profile.records() {
        function
            .name()
            .context("cannot write an unnamed function")?;
        function.hash.context("missing function hash")?;
        if let Some(data) = &function.record.data {
            for target in data.indirect_callsites.iter().flatten() {
                ensure!(
                    target.value == 0 || profile.symtab.contains(target.value),
                    "unknown indirect call target"
                );
            }
        }
    }
    Ok(())
}

fn write_text_profile(profile: &InstrumentationProfile, output: impl Write) -> Result<()> {
    let mut out = BufWriter::new(output);
    if profile.has_csir_level_profile() {
        writeln!(out, ":csir")?;
    } else if profile.is_ir_level_profile() {
        writeln!(out, ":ir")?;
    }
    if profile.is_entry_first() {
        writeln!(out, ":entry_first")?;
    }
    for function in profile.records() {
        let name = function.name().expect("validated function name");
        let hash = function.hash.expect("validated function hash");
        writeln!(out, "{name}\n{hash}\n{}", function.counts().len())?;
        for count in function.counts() {
            writeln!(out, "{count}")?;
        }
        let bitmap = &function.record.bitmap_bytes;
        if !bitmap.is_empty() {
            writeln!(out, "${}", bitmap.len())?;
            for byte in bitmap {
                writeln!(out, "{byte:#x}")?;
            }
        }
        if let Some(data) = &function.record.data {
            write_value_sites(&mut out, data, &profile.symtab)?;
        }
    }
    out.flush()?;
    Ok(())
}

fn write_value_sites(
    out: &mut impl Write,
    data: &ValueProfDataRecord,
    symbols: &Symtab,
) -> Result<()> {
    let kinds = [
        (ValueKind::IndirectCallTarget, &data.indirect_callsites),
        (ValueKind::MemOpSize, &data.mem_op_sizes),
    ];
    let num_kinds = kinds.iter().filter(|(_, sites)| !sites.is_empty()).count();
    if num_kinds == 0 {
        return Ok(());
    }
    writeln!(out, "{num_kinds}")?;
    for (kind, sites) in kinds {
        if sites.is_empty() {
            continue;
        }
        writeln!(out, "{}\n{}", kind as u32, sites.len())?;
        for site in sites {
            writeln!(out, "{}", site.len())?;
            for &InstrProfValueData { value, count } in site {
                match kind {
                    ValueKind::IndirectCallTarget => {
                        let target = if value == 0 {
                            "** External Symbol **"
                        } else {
                            symbols.get(value).expect("validated indirect call target")
                        };
                        writeln!(out, "{target}:{count}")?;
                    }
                    ValueKind::MemOpSize => writeln!(out, "{value}:{count}")?,
                }
            }
        }
    }
    Ok(())
}

fn scale_counts(record: &mut InstrProfRecord, weight: u64) {
    for count in &mut record.counts {
        *count = count.saturating_mul(weight);
    }
    if let Some(data) = &mut record.data {
        for observation in data
            .indirect_callsites
            .iter_mut()
            .chain(&mut data.mem_op_sizes)
            .flatten()
        {
            observation.count = observation.count.saturating_mul(weight);
        }
    }
}

fn enable_debug_logging() -> anyhow::Result<()> {
    let fmt = tracing_subscriber::fmt::Layer::default().with_writer(io::stderr);
    let subscriber = fmt
        .with_filter(filter_fn(|metadata| {
            metadata.target().contains("llvm_profparser")
        }))
        .with_subscriber(Registry::default());
    tracing::subscriber::set_global_default(subscriber)?;
    Ok(())
}

fn main() -> Result<()> {
    let opts = Opts::parse();
    if opts.debug() {
        let _ = enable_debug_logging();
    }
    match opts.cmd {
        Command::Show { show } => show.run(),
        Command::Merge { merge } => merge.run(),
        _ => {
            panic!("Unsupported command");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge_inputs(inputs: &[&str]) -> Result<InstrumentationProfile> {
        let args = ["profparser", "-o", "-"];
        MergeCommand::try_parse_from(args.iter().chain(inputs).copied())
            .expect("valid merge arguments")
            .merge()
    }

    /// The two foo fixtures contain [1, 2, 3] and [7, 5, 3] for the same function.
    #[test]
    fn merge_applies_each_input_weight() {
        let a = "tests/data/profdata/llvm-17/foo3-1.proftext";
        let b = "tests/data/profdata/llvm-17/foo3-2.proftext";
        let twice_a = format!("2,{a}");
        let thrice_b = format!("3,{b}");
        let max_a = format!("{},{a}", u64::MAX);
        for (inputs, expected) in [
            (vec!["-i", a, "--weighted-input", &thrice_b], [22, 17, 12]),
            (vec!["--weighted-input", &twice_a], [2, 4, 6]),
            (vec!["--weighted-input", &max_a], [u64::MAX; 3]),
            (
                vec!["--weighted-input", &twice_a, "--weighted-input", &thrice_b],
                [23, 19, 15],
            ),
        ] {
            let profile = merge_inputs(&inputs).expect("compatible input profiles");
            let foo = profile.find_record_by_name("foo").expect("merged foo");
            assert_eq!(foo.counts(), expected, "{inputs:?}");
        }
    }

    /// A weighted input must pass the same counter layout check as an ordinary input.
    #[test]
    fn incompatible_weighted_input_is_rejected() {
        let error = merge_inputs(&[
            "-i",
            "tests/data/profdata/llvm-17/counter-mismatch-2.proftext",
            "--weighted-input",
            "2,tests/data/profdata/llvm-17/counter-mismatch-3.proftext",
        ])
        .expect_err("different counter layouts for foo");
        assert!(error.to_string().contains("counter count mismatch"));
    }

    /// A weight scales observation counts and leaves the observed memory sizes intact.
    #[test]
    fn weighted_observations_keep_their_values() {
        let profile = merge_inputs(&[
            "--weighted-input",
            "3,tests/data/profdata/duplicate-value-sites.proftext",
        ])
        .expect("compatible value sites");
        let foo = profile.find_record_by_name("foo").expect("merged foo");
        let data = foo.record.data.as_ref().expect("memory size observations");
        let observations: Vec<_> = data.mem_op_sizes[0]
            .iter()
            .map(|v| (v.value, v.count))
            .collect();
        assert_eq!(observations, [(8, 24), (16, 21)]);
    }

    #[test]
    fn weight_arg_parsing() {
        // Examples taken from LLVM docs
        let foo_10 = "10,foo.profdata";
        let bar_1 = "1,bar.profdata";

        assert_eq!(
            Ok((10, "foo.profdata".to_string())),
            try_parse_weighted(foo_10)
        );
        assert_eq!(
            Ok((1, "bar.profdata".to_string())),
            try_parse_weighted(bar_1)
        );
        assert_eq!(
            Ok((1, "foo.profdata".to_string())),
            try_parse_weighted("foo.profdata")
        );
        assert!(try_parse_weighted("foo.profdata,1").is_err());
        assert!(try_parse_weighted("1,1,foo.profdata").is_err());
    }
}
