//! Internal sparse-matrix backend abstraction.
//!
//! This is the only crate (besides `cactusdb-sys`) that touches the SuiteSparse:GraphBLAS FFI.
//! The API is *safe*, small, and shaped by what the engine needs:
//!
//! * [`Matrix`] and [`Vector`] with two element kinds ([`Kind::Bool`] for structure and frontiers,
//!   [`Kind::U64`] for relationship cells that hold edge identifiers).
//! * Two semirings ([`Semiring`]): a *gather* semiring that returns the stored cell of the right
//!   operand, and a structure-only reachability semiring.
//! * [`vxm`] (frontier vector times matrix) and [`mxm`] (frontier matrix times matrix).
//!
//! # Thread safety
//!
//! Matrices and vectors are [`Send`] but deliberately **not** [`Sync`]. SuiteSparse:GraphBLAS lets
//! several threads read the same object only when it has no pending work, which this API cannot
//! prove statically for a mutable [`Matrix`]. The snapshot design therefore
//! shares matrices only through [`Frozen`]: a matrix whose pending work has been completed
//! ([`Matrix::freeze`] calls `GrB_wait(GrB_MATERIALIZE)`), which can no longer be mutated and is
//! `Sync`. To change a frozen matrix, copy it ([`Frozen::thaw`]) and freeze the copy: the
//! copy-on-write step of a graph version.
//!
//! # Pending work
//!
//! Writes ([`Matrix::set_u64`] and friends) are queued by GraphBLAS in non-blocking mode. Call
//! [`Matrix::wait`] to complete them. Reads complete pending work on demand but that cost is then
//! hidden inside the read, so the engine calls `wait` at well-defined points.

use std::fmt;
use std::marker::PhantomData;
use std::sync::Once;

use cactusdb_sys as gb;

/// Marker describing which backend this build was compiled against.
pub const BACKEND: &str = "SuiteSparse:GraphBLAS";

/// `true` when the backend was built with generic (compact) kernels: fine for correctness
/// tests, never for published timings.
pub const COMPACT_KERNELS: bool = gb::COMPACT_KERNELS;

/// A GraphBLAS call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    /// The operation that failed.
    pub op: &'static str,
    /// The raw `GrB_Info` status.
    pub info: i32,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GraphBLAS {} failed (GrB_Info {})", self.op, self.info)
    }
}

impl std::error::Error for Error {}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;

fn check(info: gb::GrB_Info, op: &'static str) -> Result<()> {
    if info == gb::GrB_SUCCESS {
        Ok(())
    } else {
        Err(Error { op, info })
    }
}

/// Initializes the library exactly once per process (non-blocking mode).
fn ensure_init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // C declares the mode as an `int` although it is a `GrB_Mode` enum value.
        // SAFETY: `GrB_init` may be called once before any other GraphBLAS call; `Once` makes
        // that true for every path in this crate, since all constructors call `ensure_init`.
        let info = unsafe { gb::GrB_init(gb::GrB_NONBLOCKING as std::ffi::c_int) };
        assert_eq!(info, gb::GrB_SUCCESS, "GrB_init failed with {info}");
        // The bindings come from one version of GraphBLAS.h; a different library (in `system`
        // mode) must not be used silently.
        if let Err(msg) = gb::verify_library_version() {
            panic!("{msg}");
        }
    });
}

/// Element kind of a matrix or vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Boolean: structure only (frontiers, reachability).
    Bool,
    /// Unsigned 64-bit: relationship cells holding edge identifiers.
    U64,
}

impl Kind {
    fn raw(self) -> gb::GrB_Type {
        // SAFETY: reading an immutable global initialized by `GrB_init`; callers have called
        // `ensure_init` (every object constructor does).
        unsafe {
            match self {
                Kind::Bool => gb::GrB_BOOL,
                Kind::U64 => gb::GrB_UINT64,
            }
        }
    }
}

/// The semirings the engine uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Semiring {
    /// `ANY.SECOND` over `u64`: `C(i,j)` is the stored value of the right operand `B(k,j)` for
    /// some `k` with `A(i,k)` present. When every row of `A` has one entry this *gathers* rows of
    /// `B`, which is how a frontier selects relationship cells. Result kind: [`Kind::U64`].
    AnySecond,
    /// `ANY.FIRST` over `u64`: `C(i,j)` is the stored value of the left operand `A(i,k)` for some
    /// `k` with `B(k,j)` present. With a diagonal `Bool` matrix as `B` this *masks* the columns of
    /// `A`: only cells whose column is on the diagonal survive, values unchanged (this is how a label
    /// diagonal matrix filters the destination of an expansion). Result kind: [`Kind::U64`].
    AnyFirst,
    /// `ANY.PAIR` over `bool`: structure-only reachability. Result kind: [`Kind::Bool`].
    AnyPair,
}

impl Semiring {
    fn raw(self) -> gb::GrB_Semiring {
        // SAFETY: immutable globals initialized by `GrB_init`.
        unsafe {
            match self {
                Semiring::AnySecond => gb::GxB_ANY_SECOND_UINT64,
                Semiring::AnyFirst => gb::GxB_ANY_FIRST_UINT64,
                Semiring::AnyPair => gb::GxB_ANY_PAIR_BOOL,
            }
        }
    }

    /// The kind of the result of a product using this semiring.
    pub fn result_kind(self) -> Kind {
        match self {
            Semiring::AnySecond | Semiring::AnyFirst => Kind::U64,
            Semiring::AnyPair => Kind::Bool,
        }
    }
}

/// A sparse matrix.
pub struct Matrix {
    raw: gb::GrB_Matrix,
    kind: Kind,
    // Raw pointers are already !Sync; the marker documents the intent.
    _not_sync: PhantomData<*mut ()>,
}

// SAFETY: a `Matrix` exclusively owns its GraphBLAS object, which has no thread affinity, so
// moving it to another thread is fine. It is not `Sync` (see the crate docs).
unsafe impl Send for Matrix {}

impl fmt::Debug for Matrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Matrix")
            .field("kind", &self.kind)
            .field("nrows", &self.nrows())
            .field("ncols", &self.ncols())
            .finish()
    }
}

impl Matrix {
    /// Creates an empty `nrows x ncols` matrix.
    pub fn new(kind: Kind, nrows: u64, ncols: u64) -> Result<Self> {
        ensure_init();
        let mut raw = std::ptr::null_mut();
        // SAFETY: `raw` is a valid out-pointer; the type handle is a library global.
        let info = unsafe { gb::GrB_Matrix_new(&mut raw, kind.raw(), nrows, ncols) };
        check(info, "Matrix_new")?;
        Ok(Self {
            raw,
            kind,
            _not_sync: PhantomData,
        })
    }

    /// Element kind.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Number of rows.
    pub fn nrows(&self) -> u64 {
        let mut n = 0;
        // SAFETY: valid matrix handle and out-pointer.
        unsafe { gb::GrB_Matrix_nrows(&mut n, self.raw) };
        n
    }

    /// Number of columns.
    pub fn ncols(&self) -> u64 {
        let mut n = 0;
        // SAFETY: valid matrix handle and out-pointer.
        unsafe { gb::GrB_Matrix_ncols(&mut n, self.raw) };
        n
    }

    /// Number of stored entries (completes pending work).
    pub fn nvals(&self) -> u64 {
        let mut n = 0;
        // SAFETY: valid matrix handle and out-pointer.
        unsafe { gb::GrB_Matrix_nvals(&mut n, self.raw) };
        n
    }

    /// Changes the dimensions. Entries outside the new bounds are dropped.
    pub fn resize(&mut self, nrows: u64, ncols: u64) -> Result<()> {
        // SAFETY: valid matrix handle, exclusive access through `&mut self`.
        let info = unsafe { gb::GrB_Matrix_resize(self.raw, nrows, ncols) };
        check(info, "Matrix_resize")
    }

    /// An independent copy of this matrix (`GrB_Matrix_dup`). Completes pending work on the
    /// source first.
    pub fn dup(&self) -> Result<Matrix> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: `self.raw` is a valid handle; `raw` is a valid out-pointer.
        let info = unsafe { gb::GrB_Matrix_dup(&mut raw, self.raw) };
        check(info, "Matrix_dup")?;
        Ok(Self {
            raw,
            kind: self.kind,
            _not_sync: PhantomData,
        })
    }

    /// Removes `A(i,j)` if present (removing an absent entry is not an error).
    pub fn remove(&mut self, i: u64, j: u64) -> Result<()> {
        // SAFETY: valid handle, exclusive access; indices are range-checked by the library.
        let info = unsafe { gb::GrB_Matrix_removeElement(self.raw, i, j) };
        check(info, "Matrix_removeElement")
    }

    /// Completes all pending work and returns a matrix that can be shared between threads.
    pub fn freeze(mut self) -> Result<Frozen> {
        self.wait()?;
        Ok(Frozen(self))
    }

    /// Serializes the matrix into a self-describing blob (compressed by the library). The blob can
    /// be read back with [`Matrix::deserialize`] by the same library version.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let mut size = 0u64;
        // SAFETY: valid handle and out-pointer.
        let info = unsafe { gb::GrB_Matrix_serializeSize(&mut size, self.raw) };
        check(info, "Matrix_serializeSize")?;
        let mut blob = vec![0u8; size as usize];
        // SAFETY: `blob` has `size` bytes, the loose upper bound the library asked for; on return
        // `size` holds the number of bytes actually written.
        let info =
            unsafe { gb::GrB_Matrix_serialize(blob.as_mut_ptr().cast(), &mut size, self.raw) };
        check(info, "Matrix_serialize")?;
        blob.truncate(size as usize);
        Ok(blob)
    }

    /// Rebuilds a matrix of `kind` from a blob made by [`Matrix::serialize`].
    ///
    /// The library performs basic bounds checks only; callers protect blobs with their own
    /// checksum (the snapshot format does).
    pub fn deserialize(kind: Kind, blob: &[u8]) -> Result<Matrix> {
        ensure_init();
        let mut raw = std::ptr::null_mut();
        // SAFETY: `blob` is a valid readable buffer of `blob.len()` bytes; `raw` is an out-pointer.
        let info = unsafe {
            gb::GrB_Matrix_deserialize(
                &mut raw,
                kind.raw(),
                blob.as_ptr().cast(),
                blob.len() as u64,
            )
        };
        check(info, "Matrix_deserialize")?;
        Ok(Self {
            raw,
            kind,
            _not_sync: PhantomData,
        })
    }

    /// Completes all pending work (`GrB_wait(GrB_MATERIALIZE)`).
    pub fn wait(&mut self) -> Result<()> {
        // The wait mode is a `GrB_WaitMode` enum value that C takes as an `int`.
        // SAFETY: valid matrix handle, exclusive access through `&mut self`.
        let info = unsafe { gb::GrB_Matrix_wait(self.raw, gb::GrB_MATERIALIZE as std::ffi::c_int) };
        check(info, "Matrix_wait")
    }

    /// Sets `A(i,j) = x` (replacing any existing entry). The matrix must be of kind `U64`.
    pub fn set_u64(&mut self, i: u64, j: u64, x: u64) -> Result<()> {
        assert_eq!(self.kind, Kind::U64, "set_u64 on a non-u64 matrix");
        // SAFETY: valid matrix handle, exclusive access; indices are range-checked by the library.
        let info = unsafe { gb::GrB_Matrix_setElement_UINT64(self.raw, x, i, j) };
        check(info, "Matrix_setElement")
    }

    /// Sets `A(i,j) = true`. The matrix must be of kind `Bool`.
    pub fn set_bool(&mut self, i: u64, j: u64) -> Result<()> {
        assert_eq!(self.kind, Kind::Bool, "set_bool on a non-bool matrix");
        // SAFETY: valid matrix handle, exclusive access; indices are range-checked by the library.
        let info = unsafe { gb::GrB_Matrix_setElement_BOOL(self.raw, true, i, j) };
        check(info, "Matrix_setElement")
    }

    /// Returns `A(i,j)` if present. The matrix must be of kind `U64`.
    ///
    /// Completes pending work first, so avoid interleaving with many single writes.
    pub fn get_u64(&self, i: u64, j: u64) -> Result<Option<u64>> {
        assert_eq!(self.kind, Kind::U64, "get_u64 on a non-u64 matrix");
        let mut x = 0u64;
        // SAFETY: valid matrix handle and out-pointer.
        let info = unsafe { gb::GrB_Matrix_extractElement_UINT64(&mut x, self.raw, i, j) };
        match info {
            gb::GrB_SUCCESS => Ok(Some(x)),
            gb::GrB_NO_VALUE => Ok(None),
            _ => Err(Error {
                op: "Matrix_extractElement",
                info,
            }),
        }
    }

    /// Builds a `U64` matrix from triples in one call. Duplicate coordinates keep the last value.
    pub fn from_triples_u64(
        nrows: u64,
        ncols: u64,
        rows: &[u64],
        cols: &[u64],
        vals: &[u64],
    ) -> Result<Self> {
        assert!(rows.len() == cols.len() && cols.len() == vals.len());
        let m = Self::new(Kind::U64, nrows, ncols)?;
        if !rows.is_empty() {
            // SAFETY: the three slices have equal length `nvals`; `m` is a valid empty matrix;
            // `GrB_SECOND_UINT64` is a library global.
            let info = unsafe {
                gb::GrB_Matrix_build_UINT64(
                    m.raw,
                    rows.as_ptr(),
                    cols.as_ptr(),
                    vals.as_ptr(),
                    rows.len() as u64,
                    gb::GrB_SECOND_UINT64,
                )
            };
            check(info, "Matrix_build")?;
        }
        Ok(m)
    }

    /// Builds a `Bool` matrix from coordinates. Duplicates collapse.
    pub fn from_pairs_bool(nrows: u64, ncols: u64, pairs: &[(u64, u64)]) -> Result<Self> {
        let m = Self::new(Kind::Bool, nrows, ncols)?;
        if !pairs.is_empty() {
            let rows: Vec<u64> = pairs.iter().map(|p| p.0).collect();
            let cols: Vec<u64> = pairs.iter().map(|p| p.1).collect();
            let vals = vec![true; pairs.len()];
            // SAFETY: the three arrays have equal length; `m` is a valid empty matrix.
            let info = unsafe {
                gb::GrB_Matrix_build_BOOL(
                    m.raw,
                    rows.as_ptr(),
                    cols.as_ptr(),
                    vals.as_ptr(),
                    pairs.len() as u64,
                    gb::GrB_LOR,
                )
            };
            check(info, "Matrix_build")?;
        }
        Ok(m)
    }

    /// A `Bool` diagonal matrix with entries `(i, i)` for each `i` in `ids` (a label matrix).
    pub fn diagonal_bool(n: u64, ids: &[u64]) -> Result<Self> {
        let pairs: Vec<(u64, u64)> = ids.iter().map(|&i| (i, i)).collect();
        Self::from_pairs_bool(n, n, &pairs)
    }

    /// All entries of a `U64` matrix as `(row, col, value)`, sorted by `(row, col)`.
    pub fn triples_u64(&self) -> Result<Vec<(u64, u64, u64)>> {
        assert_eq!(self.kind, Kind::U64, "triples_u64 on a non-u64 matrix");
        let n = self.nvals() as usize;
        let (mut r, mut c, mut v) = (vec![0u64; n], vec![0u64; n], vec![0u64; n]);
        let mut cnt = n as u64;
        // SAFETY: each array has capacity `n >= nvals`, and `cnt` holds that capacity on input.
        let info = unsafe {
            gb::GrB_Matrix_extractTuples_UINT64(
                r.as_mut_ptr(),
                c.as_mut_ptr(),
                v.as_mut_ptr(),
                &mut cnt,
                self.raw,
            )
        };
        check(info, "Matrix_extractTuples")?;
        let mut out: Vec<_> = (0..cnt as usize).map(|k| (r[k], c[k], v[k])).collect();
        out.sort_unstable_by_key(|t| (t.0, t.1));
        Ok(out)
    }

    /// Coordinates of all entries of a `Bool` matrix, sorted.
    pub fn pairs_bool(&self) -> Result<Vec<(u64, u64)>> {
        assert_eq!(self.kind, Kind::Bool, "pairs_bool on a non-bool matrix");
        let n = self.nvals() as usize;
        let (mut r, mut c, mut v) = (vec![0u64; n], vec![0u64; n], vec![false; n]);
        let mut cnt = n as u64;
        // SAFETY: each array has capacity `n >= nvals`, and `cnt` holds that capacity on input.
        let info = unsafe {
            gb::GrB_Matrix_extractTuples_BOOL(
                r.as_mut_ptr(),
                c.as_mut_ptr(),
                v.as_mut_ptr(),
                &mut cnt,
                self.raw,
            )
        };
        check(info, "Matrix_extractTuples")?;
        let mut out: Vec<_> = (0..cnt as usize).map(|k| (r[k], c[k])).collect();
        out.sort_unstable();
        Ok(out)
    }
}

impl Drop for Matrix {
    fn drop(&mut self) {
        // SAFETY: `raw` is a valid handle owned by `self`; freeing it sets it to null.
        unsafe { gb::GrB_Matrix_free(&mut self.raw) };
    }
}

/// A matrix with no pending work, shareable between threads (see the crate docs).
///
/// Created by [`Matrix::freeze`]. It dereferences to [`Matrix`] for reading, but no `&mut Matrix`
/// can be obtained from it, so it stays complete for as long as it exists.
pub struct Frozen(Matrix);

// SAFETY: a `Frozen` wraps a matrix on which `GrB_wait(GrB_MATERIALIZE)` has been called and which
// can never be mutated again (no `&mut` access, no interior mutability). The user guide allows any
// number of threads to use the same *completed* matrix as an input at the same time. Moving it
// between threads is covered by `Matrix: Send`. Publication to other threads must go through a
// synchronizing handoff (an `Arc` behind a lock or atomic), which the engine's version publish
// provides: that matters for builds without OpenMP, where `GrB_wait` does not flush caches.
unsafe impl Sync for Frozen {}

impl fmt::Debug for Frozen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Frozen").field(&self.0).finish()
    }
}

impl std::ops::Deref for Frozen {
    type Target = Matrix;
    fn deref(&self) -> &Matrix {
        &self.0
    }
}

impl Frozen {
    /// A mutable copy (the copy-on-write step).
    pub fn thaw(&self) -> Result<Matrix> {
        self.0.dup()
    }

    /// A frozen copy with new dimensions (entries outside the new bounds are dropped).
    pub fn resized(&self, nrows: u64, ncols: u64) -> Result<Frozen> {
        let mut m = self.0.dup()?;
        m.resize(nrows, ncols)?;
        m.freeze()
    }
}

/// A sparse vector.
pub struct Vector {
    raw: gb::GrB_Vector,
    kind: Kind,
    _not_sync: PhantomData<*mut ()>,
}

// SAFETY: same reasoning as for `Matrix`.
unsafe impl Send for Vector {}

impl fmt::Debug for Vector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vector")
            .field("kind", &self.kind)
            .field("size", &self.size())
            .finish()
    }
}

impl Vector {
    /// Creates an empty vector of length `n`.
    pub fn new(kind: Kind, n: u64) -> Result<Self> {
        ensure_init();
        let mut raw = std::ptr::null_mut();
        // SAFETY: valid out-pointer; the type handle is a library global.
        let info = unsafe { gb::GrB_Vector_new(&mut raw, kind.raw(), n) };
        check(info, "Vector_new")?;
        Ok(Self {
            raw,
            kind,
            _not_sync: PhantomData,
        })
    }

    /// Element kind.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Length of the vector.
    pub fn size(&self) -> u64 {
        let mut n = 0;
        // SAFETY: valid handle and out-pointer.
        unsafe { gb::GrB_Vector_size(&mut n, self.raw) };
        n
    }

    /// Number of stored entries.
    pub fn nvals(&self) -> u64 {
        let mut n = 0;
        // SAFETY: valid handle and out-pointer.
        unsafe { gb::GrB_Vector_nvals(&mut n, self.raw) };
        n
    }

    /// Sets `v(i) = true` (kind `Bool`).
    pub fn set_bool(&mut self, i: u64) -> Result<()> {
        assert_eq!(self.kind, Kind::Bool, "set_bool on a non-bool vector");
        // SAFETY: valid handle, exclusive access; the index is range-checked by the library.
        let info = unsafe { gb::GrB_Vector_setElement_BOOL(self.raw, true, i) };
        check(info, "Vector_setElement")
    }

    /// Sets `v(i) = x` (kind `U64`).
    pub fn set_u64(&mut self, i: u64, x: u64) -> Result<()> {
        assert_eq!(self.kind, Kind::U64, "set_u64 on a non-u64 vector");
        // SAFETY: valid handle, exclusive access; the index is range-checked by the library.
        let info = unsafe { gb::GrB_Vector_setElement_UINT64(self.raw, x, i) };
        check(info, "Vector_setElement")
    }

    /// Entries of a `U64` vector as `(index, value)`, sorted by index.
    pub fn entries_u64(&self) -> Result<Vec<(u64, u64)>> {
        assert_eq!(self.kind, Kind::U64, "entries_u64 on a non-u64 vector");
        let n = self.nvals() as usize;
        let (mut i, mut v) = (vec![0u64; n], vec![0u64; n]);
        let mut cnt = n as u64;
        // SAFETY: arrays have capacity `n >= nvals`; `cnt` holds that capacity on input.
        let info = unsafe {
            gb::GrB_Vector_extractTuples_UINT64(i.as_mut_ptr(), v.as_mut_ptr(), &mut cnt, self.raw)
        };
        check(info, "Vector_extractTuples")?;
        let mut out: Vec<_> = (0..cnt as usize).map(|k| (i[k], v[k])).collect();
        out.sort_unstable();
        Ok(out)
    }

    /// Indices of the entries of a `Bool` vector, sorted.
    pub fn indices_bool(&self) -> Result<Vec<u64>> {
        assert_eq!(self.kind, Kind::Bool, "indices_bool on a non-bool vector");
        let n = self.nvals() as usize;
        let (mut i, mut v) = (vec![0u64; n], vec![false; n]);
        let mut cnt = n as u64;
        // SAFETY: arrays have capacity `n >= nvals`; `cnt` holds that capacity on input.
        let info = unsafe {
            gb::GrB_Vector_extractTuples_BOOL(i.as_mut_ptr(), v.as_mut_ptr(), &mut cnt, self.raw)
        };
        check(info, "Vector_extractTuples")?;
        i.truncate(cnt as usize);
        i.sort_unstable();
        Ok(i)
    }
}

impl Drop for Vector {
    fn drop(&mut self) {
        // SAFETY: `raw` is a valid handle owned by `self`.
        unsafe { gb::GrB_Vector_free(&mut self.raw) };
    }
}

/// Matrix-matrix product `C = A (+).(x) B` over `semiring`.
///
/// Returns a new `A.nrows() x B.ncols()` matrix of the semiring's result kind. Inputs are not
/// modified (beyond completing their pending work).
pub fn mxm(a: &Matrix, b: &Matrix, semiring: Semiring) -> Result<Matrix> {
    assert_eq!(a.ncols(), b.nrows(), "mxm dimension mismatch");
    let c = Matrix::new(semiring.result_kind(), a.nrows(), b.ncols())?;
    // SAFETY: all handles are valid and distinct; no mask, accumulator, or descriptor.
    let info = unsafe {
        gb::GrB_mxm(
            c.raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            semiring.raw(),
            a.raw,
            b.raw,
            std::ptr::null_mut(),
        )
    };
    check(info, "mxm")?;
    Ok(c)
}

/// Vector-matrix product `w = u (+).(x) A` over `semiring` (a one-source frontier step).
pub fn vxm(u: &Vector, a: &Matrix, semiring: Semiring) -> Result<Vector> {
    assert_eq!(u.size(), a.nrows(), "vxm dimension mismatch");
    let w = Vector::new(semiring.result_kind(), a.ncols())?;
    // SAFETY: all handles are valid and distinct; no mask, accumulator, or descriptor.
    let info = unsafe {
        gb::GrB_vxm(
            w.raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            semiring.raw(),
            u.raw,
            a.raw,
            std::ptr::null_mut(),
        )
    };
    check(info, "vxm")?;
    Ok(w)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic edge list with duplicates and self loops.
    fn edges(n: u64, m: usize, seed: u64) -> Vec<(u64, u64)> {
        let mut x = seed.max(1);
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        (0..m).map(|_| (next() % n, next() % n)).collect()
    }

    fn u64_matrix(n: u64, e: &[(u64, u64)]) -> Matrix {
        let r: Vec<u64> = e.iter().map(|p| p.0).collect();
        let c: Vec<u64> = e.iter().map(|p| p.1).collect();
        let v: Vec<u64> = (0..e.len() as u64).collect();
        Matrix::from_triples_u64(n, n, &r, &c, &v).unwrap()
    }

    #[test]
    fn set_get_resize() {
        let mut m = Matrix::new(Kind::U64, 4, 4).unwrap();
        m.set_u64(1, 2, 42).unwrap();
        m.set_u64(1, 2, 43).unwrap(); // replaces
        m.wait().unwrap();
        assert_eq!(m.get_u64(1, 2).unwrap(), Some(43));
        assert_eq!(m.get_u64(2, 1).unwrap(), None);
        assert_eq!(m.nvals(), 1);
        m.resize(10, 10).unwrap();
        m.set_u64(9, 9, 7).unwrap();
        assert_eq!(m.get_u64(9, 9).unwrap(), Some(7));
        assert_eq!((m.nrows(), m.ncols()), (10, 10));
    }

    #[test]
    fn mxm_gathers_rows_of_the_right_operand() {
        let n = 50;
        let e = edges(n, 300, 7);
        let a = u64_matrix(n, &e);
        let cells: std::collections::HashMap<(u64, u64), u64> = a
            .triples_u64()
            .unwrap()
            .into_iter()
            .map(|(i, j, v)| ((i, j), v))
            .collect();
        // Frontier: row k selects source node s_k.
        let sources = [3u64, 7, 7, 11, 49];
        let pairs: Vec<(u64, u64)> = sources
            .iter()
            .enumerate()
            .map(|(k, &s)| (k as u64, s))
            .collect();
        let f = Matrix::from_pairs_bool(sources.len() as u64, n, &pairs).unwrap();
        let r = mxm(&f, &a, Semiring::AnySecond).unwrap();
        let got = r.triples_u64().unwrap();
        let mut want: Vec<(u64, u64, u64)> = Vec::new();
        for (k, &s) in sources.iter().enumerate() {
            for j in 0..n {
                if let Some(&v) = cells.get(&(s, j)) {
                    want.push((k as u64, j, v));
                }
            }
        }
        assert_eq!(got, want);
    }

    #[test]
    fn diagonal_mask_keeps_only_listed_columns_and_values() {
        let n = 30;
        let a = u64_matrix(n, &edges(n, 200, 5));
        let keep = [2u64, 3, 5, 8, 13, 21];
        let d = Matrix::diagonal_bool(n, &keep).unwrap();
        let masked = mxm(&a, &d, Semiring::AnyFirst).unwrap();
        let want: Vec<(u64, u64, u64)> = a
            .triples_u64()
            .unwrap()
            .into_iter()
            .filter(|t| keep.contains(&t.1))
            .collect();
        assert_eq!(masked.triples_u64().unwrap(), want);
    }

    #[test]
    fn vxm_matches_one_row_of_mxm() {
        let n = 40;
        let a = u64_matrix(n, &edges(n, 200, 11));
        let mut u = Vector::new(Kind::Bool, n).unwrap();
        u.set_bool(5).unwrap();
        let w = vxm(&u, &a, Semiring::AnySecond).unwrap();
        let f = Matrix::from_pairs_bool(1, n, &[(0, 5)]).unwrap();
        let r = mxm(&f, &a, Semiring::AnySecond).unwrap();
        let from_mxm: Vec<(u64, u64)> = r
            .triples_u64()
            .unwrap()
            .into_iter()
            .map(|(_, j, v)| (j, v))
            .collect();
        assert_eq!(w.entries_u64().unwrap(), from_mxm);
    }

    #[test]
    fn two_hop_reachability_matches_plain_rust() {
        let n = 64u64;
        let e = edges(n, 400, 99);
        let adj = Matrix::from_pairs_bool(n, n, &e).unwrap();
        let sources: Vec<u64> = (0..8).collect();
        let pairs: Vec<(u64, u64)> = sources
            .iter()
            .enumerate()
            .map(|(k, &s)| (k as u64, s))
            .collect();
        let mut f = Matrix::from_pairs_bool(8, n, &pairs).unwrap();
        for _ in 0..2 {
            f = mxm(&f, &adj, Semiring::AnyPair).unwrap();
        }
        let got = f.pairs_bool().unwrap();

        let mut out: Vec<Vec<u64>> = vec![Vec::new(); n as usize];
        for &(s, d) in &e {
            out[s as usize].push(d);
        }
        let mut want = Vec::new();
        for (k, &s) in sources.iter().enumerate() {
            let mut set = std::collections::BTreeSet::new();
            for &m in &out[s as usize] {
                set.extend(out[m as usize].iter().copied());
            }
            want.extend(set.into_iter().map(|d| (k as u64, d)));
        }
        assert_eq!(got, want);
    }

    #[test]
    fn dup_is_independent_and_remove_is_idempotent() {
        let mut a = Matrix::new(Kind::U64, 8, 8).unwrap();
        a.set_u64(1, 2, 10).unwrap();
        a.set_u64(3, 4, 20).unwrap();
        let mut b = a.dup().unwrap();
        b.remove(1, 2).unwrap();
        b.remove(5, 5).unwrap(); // absent: not an error
        b.set_u64(6, 7, 30).unwrap();
        assert_eq!(a.triples_u64().unwrap(), vec![(1, 2, 10), (3, 4, 20)]);
        assert_eq!(b.triples_u64().unwrap(), vec![(3, 4, 20), (6, 7, 30)]);
    }

    #[test]
    fn serialize_round_trips() {
        let n = 200;
        let a = u64_matrix(n, &edges(n, 900, 3));
        let blob = a.serialize().unwrap();
        let b = Matrix::deserialize(Kind::U64, &blob).unwrap();
        assert_eq!((b.nrows(), b.ncols()), (n, n));
        assert_eq!(a.triples_u64().unwrap(), b.triples_u64().unwrap());
        let empty = Matrix::new(Kind::U64, 5, 5).unwrap();
        let e = Matrix::deserialize(Kind::U64, &empty.serialize().unwrap()).unwrap();
        assert_eq!((e.nrows(), e.nvals()), (5, 0));
        assert!(Matrix::deserialize(Kind::U64, b"not a blob").is_err());
    }

    #[test]
    fn frozen_matrices_are_shared_between_threads() {
        fn assert_sync<T: Sync + Send>() {}
        assert_sync::<Frozen>();
        let n = 100;
        let a = std::sync::Arc::new(u64_matrix(n, &edges(n, 500, 21)).freeze().unwrap());
        let want = a.triples_u64().unwrap();
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let a = a.clone();
                std::thread::spawn(move || {
                    let mut u = Vector::new(Kind::Bool, n).unwrap();
                    u.set_bool(t).unwrap();
                    for _ in 0..50 {
                        let w = vxm(&u, &a, Semiring::AnySecond).unwrap();
                        assert!(w.nvals() <= n);
                        assert_eq!(a.nvals(), 500.min(a.nvals()));
                    }
                    a.triples_u64().unwrap()
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), want);
        }
    }

    #[test]
    fn thaw_and_resize_leave_the_frozen_original_untouched() {
        let mut m = Matrix::new(Kind::U64, 4, 4).unwrap();
        m.set_u64(3, 3, 9).unwrap();
        let f = m.freeze().unwrap();
        let bigger = f.resized(10, 10).unwrap();
        let mut t = f.thaw().unwrap();
        t.set_u64(0, 0, 1).unwrap();
        assert_eq!((f.nrows(), f.nvals()), (4, 1));
        assert_eq!(
            (bigger.nrows(), bigger.get_u64(3, 3).unwrap()),
            (10, Some(9))
        );
        assert_eq!(t.nvals(), 2);
    }

    #[test]
    fn errors_are_reported() {
        let mut m = Matrix::new(Kind::U64, 2, 2).unwrap();
        let err = m.set_u64(5, 5, 1).unwrap_err();
        assert_eq!(err.op, "Matrix_setElement");
        assert!(err.to_string().contains("Matrix_setElement"));
    }
}
