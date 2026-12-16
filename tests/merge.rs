#![cfg(feature = "cli")]

use assert_cmd::cargo::cargo_bin;
use llvm_profparser::{compute_hash, parse_bytes};
use std::path::Path;
use std::{fs, process::Command};

/// Weighted input must reach the requested file both alone and with ordinary inputs.
#[test]
fn writes_weighted_profile() {
    let output =
        std::env::temp_dir().join(format!("profparser-merge-{}.proftext", std::process::id()));
    for (mixed, expected) in [(false, [2, 4, 6]), (true, [9, 9, 9])] {
        let mut cmd = Command::new(cargo_bin!("profparser"));
        cmd.args([
            "merge",
            "--weighted-input",
            "2,tests/data/profdata/llvm-17/foo3-1.proftext",
        ]);
        if mixed {
            cmd.args(["-i", "tests/data/profdata/llvm-17/foo3-2.proftext"]);
        }
        fs::File::create_new(&output).expect("reserve unique output path");
        let result = cmd.arg("-o").arg(&output).output().expect("run merge");
        let bytes = fs::read(&output).expect("read merged file");
        fs::remove_file(&output).expect("remove test output");
        assert!(result.status.success(), "{:?}", result);
        let profile = parse_bytes(&bytes).expect("parse merged output");
        assert_eq!(
            profile
                .find_record_by_name("foo")
                .expect("merged function")
                .counts(),
            expected
        );
    }
}

/// A target can be named only in a call site, with no matching function record.
#[test]
fn stdout_preserves_value_sites_and_instrumentation() {
    let result = Command::new(cargo_bin!("profparser"))
        .args([
            "merge",
            "--weighted-input",
            "2,tests/data/profdata/llvm-17/overlap_1_vp.proftext",
            "-o",
            "-",
        ])
        .output()
        .expect("run merge");
    assert!(result.status.success(), "{:?}", result);
    let profile = parse_bytes(&result.stdout).expect("parse stdout");
    assert!(profile.is_ir_level_profile());
    let foo = profile.find_record_by_name("foo").expect("merged function");
    assert_eq!(foo.hash, Some(72057649435042473));
    let sites = foo.record.data.as_ref().expect("value sites");
    for (site, targets) in [
        (
            &sites.indirect_callsites[0],
            [compute_hash("bar1"), compute_hash("bar2")],
        ),
        (&sites.mem_op_sizes[0], [1, 4]),
    ] {
        assert_eq!(site.len(), 2);
        for (value, count) in targets.iter().zip([80000, 120000]) {
            assert!(site
                .iter()
                .any(|item| item.value == *value && item.count == count));
        }
    }
}

/// An unnamed record after a valid function must fail before any text is published.
#[test]
fn unrepresentable_merge_preserves_output() {
    let dir = std::env::temp_dir().join(format!("profparser-output-{}", std::process::id()));
    fs::create_dir(&dir).expect("create test directory");
    let unnamed = dir.join("unnamed.profraw");
    let dest = dir.join("merged.proftext");
    let original = b"original\n3\n1\n99\n";
    fs::write(&dest, original).expect("write existing profile");
    let mut raw = fs::read("tests/data/profdata/llvm-15/basic.profraw").expect("read raw profile");
    // Split the name so the raw record no longer resolves to main.
    assert_eq!(&raw[146..150], b"main");
    raw[147] = 1;
    fs::write(&unnamed, raw).expect("write unnamed profile");

    let merge = |output: &Path| {
        Command::new(cargo_bin!("profparser"))
            .args([
                "merge",
                "-i",
                "tests/data/profdata/llvm-15/bar3-1.proftext",
                "-i",
            ])
            .arg(&unnamed)
            .arg("-o")
            .arg(output)
            .output()
            .expect("run merge")
    };
    let file = merge(&dest);
    let stdout = merge(Path::new("-"));
    let saved = fs::read(&dest).expect("read existing profile");
    fs::remove_dir_all(&dir).expect("remove test directory");

    assert!(!file.status.success());
    assert!(!stdout.status.success());
    assert_eq!(saved, original);
    assert!(stdout.stdout.is_empty());
}

/// Failure to open the destination cannot be reported as a successful merge.
#[test]
fn output_errors_fail_the_command() {
    let status = Command::new(cargo_bin!("profparser"))
        .args([
            "merge",
            "-i",
            "tests/data/profdata/llvm-17/foo3-1.proftext",
            "-o",
            "tests",
        ])
        .output()
        .expect("run merge")
        .status;
    assert!(!status.success());
}
