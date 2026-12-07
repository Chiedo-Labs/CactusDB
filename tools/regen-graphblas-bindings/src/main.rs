//! Regenerates `sys/src/bindings.rs`, the raw FFI declarations of `cactusdb-sys`, from the pinned
//! `GraphBLAS.h` with bindgen.
//!
//! bindgen is used here as a *generator*: the output is committed, and nothing that builds or runs
//! CactusDB needs bindgen or libclang. Whoever regenerates needs libclang
//! (`apt install libclang-dev`, `brew install llvm`) and the pinned GraphBLAS source
//! (`scripts/fetch-graphblas.sh`). Run it through `scripts/regen-graphblas-bindings.sh`.
//!
//! What it does:
//!
//! 1. Checks that the header's SHA-256 is the one recorded in `sys/graphblas-header.sha256`.
//! 2. Generates declarations for exactly the names in `sys/bindings.allowlist`, and fails if an
//!    allowlisted name is not in the output (bindgen silently skips names it does not find).
//! 3. Writes the result with a provenance header (source commit, header hash, bindgen and libclang
//!    versions, allowlist hash).
//! 4. With `--check`, writes nothing and fails if the committed file differs from what would be
//!    generated (the libclang version line is not compared: it is informative, and CI images move).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use bindgen::{EnumVariation, Formatter, RustEdition, RustTarget};
use sha2::{Digest, Sha256};

/// The Cargo.lock of this tool, to report the bindgen version that produced the output.
const TOOL_LOCK: &str = include_str!("../Cargo.lock");

const LIBCLANG_LINE: &str = "// libclang:";

struct Args {
    header: PathBuf,
    pin: PathBuf,
    allowlist: PathBuf,
    out: PathBuf,
    check: bool,
    update_pin: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut header = None;
    let mut pin = None;
    let mut allowlist = None;
    let mut out = None;
    let mut check = false;
    let mut update_pin = false;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--header" => header = Some(PathBuf::from(value("--header")?)),
            "--pin" => pin = Some(PathBuf::from(value("--pin")?)),
            "--allowlist" => allowlist = Some(PathBuf::from(value("--allowlist")?)),
            "--out" => out = Some(PathBuf::from(value("--out")?)),
            "--check" => check = true,
            "--update-pin" => update_pin = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let need = |v: Option<PathBuf>, n: &str| v.ok_or(format!("{n} is required"));
    Ok(Args {
        header: need(header, "--header")?,
        pin: need(pin, "--pin")?,
        allowlist: need(allowlist, "--allowlist")?,
        out: need(out, "--out")?,
        check,
        update_pin,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// `(hash, commit)` from `sys/graphblas-header.sha256`:
/// `<hash>  GraphBLAS.h  # Include/GraphBLAS.h at commit <commit>`.
fn read_pin(path: &Path) -> Result<(String, String), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let hash = text
        .split_whitespace()
        .next()
        .ok_or("empty pin file")?
        .to_string();
    let commit = text
        .split("at commit")
        .nth(1)
        .map(|c| c.trim().to_string())
        .ok_or("the pin file must say `at commit <sha>`")?;
    Ok((hash, commit))
}

#[derive(Default)]
struct Allow {
    functions: BTreeSet<String>,
    vars: BTreeSet<String>,
    types: BTreeSet<String>,
}

/// Lines `fn NAME`, `var NAME`, `type NAME`; `#` starts a comment.
fn read_allowlist(path: &Path) -> Result<(Allow, String), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut allow = Allow::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (kind, name) = (parts.next(), parts.next());
        let (Some(kind), Some(name), None) = (kind, name, parts.next()) else {
            return Err(format!(
                "{}:{}: expected `<fn|var|type> NAME`",
                path.display(),
                n + 1
            ));
        };
        let set = match kind {
            "fn" => &mut allow.functions,
            "var" => &mut allow.vars,
            "type" => &mut allow.types,
            _ => {
                return Err(format!(
                    "{}:{}: unknown kind `{kind}`",
                    path.display(),
                    n + 1
                ));
            }
        };
        if !set.insert(name.to_string()) {
            return Err(format!(
                "{}:{}: `{name}` is listed twice",
                path.display(),
                n + 1
            ));
        }
    }
    Ok((allow, sha256_hex(text.as_bytes())))
}

/// Numeric `#define`s: GraphBLAS passes the option and field ids (`GxB_NTHREADS`, ...) as `int`
/// parameters, so they are `c_int` constants, not the unsigned type bindgen picks for a positive
/// value. The version numbers of the header are plain unsigned numbers.
#[derive(Debug)]
struct MacroTypes;

impl bindgen::callbacks::ParseCallbacks for MacroTypes {
    fn int_macro(&self, name: &str, _value: i64) -> Option<bindgen::callbacks::IntKind> {
        if name.starts_with("GxB_IMPLEMENTATION_") {
            None
        } else {
            Some(bindgen::callbacks::IntKind::Int)
        }
    }
}

fn bindgen_version() -> String {
    let mut lines = TOOL_LOCK.lines();
    while let Some(l) = lines.next() {
        if l == "name = \"bindgen\""
            && let Some(v) = lines.next()
        {
            return v
                .trim_start_matches("version = ")
                .trim_matches('"')
                .to_string();
        }
    }
    "unknown".to_string()
}

fn generate(args: &Args, allow: &Allow) -> Result<String, String> {
    let include_dir = args
        .header
        .parent()
        .ok_or("the header has no directory")?
        .to_path_buf();
    let mut b = bindgen::Builder::default()
        .header(args.header.to_string_lossy())
        .clang_args(["-x", "c", "-std=c11"])
        .clang_arg(format!("-I{}", include_dir.display()))
        .rust_target(RustTarget::stable(92, 0).map_err(|e| e.to_string())?)
        .rust_edition(RustEdition::Edition2024)
        .formatter(Formatter::Prettyplease)
        .ctypes_prefix("::std::ffi")
        .size_t_is_usize(true)
        // C enums become a type alias of their integer type plus plain constants (`GrB_SUCCESS`),
        // not Rust enums: an out-of-range value from C would be undefined behaviour in a Rust enum.
        .default_enum_style(EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_debug(false)
        .derive_default(false)
        .generate_comments(false)
        .layout_tests(true)
        .disable_header_comment()
        .merge_extern_blocks(true)
        .sort_semantically(true)
        .parse_callbacks(Box::new(MacroTypes));
    for f in &allow.functions {
        b = b.allowlist_function(format!("^{f}$"));
    }
    for v in &allow.vars {
        b = b.allowlist_var(format!("^{v}$"));
    }
    for t in &allow.types {
        b = b.allowlist_type(format!("^{t}$"));
    }
    let bindings = b.generate().map_err(|e| format!("bindgen failed: {e}"))?;
    Ok(bindings.to_string())
}

/// Every allowlisted name must be in the output; bindgen does not complain about one it cannot find.
fn check_complete(body: &str, allow: &Allow) -> Result<(), String> {
    let mut missing = Vec::new();
    for f in &allow.functions {
        if !body.contains(&format!("pub fn {f}(")) {
            missing.push(format!("fn {f}"));
        }
    }
    for v in &allow.vars {
        let known = [
            format!("pub static mut {v}:"),
            format!("pub static {v}:"),
            format!("pub const {v}:"),
        ];
        if !known.iter().any(|k| body.contains(k)) {
            missing.push(format!("var {v}"));
        }
    }
    for t in &allow.types {
        let known = [
            format!("pub type {t} ="),
            format!("pub struct {t} "),
            format!("pub struct {t}{{"),
            format!("pub union {t} "),
        ];
        if !known.iter().any(|k| body.contains(k)) {
            missing.push(format!("type {t}"));
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "these allowlisted names are not in the header or were not generated: {}",
            missing.join(", ")
        ))
    }
}

fn provenance(header_hash: &str, commit: &str, allow_hash: &str, args: &Args) -> String {
    let allowlist = args
        .allowlist
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    format!(
        "// @generated by tools/regen-graphblas-bindings. DO NOT EDIT.\n\
         // Regenerate with scripts/regen-graphblas-bindings.sh; CI fails if this file is out of date.\n\
         //\n\
         // source:    SuiteSparse:GraphBLAS commit {commit}\n\
         // header:    Include/GraphBLAS.h, sha256 {header_hash}\n\
         // allowlist: sys/{allowlist}, sha256 {allow_hash}\n\
         // bindgen:   {bindgen}\n\
         {LIBCLANG_LINE} {clang}\n\
         // options:   enums as constants, ctypes prefix ::std::ffi, Rust 1.92, edition 2024\n\n",
        bindgen = bindgen_version(),
        clang = bindgen::clang_version().full,
    )
}

fn without_libclang_line(s: &str) -> String {
    s.lines()
        .filter(|l| !l.starts_with(LIBCLANG_LINE))
        .collect::<Vec<_>>()
        .join("\n")
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let header_bytes = std::fs::read(&args.header).map_err(|e| {
        format!(
            "{}: {e} (run scripts/fetch-graphblas.sh)",
            args.header.display()
        )
    })?;
    let header_hash = sha256_hex(&header_bytes);
    let (pinned_hash, commit) = read_pin(&args.pin)?;
    if header_hash != pinned_hash {
        if args.update_pin {
            let line =
                format!("{header_hash}  GraphBLAS.h  # Include/GraphBLAS.h at commit {commit}\n");
            std::fs::write(&args.pin, line).map_err(|e| e.to_string())?;
            eprintln!("recorded the new header hash in {}", args.pin.display());
        } else {
            return Err(format!(
                "GraphBLAS.h has sha256 {header_hash}, but {} pins {pinned_hash}. If the pin moved on purpose, \
                 rerun with --update-pin, then review the diff of the generated bindings.",
                args.pin.display()
            ));
        }
    }
    let (allow, allow_hash) = read_allowlist(&args.allowlist)?;
    let body = generate(&args, &allow)?;
    check_complete(&body, &allow)?;
    let text = format!(
        "{}{body}",
        provenance(&header_hash, &commit, &allow_hash, &args)
    );

    if args.check {
        let current = std::fs::read_to_string(&args.out)
            .map_err(|e| format!("{}: {e}", args.out.display()))?;
        if without_libclang_line(&current) != without_libclang_line(&text) {
            return Err(format!(
                "{} is out of date: run scripts/regen-graphblas-bindings.sh and commit the result",
                args.out.display()
            ));
        }
        eprintln!("{} is up to date", args.out.display());
    } else {
        std::fs::write(&args.out, text).map_err(|e| format!("{}: {e}", args.out.display()))?;
        eprintln!("wrote {}", args.out.display());
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
