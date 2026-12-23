use std::path::{Path, PathBuf};
use std::process::Command;

use llvm_profparser::CoverageMapping;

const SAMPLE_SOURCE: &str = r#"
macro_rules! make_thing {
    ($name:ident, $t:ty) => {
        pub fn $name(flag: bool, x: $t) -> $t {
            if flag {
                x.wrapping_add(1)
            } else {
                x.wrapping_sub(1)
            }
        }
    };
}

make_thing!(thing_u8, u8);
make_thing!(thing_u32, u32);

fn main() {
    println!("{}", thing_u8(true, 5));
    println!("{}", thing_u32(false, 5));
}
"#;

const TRUE_BRANCH_LINE: usize = 5;
const FALSE_BRANCH_LINE: usize = 7;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rustc_host_triple() -> String {
    let output = Command::new("rustc")
        .arg("-vV")
        .output()
        .expect("failed to run `rustc -vV`");
    let stdout = String::from_utf8(output.stdout).expect("rustc -vV output is not valid utf-8");
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("couldn't find `host:` line in `rustc -vV` output")
        .to_string()
}

fn rustc_sysroot() -> PathBuf {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .expect("failed to run `rustc --print sysroot`");
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
}

fn llvm_tool(sysroot: &Path, host: &str, name: &str) -> PathBuf {
    let path = sysroot
        .join("lib")
        .join("rustlib")
        .join(host)
        .join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.is_file(),
        "couldn't find `{}` at {:?}; install it with `rustup component add llvm-tools`",
        name,
        path
    );
    path
}

fn run_sample(source: &str, flags: &[&str]) -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = TempDir(std::env::temp_dir().join(format!(
        "llvm-profparser-monomorphized-coverage-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    )));
    let temp_dir = &dir.0;
    std::fs::create_dir_all(temp_dir).unwrap();

    let src = temp_dir.join("sample.rs");
    let bin = temp_dir.join(format!("prog{}", std::env::consts::EXE_SUFFIX));
    let profraw = temp_dir.join("prog.profraw");
    let profdata = temp_dir.join("prog.profdata");

    // drop the newline after `r#"` before writing to a file
    std::fs::write(&src, source.trim_start_matches('\n')).expect("write sample source");

    let host = rustc_host_triple();
    let sysroot = rustc_sysroot();
    let llvm_profdata = llvm_tool(&sysroot, &host, "llvm-profdata");

    let status = Command::new("rustc")
        .args(["--edition", "2024", "-C", "instrument-coverage", "-g", "-o"])
        .arg(&bin)
        .args(flags)
        .arg(&src)
        .status()
        .expect("failed to run rustc");
    assert!(status.success(), "rustc failed to compile the sample");

    let status = Command::new(&bin)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .expect("failed to run the compiled sample");
    assert!(
        status.success(),
        "the compiled sample exited with a failure"
    );

    let status = Command::new(&llvm_profdata)
        .args(["merge", "--sparse", "-o"])
        .arg(&profdata)
        .arg(&profraw)
        .status()
        .expect("failed to run llvm-profdata");
    assert!(
        status.success(),
        "llvm-profdata failed to merge the profile"
    );

    (dir, bin, profraw, profdata)
}

#[test]
fn monomorphized_functions_get_scoped_coverage() {
    let (_dir, bin, _, profdata) = run_sample(SAMPLE_SOURCE, &[]);
    let profile = llvm_profparser::parse(&profdata).expect("failed to parse the merged profdata");
    let objects = vec![bin.clone()];
    let mapping =
        CoverageMapping::new(&objects, &profile, false).expect("failed to read coverage mapping");

    let names: Vec<String> = mapping
        .mapping_info_iter()
        .next()
        .expect("expected coverage mapping info for the compiled object")
        .expect("failed to read coverage mapping info")
        .prof_names
        .into_values()
        .collect();
    let name_u8 = names
        .iter()
        .find(|n| n.contains("thing_u8"))
        .expect("couldn't find thing_u8's linkage name")
        .clone();
    let name_u32 = names
        .iter()
        .find(|n| n.contains("thing_u32"))
        .expect("couldn't find thing_u32's linkage name")
        .clone();
    assert_ne!(
        name_u8, name_u32,
        "thing_u8 and thing_u32 must be distinct compiled functions"
    );

    let report = mapping
        .generate_report()
        .expect("failed to generate coverage report");
    let (_, result) = report
        .files
        .iter()
        .find(|(path, _)| path.file_name().and_then(|f| f.to_str()) == Some("sample.rs"))
        .expect("no coverage entry for sample.rs");

    // Without per-function scoping, `hits` merges regions for both versions
    // of the function based on source location alone.
    //
    // `thing_u8` covers `true` branch while
    // `thing_u32` covers `false` branch
    //
    // But because both functions map to the same source location both branches
    // are assumed as covered
    let merged_hits_on_line = |line: usize| -> usize {
        result
            .hits
            .iter()
            .filter(|(loc, _)| loc.line_start == line)
            .map(|(_, &count)| count)
            .sum()
    };

    assert!(
        merged_hits_on_line(TRUE_BRANCH_LINE) > 0,
        "sanity check: merged view should show the true-branch as hit (via thing_u8)"
    );
    assert!(
        merged_hits_on_line(FALSE_BRANCH_LINE) > 0,
        "sanity check: merged view should show the false-branch as hit (via thing_u32)"
    );

    // when we scope coverage counters per generated function the region
    // counters across variants do not get merged
    let scoped_hits_on_line = |function: &str, line: usize| -> usize {
        let scoped = result
            .hits_by_function
            .get(&llvm_profparser::strip_crate_hashes(function))
            .unwrap_or_else(|| panic!("no scoped coverage recorded for {}", function));
        scoped
            .iter()
            .filter(|(loc, _)| loc.line_start == line)
            .map(|(_, &count)| count)
            .sum()
    };

    // Scoped to thing_u8, only the true-branch (line 5) should show hits.
    assert!(
        scoped_hits_on_line(&name_u8, TRUE_BRANCH_LINE) > 0,
        "thing_u8 should show its own true-branch as covered"
    );
    assert_eq!(
        scoped_hits_on_line(&name_u8, FALSE_BRANCH_LINE),
        0,
        "thing_u8 never executes the false-branch; scoping to it must not borrow \
         thing_u32's hits on that line"
    );

    // Scoped to thing_u32, only the false-branch (line 7) should show hits.
    assert!(
        scoped_hits_on_line(&name_u32, FALSE_BRANCH_LINE) > 0,
        "thing_u32 should show its own false-branch as covered"
    );
    assert_eq!(
        scoped_hits_on_line(&name_u32, TRUE_BRANCH_LINE),
        0,
        "thing_u32 never executes the true-branch; scoping to it must not borrow \
         thing_u8's hits on that line"
    );
}

/// Short-circuit operands share a line, and both instantiations share their spans.
/// Compare the full set of outcomes even when the second operand never runs.
#[test]
#[ignore = "requires nightly rustc with -Zcoverage-options=branch and llvm-tools"]
fn branches_match_llvm_cov_export() {
    let source = r#"
#[inline(never)]
fn check<T: Into<i32>>(a: T, b: i32) -> i32 {
    if a.into() > 0 && b > 2 { 2 } else { 3 }
}

fn main() {
    check(1u8, 3);
    check(1u8, 2);
    check(-1i16, 1);
    check(2u8, 2);
}
"#;
    let (_dir, bin, profraw, profdata) = run_sample(source, &["-Zcoverage-options=branch"]);
    let output = Command::new(llvm_tool(
        &rustc_sysroot(),
        &rustc_host_triple(),
        "llvm-cov",
    ))
    .arg("export")
    .arg(&bin)
    .arg("--instr-profile")
    .arg(&profdata)
    .output()
    .expect("run llvm-cov export");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let export: serde_json::Value = serde_json::from_slice(&output.stdout).expect("llvm-cov JSON");
    let mut expected = Vec::new();
    for function in export["data"][0]["functions"]
        .as_array()
        .expect("functions")
    {
        let name =
            llvm_profparser::strip_crate_hashes(function["name"].as_str().expect("function name"));
        for branch in function["branches"].as_array().expect("branch list") {
            // LLVM exports the source range and both counts before the file IDs and kind.
            let fields: [u64; 6] =
                std::array::from_fn(|i| branch[i].as_u64().expect("branch field"));
            expected.push((name.clone(), fields));
        }
    }
    assert!(!expected.is_empty(), "fixture must contain branch regions");
    expected.sort_unstable();

    let objects = [bin.clone(), bin];
    for path in [profraw, profdata] {
        let profile = llvm_profparser::parse(&path).expect("parse sample profile");
        let report = CoverageMapping::new(&objects, &profile, false)
            .expect("sample mapping")
            .generate_report()
            .expect("sample report");
        let mut actual = Vec::new();
        for (file, result) in report.files {
            for branch in result.branches {
                assert!(file.ends_with("sample.rs"));
                let loc = branch.loc;
                actual.push((
                    branch.function_name,
                    [
                        loc.line_start as u64,
                        loc.column_start as u64,
                        loc.line_end as u64,
                        loc.column_end as u64,
                        branch.true_count.expect("runtime true outcome"),
                        branch.false_count.expect("runtime false outcome"),
                    ],
                ));
            }
        }
        actual.sort_unstable();
        assert_eq!(actual, expected, "{}", path.display());
    }
}
