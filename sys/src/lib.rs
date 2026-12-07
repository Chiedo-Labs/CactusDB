//! Raw FFI declarations for the SuiteSparse:GraphBLAS C API subset used by CactusDB.
//!
//! The declarations are **generated** by bindgen from the pinned `GraphBLAS.h` (commit and header
//! hash in `scripts/fetch-graphblas.sh` and `sys/graphblas-header.sha256`) into `bindings.rs`, for
//! exactly the names listed in `sys/bindings.allowlist`. bindgen is a
//! development tool, not a build dependency: the output is committed, and CI fails if it is out of
//! date (`scripts/regen-graphblas-bindings.sh --check`). Regenerate with
//! `scripts/regen-graphblas-bindings.sh`.
//!
//! What is written by hand here is only what a generator cannot know: the `compact` flag, checks
//! that the generated types have the layout this code relies on, and a comparison of the version of
//! the header the bindings come from with the version of the library that is linked.
//!
//! Things to know about the generated declarations:
//!
//! * C enums are a type alias of their integer type plus constants (`GrB_Info` is `c_int` and
//!   `GrB_SUCCESS` is 0). A function that takes an `int` for an enum value takes a `c_int` here.
//! * The library's built-in objects (`GrB_BOOL`, `GrB_PLUS_TIMES_SEMIRING_INT64`, ...) are
//!   `static mut`, as C declares them (non-`const`): read them by value, after `GrB_init`, inside
//!   `unsafe`; never take a reference.
//! * `GrB_ALL` is the "all indices" marker.
//!
//! Everything here is `unsafe` and internal: use `cactusdb-matrix` instead.
#![allow(clippy::missing_safety_doc)]

use std::ffi::c_int;

// Generated; kept out of rustfmt and clippy because their rules are about hand-written code.
#[rustfmt::skip]
#[allow(clippy::all, clippy::pedantic, clippy::nursery, missing_docs, unused, unsafe_op_in_unsafe_fn, rustdoc::all)]
mod bindings;
pub use bindings::*;

/// `true` when GraphBLAS was built without the FactoryKernels (the `compact` feature). Benchmarks
/// record this so that numbers from such a build are never mistaken for full-kernel numbers.
pub const COMPACT_KERNELS: bool = cfg!(feature = "compact");

// What the code in this workspace assumes about the generated types. A different header or a
// generator misconfiguration that changes any of them fails the build here, not at run time.
const _: () = {
    // indices and counts are 64 bits (`GrB_Index` is `uint64_t`)
    assert!(size_of::<GrB_Index>() == 8);
    // `GrB_Info` is a signed `int`: errors are negative
    assert!(size_of::<GrB_Info>() == size_of::<c_int>());
    assert!(GrB_UNINITIALIZED_OBJECT < 0 && GrB_SUCCESS == 0 && GrB_NO_VALUE > 0);
    // handles are pointers to opaque structs, and the structs are zero-sized here
    assert!(size_of::<GrB_Matrix>() == size_of::<*mut u8>());
    assert!(size_of::<GrB_Vector>() == size_of::<*mut u8>());
    assert!(size_of::<GrB_Type>() == size_of::<*mut u8>());
    assert!(size_of::<GxB_Context>() == size_of::<*mut u8>());
    assert!(size_of::<GB_Matrix_opaque>() == 0);
    // the operator callback is a nullable function pointer
    assert!(size_of::<GxB_unary_function>() == size_of::<*mut u8>());
    // `bool` arguments and values are C's `_Bool`: one byte
    assert!(size_of::<bool>() == 1);
};

/// The version of `GraphBLAS.h` that the bindings were generated from: major, minor, sub.
pub const HEADER_VERSION: (u32, u32, u32) = (
    GxB_IMPLEMENTATION_MAJOR,
    GxB_IMPLEMENTATION_MINOR,
    GxB_IMPLEMENTATION_SUB,
);

/// The version of the GraphBLAS library that is linked: major, minor, sub.
///
/// Call it after `GrB_init`.
///
/// # Errors
/// The `GrB_Info` the library returned.
pub fn library_version() -> Result<(u32, u32, u32), GrB_Info> {
    let mut v = [0i32; 3];
    // SAFETY: `GxB_LIBRARY_VERSION` stores three `int`s through the pointer.
    let info = unsafe { GxB_Global_Option_get(GxB_LIBRARY_VERSION as c_int, v.as_mut_ptr()) };
    if info != GrB_SUCCESS {
        return Err(info);
    }
    let part = |i: i32| u32::try_from(i).map_err(|_| GrB_INVALID_VALUE);
    Ok((part(v[0])?, part(v[1])?, part(v[2])?))
}

/// Checks that the linked library has the same major and minor version as the header the bindings
/// were generated from. The sub (patch) version may differ: a patch release keeps the ABI.
///
/// This matters in `system` mode, where the library comes from the machine and can be older or
/// newer than the pinned source; in `vendored` mode both come from the same commit. Call it after
/// `GrB_init`.
///
/// # Errors
/// A message that says which versions were found.
pub fn verify_library_version() -> Result<(), String> {
    let found = library_version().map_err(|info| {
        format!("could not read the GraphBLAS library version (GrB_Info {info})")
    })?;
    let (hm, hn, hs) = HEADER_VERSION;
    if (found.0, found.1) == (hm, hn) {
        Ok(())
    } else {
        Err(format!(
            "the linked SuiteSparse:GraphBLAS is {}.{}.{}, but the bindings were generated from \
             the header of {hm}.{hn}.{hs}; link the pinned version (scripts/fetch-graphblas.sh) or \
             regenerate the bindings (scripts/regen-graphblas-bindings.sh)",
            found.0, found.1, found.2
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Facts from the GraphBLAS C API specification, written down independently of the generated
    /// file: if the generator ever produced different values, this catches it.
    #[test]
    fn constants_match_the_specification() {
        assert_eq!(GrB_SUCCESS, 0);
        assert_eq!(GrB_NO_VALUE, 1);
        assert_eq!(GrB_NONBLOCKING, 0);
        assert_eq!(GrB_BLOCKING, 1);
        assert_eq!(GrB_COMPLETE, 0);
        assert_eq!(GrB_MATERIALIZE, 1);
        assert_eq!(GxB_NTHREADS, 7086);
    }

    #[test]
    fn the_header_version_is_the_pinned_one() {
        // GraphBLAS 10.x; the exact release is pinned by sys/graphblas-header.sha256
        assert_eq!(HEADER_VERSION.0, 10);
    }
}
