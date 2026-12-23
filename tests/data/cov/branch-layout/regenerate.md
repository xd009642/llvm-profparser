# Branch counter layouts

Both calls in `sample.rs` evaluate their right operand. Optimisation folds
the equality to true and the inequality to false. Each function keeps its
structural hash but drops a counter. Running the unoptimised mapping against
the optimised profile therefore exercises two incompatible layouts.

Keep only the three mapping and name sections from each executable. Disable
name compression because the Windows build of `llvm-cov` lacks zlib support
for the function names and coverage filenames. The raw profiles come from
LLVM 23. Index their text exports with LLVM 20 so that
`llvm-cov` from Rust 1.90 can also read them.

Run from this directory on x86-64 Linux with the `llvm-tools-preview`
component installed for both toolchains.

```sh
set -eu
nightly=nightly-2026-08-08
host=x86_64-unknown-linux-gnu
tools=$(rustc +"$nightly" --print sysroot)/lib/rustlib/$host/bin
stable=$(rustc +1.90 --print sysroot)/lib/rustlib/$host/bin
work=$(mktemp -d)
for mode in unoptimized optimized; do
    level=0
    if [ "$mode" = optimized ]; then level=3; fi
    rustc +"$nightly" --edition 2024 -C instrument-coverage -Zcoverage-options=branch \
        -C llvm-args=--enable-name-compression=false \
        -C opt-level="$level" --remap-path-prefix="$PWD"=/fixture sample.rs -o "$work/sample"
    LLVM_PROFILE_FILE="$PWD/$mode.profraw" "$work/sample"
    "$tools/llvm-objcopy" --dump-section=__llvm_prf_names="$work/names" \
        --dump-section=__llvm_covfun="$work/fun" --dump-section=__llvm_covmap="$work/map" \
        "$work/sample" "$work/copy"
    "$tools/llvm-objcopy" -I binary -O elf64-x86-64 --strip-all \
        --rename-section=.data=__llvm_prf_names --add-section=__llvm_covfun="$work/fun" \
        --add-section=__llvm_covmap="$work/map" "$work/names" "$mode.o"
    "$tools/llvm-profdata" merge --text "$mode.profraw" -o "$work/text"
    "$stable/llvm-profdata" merge --sparse "$work/text" -o "$mode.profdata"
done
rm -r "$work"
```

The JSON export represents both folded and untaken outcomes as zero.
Check the folded sides against the annotated source after regenerating.

```sh
"$tools/llvm-cov" show optimized.o --instr-profile optimized.profdata \
    --show-branches=count --path-equivalence=/fixture,"$PWD"
```
