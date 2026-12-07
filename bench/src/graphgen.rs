//! Deterministic synthetic graphs.

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Uniform in `[0, 1)`.
    pub(crate) fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A skewed directed multigraph: uniform sources, destinations concentrated on low ids (a cheap
/// stand-in for a power-law in-degree distribution). Contains parallel edges and self loops, on
/// purpose, because the engine must handle them.
pub(crate) fn skewed_edges(n: u64, degree: u64, seed: u64) -> Vec<(u64, u64)> {
    let mut rng = Rng::new(seed);
    let m = n * degree;
    (0..m)
        .map(|_| {
            let src = rng.next_u64() % n;
            let u = rng.unit();
            let dst = ((n as f64) * u * u) as u64;
            (src, dst.min(n - 1))
        })
        .collect()
}

/// Out-adjacency lists (with multiplicity).
pub(crate) fn adjacency(n: u64, edges: &[(u64, u64)]) -> Vec<Vec<u64>> {
    let mut out = vec![Vec::new(); n as usize];
    for &(s, d) in edges {
        out[s as usize].push(d);
    }
    out
}

/// Graph500-style R-MAT edges (`a=0.57, b=0.19, c=0.19, d=0.05`) over `2^scale` nodes: a
/// power-law graph with parallel edges and self loops. Node ids are permuted so that the hubs
/// are not all at low ids.
pub(crate) fn rmat_edges(scale: u32, edge_factor: u64, seed: u64) -> (u64, Vec<(u64, u64)>) {
    let n = 1u64 << scale;
    let mut rng = Rng::new(seed);
    // A fixed permutation (Fisher-Yates) of node ids.
    let mut perm: Vec<u64> = (0..n).collect();
    for i in (1..n as usize).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        perm.swap(i, j);
    }
    let m = n * edge_factor;
    let edges = (0..m)
        .map(|_| {
            let (mut s, mut d) = (0u64, 0u64);
            for bit in 0..scale {
                let r = rng.unit();
                let (sb, db) = if r < 0.57 {
                    (0, 0)
                } else if r < 0.76 {
                    (0, 1)
                } else if r < 0.95 {
                    (1, 0)
                } else {
                    (1, 1)
                };
                s |= sb << bit;
                d |= db << bit;
            }
            (perm[s as usize], perm[d as usize])
        })
        .collect();
    (n, edges)
}
