//! `scripts/build-graphblas.sh` (used by the container image to build GraphBLAS once into a prefix)
//! must configure GraphBLAS exactly the way `build.rs` does. This test fails when the two drift
//! apart: every CMake flag that `build.rs` passes must also appear in the script.

use std::fs;
use std::path::Path;

fn read(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn names_after(text: &str, opener: &str) -> Vec<String> {
    text.split(opener)
        .skip(1)
        .map(|part| {
            part.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

#[test]
fn the_prebuilt_script_uses_the_same_cmake_flags_as_build_rs() {
    let build_rs = read("build.rs");
    let script = read("../scripts/build-graphblas.sh");
    // the `-DNAME` of every flag build.rs passes (its values may be computed)
    let mut flags = names_after(&build_rs, "\"-D");
    flags.extend(names_after(&build_rs, "format!(\"-D"));
    flags.sort();
    flags.dedup();
    assert!(
        flags.len() >= 6,
        "found only {flags:?}: has build.rs changed shape?"
    );
    for f in &flags {
        assert!(
            script.contains(&format!("-D{f}")),
            "build.rs passes -D{f} but scripts/build-graphblas.sh does not: update the script"
        );
    }
    // and the values that are fixed in build.rs are fixed to the same thing in the script
    for fixed in [
        "-DCMAKE_BUILD_TYPE=Release",
        "-DBUILD_SHARED_LIBS=OFF",
        "-DBUILD_STATIC_LIBS=ON",
        "-DGRAPHBLAS_BUILD_STATIC_LIBS=ON",
        "-DGRAPHBLAS_USE_JIT=OFF",
    ] {
        assert!(
            build_rs.contains(fixed),
            "build.rs no longer passes {fixed}"
        );
        assert!(script.contains(fixed), "the script does not pass {fixed}");
    }
}
