//! Build script for `cactusdb-sys`. See README.md for the modes and environment variables.
//!
//! The JIT of SuiteSparse:GraphBLAS is always disabled: it needs a C compiler at run time, which is
//! unsuitable for a server.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn feature(name: &str) -> bool {
    env::var_os(format!("CARGO_FEATURE_{}", name.to_uppercase())).is_some()
}

fn run(cmd: &mut Command) {
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("failed to run {cmd:?}: {e}"));
    assert!(status.success(), "command failed: {cmd:?}");
}

fn find_lib_dir(prefix: &Path) -> PathBuf {
    for sub in ["lib", "lib64"] {
        let p = prefix.join(sub);
        if p.is_dir() {
            return p;
        }
    }
    panic!("no lib/ or lib64/ directory under {}", prefix.display());
}

fn has_static(dir: &Path) -> bool {
    dir.join("libgraphblas.a").is_file()
}

fn main() {
    for var in [
        "CACTUSDB_GRAPHBLAS_SRC",
        "CACTUSDB_GRAPHBLAS_BUILD_DIR",
        "CACTUSDB_GRAPHBLAS_PREFIX",
        "CACTUSDB_OMP_LIB_DIR",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    println!("cargo:rerun-if-changed=build.rs");

    // docs.rs has no C toolchain or network: document the Rust API only.
    if env::var_os("DOCS_RS").is_some() {
        return;
    }

    let vendored = feature("vendored");
    let system = feature("system");
    if !vendored && !system {
        return;
    }

    let prefix = env::var_os("CACTUSDB_GRAPHBLAS_PREFIX").map(PathBuf::from);
    let mut static_link = false;

    if let (true, Some(prefix)) = (system || vendored, prefix.as_ref()) {
        // A prebuilt installation wins over building from source.
        let dir = find_lib_dir(prefix);
        static_link = has_static(&dir);
        println!("cargo:rustc-link-search=native={}", dir.display());
    } else if vendored {
        let src = env::var_os("CACTUSDB_GRAPHBLAS_SRC").map(PathBuf::from).unwrap_or_else(|| {
            panic!(
                "feature `vendored` needs CACTUSDB_GRAPHBLAS_SRC (run scripts/fetch-graphblas.sh \
                 and point the variable at the checkout)"
            )
        });
        assert!(
            src.join("CMakeLists.txt").is_file(),
            "{} is not a GraphBLAS checkout",
            src.display()
        );
        let build_dir = env::var_os("CACTUSDB_GRAPHBLAS_BUILD_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env::var("OUT_DIR").unwrap()).join("graphblas-build"));
        std::fs::create_dir_all(&build_dir).unwrap();

        let onoff = |b: bool| if b { "ON" } else { "OFF" };
        let mut configure = Command::new("cmake");
        configure
            .arg("-S")
            .arg(&src)
            .arg("-B")
            .arg(&build_dir)
            .arg("-DCMAKE_BUILD_TYPE=Release")
            .arg("-DBUILD_SHARED_LIBS=OFF")
            .arg("-DBUILD_STATIC_LIBS=ON")
            .arg("-DGRAPHBLAS_BUILD_STATIC_LIBS=ON")
            .arg("-DGRAPHBLAS_USE_JIT=OFF")
            .arg(format!("-DGRAPHBLAS_COMPACT={}", onoff(feature("compact"))))
            .arg(format!(
                "-DGRAPHBLAS_USE_OPENMP={}",
                onoff(feature("openmp"))
            ));
        if let Some(cc) = env::var_os("CC") {
            configure.arg(format!("-DCMAKE_C_COMPILER={}", cc.to_string_lossy()));
        }
        run(&mut configure);

        let jobs = env::var("NUM_JOBS").unwrap_or_else(|_| "2".into());
        run(Command::new("cmake")
            .arg("--build")
            .arg(&build_dir)
            .arg("--parallel")
            .arg(jobs));

        static_link = has_static(&build_dir);
        println!("cargo:rustc-link-search=native={}", build_dir.display());
    }

    if static_link || vendored {
        println!("cargo:rustc-link-lib=static=graphblas");
        // The static archive needs its runtime dependencies.
        if feature("openmp") {
            if let Some(dir) = env::var_os("CACTUSDB_OMP_LIB_DIR") {
                println!(
                    "cargo:rustc-link-search=native={}",
                    PathBuf::from(dir).display()
                );
            }
            let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
            println!(
                "cargo:rustc-link-lib={}",
                if target_os == "macos" { "omp" } else { "gomp" }
            );
        }
        println!("cargo:rustc-link-lib=m");
        println!("cargo:rustc-link-lib=pthread");
    } else {
        println!("cargo:rustc-link-lib=graphblas");
    }
}
