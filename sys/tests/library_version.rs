//! The version of the linked GraphBLAS library against the version of the header the bindings were
//! generated from. Needs the library, so it only exists when `vendored` or `system` is chosen.
#![cfg(any(feature = "vendored", feature = "system"))]

use cactusdb_sys as gb;

#[test]
fn the_linked_library_matches_the_header_the_bindings_come_from() {
    // C takes the mode as an `int`.
    // SAFETY: the only GraphBLAS call in this test process, made once, before any other.
    let info = unsafe { gb::GrB_init(gb::GrB_NONBLOCKING as std::ffi::c_int) };
    assert_eq!(info, gb::GrB_SUCCESS);

    gb::verify_library_version().expect("library and header versions agree");

    // A vendored build compiles the pinned commit, so even the patch version is the header's.
    #[cfg(feature = "vendored")]
    assert_eq!(gb::library_version(), Ok(gb::HEADER_VERSION));
}
