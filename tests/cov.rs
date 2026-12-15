use assert_cmd::cargo::cargo_bin;
use cargo_metadata::Message;
use llvm_profparser::{parse, CoverageMapping};
use pretty_assertions::assert_eq;
use regex::Regex;

use std::fs::{self};
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
enum Channel {
    Stable,
    Beta,
    Nightly,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
struct CargoVersionInfo {
    major: usize,
    minor: usize,
    channel: Channel,
    year: usize,
    month: usize,
    day: usize,
}

impl CargoVersionInfo {
    fn new() -> io::Result<Self> {
        let version_info = Regex::new(
            r"cargo (\d)\.(\d+)\.\d+([\-betanightly]*)(\.[[:alnum:]]+)? \([[:alnum:]]+ (\d{4})-(\d{2})-(\d{2})\)",
        )
        .unwrap();
        Command::new("cargo")
            .arg("--version")
            .output()
            .map(|x| {
                let s = String::from_utf8_lossy(&x.stdout);
                if let Some(cap) = version_info.captures(&s) {
                    let major = cap[1].parse().unwrap();
                    let minor = cap[2].parse().unwrap();
                    // We expect a string like `cargo 1.50.0-nightly (a0f433460 2020-02-01)
                    // the version number either has `-nightly` `-beta` or empty for stable
                    let channel = match &cap[3] {
                        "-nightly" => Channel::Nightly,
                        "-beta" => Channel::Beta,
                        _ => Channel::Stable,
                    };
                    let year = cap[5].parse().unwrap();
                    let month = cap[6].parse().unwrap();
                    let day = cap[7].parse().unwrap();
                    Some(CargoVersionInfo {
                        major,
                        minor,
                        channel,
                        year,
                        month,
                        day,
                    })
                } else {
                    None
                }
            })?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Cargo version output not parse-able",
                )
            })
    }
}

fn get_project_dir(project: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/")
        .join(project)
}

fn get_printout(output: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(output)
        .lines()
        .map(|x| x.to_string())
        .collect()
}

#[derive(Debug, Clone)]
struct Run {
    profraw: PathBuf,
    binary: PathBuf,
}

fn run_coverage(project: &str) -> io::Result<Option<Run>> {
    let project = get_project_dir(project);
    let cargo_version = CargoVersionInfo::new()?;
    let stable_coverage =
        (cargo_version.major == 1 && cargo_version.minor >= 60) || cargo_version.major > 1;
    let rustflags = match cargo_version.channel {
        Channel::Nightly if !stable_coverage => "-Zinstrument-coverage",
        _ => "-Cinstrument-coverage",
    };

    let mut child = Command::new("cargo")
        .args(&["test", "--no-run", "--message-format", "json"])
        .env("RUSTFLAGS", rustflags)
        .stdout(Stdio::piped())
        .current_dir(&project)
        .spawn()?;

    let reader = io::BufReader::new(child.stdout.take().unwrap());
    let mut binary = None;
    for msg in Message::parse_stream(reader) {
        if let Ok(Message::CompilerArtifact(art)) = msg {
            if let Some(path) = art.executable.as_ref() {
                binary = Some(PathBuf::from(path));
                break;
            }
        }
    }
    if binary.is_none() {
        // Okay this is our CI job with an old stable so can't build it. Just return Ok(None)
        return Ok(None);
    }
    let binary = binary.unwrap();

    Command::new(&binary)
        .current_dir(&project)
        .env("LLVM_PROFILE_FILE", "default.profraw")
        .output()?;

    println!("{}", binary.display());

    let profraw = project.join("default.profraw");
    assert!(profraw.exists());

    Ok(Some(Run { profraw, binary }))
}

fn compare_reports(run: &Run) {
    println!("Comparing run reports for: {:?}", run);
    let profdata = run.profraw.parent().unwrap().join("default.profdata");
    let merge = Command::new("cargo")
        .args(&["profdata", "--", "merge", "-sparse", "-o"])
        .args(&[&profdata, &run.profraw])
        .output()
        .unwrap();

    if !merge.status.success() {
        let out = String::from_utf8_lossy(&merge.stderr);
        panic!("{}", out);
    }

    let llvm_report = Command::new("cargo")
        .args(&[
            "cov",
            "--",
            "show",
            "--show-instantiations=false",
            "--instr-profile",
        ])
        .args(&[&profdata, &run.binary])
        .output()
        .unwrap();

    let profparser_report = Command::new(cargo_bin!("cov"))
        .args(&["show", "--instr-profile"])
        .arg(&run.profraw)
        .arg("--object")
        .arg(&run.binary)
        .output()
        .unwrap();

    let llvm = get_printout(&llvm_report.stdout);
    let profparser = get_printout(&profparser_report.stdout);

    // Internally I use a BTreeMap for the file list so they're always printed in lexicographic
    // ordering. LLVM seems to do the same. But for 1

    if profparser.is_empty() {
        println!("{}", get_printout(&profparser_report.stderr).join("\n"));
    }

    assert!(!llvm.is_empty());
    assert!(!profparser.is_empty());

    for (llvm, me) in llvm.iter().zip(&profparser) {
        assert_eq!(llvm, me);
    }
}

#[test]
fn check_matches() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/");
    let profparser_report = Command::new(cargo_bin!("cov"))
        .current_dir(&dir)
        .args(&[
            "show",
            "--instr-profile",
            "matches/merged.profdata",
            "--object",
            "matches/matches_bin",
        ])
        .output()
        .unwrap();

    let expected_out = fs::read(dir.join("matches/matches.stdout")).unwrap();
    let profparser = get_printout(&profparser_report.stdout);
    let baseline = get_printout(&expected_out);

    for (baseline, me) in baseline.iter().zip(&profparser) {
        assert_eq!(baseline, me);
    }
}

/// Repeated mappings of a function must contribute its profile counts only once.
#[test]
fn duplicate_object_preserves_coverage() {
    let dir = get_project_dir("cov");
    let profile = parse(dir.join("simple_project.profraw")).expect("valid fixture profile");
    let objects = [dir.join("simple_project"), dir.join("simple_project")];
    let report = |objects: &[PathBuf]| {
        CoverageMapping::new(objects, &profile, false)
            .expect("valid fixture mapping")
            .generate_report()
            .expect("fixture report should generate")
    };
    let once = report(&objects[..1]);
    let twice = report(&objects);

    assert!(once.files.values().any(|result| result.max_hits() > 0));
    assert_eq!(twice.files.len(), once.files.len());
    for (path, expected) in once.files {
        let actual = &twice.files[&path];
        assert_eq!(actual.hits, expected.hits, "{}", path.display());
        assert_eq!(
            actual.hits_by_function,
            expected.hits_by_function,
            "{}",
            path.display()
        );
    }
}

/// WebAssembly objects store LLVM coverage data in custom sections. The parser should read those
/// sections through the object crate and map the resulting profile counts back to Rust source
/// lines.
#[test]
#[cfg(feature = "wasm")]
fn check_wasm_bindgen_mapping() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov/wasm-bindgen");
    let instr = parse(dir.join("wasm-tarpaulin-check.profraw")).expect("wasm profraw should parse");
    let object_files = &[dir.join("wasm_tarpaulin_check.wasm")];
    let mapping = CoverageMapping::new(object_files, &instr, false)
        .expect("wasm coverage mapping should construct");
    let report = mapping
        .generate_report()
        .expect("wasm coverage report should generate");

    let (_, result) = report
        .files
        .iter()
        .find(|(path, _)| path.ends_with("wasm-tarpaulin-check/src/lib.rs"))
        .expect("fixture source file should be present in wasm coverage report");

    assert_eq!(result.hits_for_line(1), Some(1));
    assert_eq!(result.hits_for_line(2), Some(1));
    assert_eq!(result.hits_for_line(5), Some(0));
    assert_eq!(result.hits_for_line(6), Some(0));
    assert_eq!(result.hits_for_line(14), Some(1));
}

#[test]
#[ignore]
fn check_stable_vec() {
    // Build the project and generate profraw and instrumented binary
    let run_result = run_coverage("stable_vec").unwrap();
    if let Some(run_result) = run_result {
        compare_reports(&run_result);
    }
}

/// The binary's profile records must match the raw profile it produced.
#[test]
fn check_mapping_consistency() {
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/cov");
    let obj = example.join("simple_project");
    let prof = example.join("simple_project.profraw");

    let instr = parse(prof).expect("valid fixture profile");

    let object_files = &[obj];
    let mapping = CoverageMapping::new(object_files, &instr, false).expect("valid fixture mapping");
    let info = mapping
        .mapping_info_iter()
        .next()
        .expect("fixture object")
        .expect("read mapping");
    let data = info.prof_data.as_ref().expect("profile data section");
    let counts = info.prof_counts.as_ref().expect("profile counters section");
    assert_eq!(data.len(), instr.records().len());
    assert_eq!(
        data.iter().map(|d| d.counters_len as usize).sum::<usize>(),
        counts.len()
    );
    for (entry, record) in data.iter().zip(instr.records()) {
        assert_eq!(Some(entry.name_md5), record.name_hash);
        assert_eq!(Some(entry.structural_hash), record.hash);
        assert_eq!(entry.counters_len as usize, record.counts().len());
        let fun = info
            .cov_fun
            .iter()
            .find(|x| record.hash == Some(x.header.fn_hash))
            .expect("function mapping");
        assert!(info.cov_map.contains_key(&fun.header.filenames_ref));
        let sym_name = instr.symtab.get(fun.header.name_hash);
        assert_eq!(sym_name, record.name());
    }
}
