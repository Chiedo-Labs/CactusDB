//! Snapshot encoding of a graph version.
//!
//! A snapshot is a complete, self-checking image of one *published* version:
//!
//! ```text
//! "CDBSNAP1" | format version: u32 LE | lsn: u64 LE | body | crc32c of everything before: u32 LE
//! ```
//!
//! The body holds the catalog; every live node (label set, property table, properties); and for
//! every relationship type its index allocator, multi-edge arena, relationships (endpoints and
//! properties) and topology. Topology is stored the way it lives in memory: the two main matrices
//! as GraphBLAS serialization blobs plus the delta (added/changed cells and hidden cells), so
//! loading never re-links edges one by one.
//!
//! Strings are not stored as a pool: properties are written as values and re-interned on load,
//! which also drops strings no property references any more. Property *rows* are not preserved
//! either (they are internal); node ids, relationship indexes and multi-edge slots are, because
//! write-ahead-log records name them.
//!
//! Format version 2 ends with the schema: index and constraint *definitions*. Index data is not
//! stored; it is rebuilt from the nodes on load (ADR 0020).

use cactusdb_matrix::{Kind, Matrix};

use super::topo::RelTopo;
use super::{Graph, IdAllocator, Multi, empty_labels};
use crate::codec::{
    Reader, Writer, get_constraint_def, get_index_def, get_prop, put_constraint_def, put_index_def,
    put_prop,
};
use crate::error::{Error, Result};
use crate::wal::crc32c;

const MAGIC: &[u8; 8] = b"CDBSNAP1";
/// Version 2 appends the schema section (indexes and constraints); version 1 files still load.
const VERSION: u32 = 2;

fn corrupt(what: &str) -> Error {
    Error::Corrupt(format!("snapshot: {what}"))
}

fn put_runs(w: &mut Writer, a: &IdAllocator) {
    w.u64(a.high_water());
    let runs = a.live_runs();
    w.u64(runs.len() as u64);
    for (s, l) in runs {
        w.u64(s);
        w.u64(l);
    }
}

fn get_runs(r: &mut Reader<'_>) -> Result<IdAllocator> {
    let hw = r.u64()?;
    let n = r.count()?;
    let mut runs = Vec::with_capacity(n);
    let mut prev_end = 0u64;
    for _ in 0..n {
        let (s, l) = (r.u64()?, r.u64()?);
        let end = s.checked_add(l).ok_or_else(|| corrupt("run overflow"))?;
        if s < prev_end || end > hw || l == 0 {
            return Err(corrupt("invalid id run"));
        }
        prev_end = end;
        runs.push((s, l));
    }
    Ok(IdAllocator::from_runs(hw, &runs))
}

impl Graph {
    /// Encodes this version. It must be prepared (settled): published versions always are.
    pub(crate) fn encode_snapshot(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.buf.extend_from_slice(MAGIC);
        w.buf.extend_from_slice(&VERSION.to_le_bytes());
        w.buf.extend_from_slice(&self.lsn.to_le_bytes());

        w.u64(self.block);
        w.u64(self.capacity);
        for names in [
            &self.catalog.labels,
            &self.catalog.rel_types,
            &self.catalog.prop_keys,
        ] {
            w.u64(names.len() as u64);
            for (_, n) in names.iter() {
                w.str(n);
            }
        }

        // Nodes.
        put_runs(&mut w, &self.node_ids);
        for id in self.node_ids.iter_live() {
            let (table, _) = self.node_loc[id as usize];
            w.u64(u64::from(table));
            let labels = &self.node_labels[id as usize];
            w.u64(labels.len() as u64);
            for &l in labels.iter() {
                w.u64(u64::from(l));
            }
            let props = self.node_props(id);
            w.u64(props.len() as u64);
            for (k, v) in &props {
                w.u64(u64::from(*k));
                put_prop(&mut w, v);
            }
        }

        // Relationship types.
        for (ty, rs) in self.rels.iter().enumerate() {
            if !rs.topo.is_settled() {
                return Err(Error::runtime("cannot snapshot an unsettled graph version"));
            }
            put_runs(&mut w, &rs.ids);
            put_runs(&mut w, &rs.multi.slots);
            for slot in rs.multi.slots.iter_live() {
                let list = rs.multi.get(slot);
                w.u64(list.len() as u64);
                for &i in list {
                    w.u64(i);
                }
            }
            for idx in rs.ids.iter_live() {
                let (s, d) = rs.endpoints[idx as usize];
                w.u64(s);
                w.u64(d);
                let props = self.rel_props(super::RelRef { ty: ty as u32, idx });
                w.u64(props.len() as u64);
                for (k, v) in &props {
                    w.u64(u64::from(*k));
                    put_prop(&mut w, v);
                }
            }
            let (fwd, bwd) = rs.topo.main_matrices();
            w.bytes(&fwd.serialize()?);
            w.bytes(&bwd.serialize()?);
            let (dp, dm) = rs.topo.delta_parts();
            w.u64(dp.len() as u64);
            for (s, d, v) in dp {
                w.u64(s);
                w.u64(d);
                w.u64(v);
            }
            w.u64(dm.len() as u64);
            for (s, d) in dm {
                w.u64(s);
                w.u64(d);
            }
        }

        // Schema. Indexes owned by a constraint are recreated with the constraint.
        let free: Vec<_> = self
            .indexes
            .iter()
            .filter(|e| e.def.owner.is_none())
            .collect();
        w.u64(free.len() as u64);
        for e in free {
            put_index_def(&mut w, &e.def);
        }
        w.u64(self.constraints.len() as u64);
        for c in &self.constraints {
            put_constraint_def(&mut w, c);
        }

        let crc = crc32c(&[&w.buf]);
        w.buf.extend_from_slice(&crc.to_le_bytes());
        Ok(w.buf)
    }

    fn verify_snapshot(buf: &[u8]) -> Result<()> {
        if buf.len() < 24 || &buf[..8] != MAGIC {
            return Err(corrupt("not a snapshot file"));
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().expect("4 bytes"));
        if version != VERSION && version != 1 {
            return Err(corrupt(&format!("unsupported format version {version}")));
        }
        let (body, tail) = buf.split_at(buf.len() - 4);
        if crc32c(&[body]) != u32::from_le_bytes(tail.try_into().expect("4 bytes")) {
            return Err(corrupt("checksum mismatch"));
        }
        Ok(())
    }

    /// Rebuilds a graph version from [`Graph::encode_snapshot`] output.
    pub(crate) fn decode_snapshot(buf: &[u8], merge: super::MergePolicy) -> Result<Graph> {
        Self::verify_snapshot(buf)?;
        let version = u32::from_le_bytes(buf[8..12].try_into().expect("4 bytes"));
        let lsn = u64::from_le_bytes(buf[12..20].try_into().expect("8 bytes"));
        let mut r = Reader::new(&buf[20..buf.len() - 4]);

        let block = r.u64()?;
        let capacity = r.u64()?;
        if block == 0 {
            return Err(corrupt("zero capacity block"));
        }
        let mut g = Graph::new(block);
        g.capacity = capacity;
        g.merge = merge;
        g.lsn = lsn;

        let n_labels = r.count()?;
        for _ in 0..n_labels {
            g.intern_label(r.str()?);
        }
        let n_types = r.count()?;
        let mut type_names = Vec::with_capacity(n_types);
        for _ in 0..n_types {
            type_names.push(r.str()?.to_string());
        }
        let n_keys = r.count()?;
        for _ in 0..n_keys {
            g.intern_prop_key(r.str()?);
        }
        if g.catalog.labels.len() != n_labels || g.catalog.prop_keys.len() != n_keys {
            return Err(corrupt("duplicate catalog names"));
        }
        for name in &type_names {
            g.intern_rel_type(name)?;
        }
        if g.catalog.rel_types.len() != n_types {
            return Err(corrupt("duplicate relationship type names"));
        }

        // Nodes.
        g.node_ids = get_runs(&mut r)?;
        let hw = g.node_ids.high_water() as usize;
        let live: Vec<u64> = g.node_ids.iter_live().collect();
        for id in live {
            let table = r.u64()? as usize;
            if table >= g.node_tables.len() {
                return Err(corrupt("node table out of range"));
            }
            let nl = r.count()?;
            let mut labels = Vec::with_capacity(nl);
            for _ in 0..nl {
                let l = r.u32()?;
                if l as usize >= g.label_members.len() {
                    return Err(corrupt("label out of range"));
                }
                labels.push(l);
            }
            let row = g.node_tables[table].add_row();
            let np = r.count()?;
            for _ in 0..np {
                let k = r.u32()?;
                if k as usize >= n_keys {
                    return Err(corrupt("property key out of range"));
                }
                let v = get_prop(&mut r)?;
                g.node_tables[table].set(row, k, v, &mut g.pool);
            }
            for &l in &labels {
                g.label_members[l as usize].set(id, true);
            }
            let i = id as usize;
            g.node_loc.set_grow(i, (table as u32, row as u32), &(0, 0));
            g.node_labels.set_grow(i, labels.into(), &empty_labels());
            g.node_deg.set_grow(i, 0, &0);
        }
        while g.node_loc.len() < hw {
            g.node_loc.push((0, 0));
            g.node_labels.push(empty_labels());
            g.node_deg.push(0);
        }

        // Relationship types.
        for ty in 0..n_types {
            let ids = get_runs(&mut r)?;
            let slots = get_runs(&mut r)?;
            let mut multi = Multi {
                slots,
                ..Multi::default()
            };
            let live_slots: Vec<u64> = multi.slots.iter_live().collect();
            for slot in live_slots {
                let n = r.count()?;
                let mut list = Vec::with_capacity(n);
                for _ in 0..n {
                    list.push(r.u64()?);
                }
                multi.lists.set_grow(
                    slot as usize,
                    list.into(),
                    &std::sync::Arc::from(Vec::new()),
                );
            }
            let live: Vec<u64> = ids.iter_live().collect();
            let rs = &mut g.rels[ty];
            rs.ids = ids;
            rs.multi = multi;
            let mut degs: Vec<u64> = Vec::new();
            for idx in live {
                let (s, d) = (r.u64()?, r.u64()?);
                rs.endpoints.set_grow(idx as usize, (s, d), &(0, 0));
                rs.props.claim_row(idx as usize);
                let np = r.count()?;
                for _ in 0..np {
                    let k = r.u32()?;
                    if k as usize >= n_keys {
                        return Err(corrupt("property key out of range"));
                    }
                    let v = get_prop(&mut r)?;
                    rs.props.set(idx as usize, k, v, &mut g.pool);
                }
                degs.push(s);
                degs.push(d);
            }
            let fwd = Matrix::deserialize(Kind::U64, r.bytes()?)?;
            let bwd = Matrix::deserialize(Kind::U64, r.bytes()?)?;
            if fwd.nrows() != fwd.ncols()
                || (fwd.nrows(), fwd.ncols()) != (bwd.nrows(), bwd.ncols())
            {
                return Err(corrupt("topology matrices disagree"));
            }
            let ndp = r.count()?;
            let mut dp = Vec::with_capacity(ndp);
            for _ in 0..ndp {
                dp.push((r.u64()?, r.u64()?, r.u64()?));
            }
            let ndm = r.count()?;
            let mut dm = Vec::with_capacity(ndm);
            for _ in 0..ndm {
                dm.push((r.u64()?, r.u64()?));
            }
            g.rels[ty].topo = RelTopo::from_parts(fwd, bwd, dp, dm)?;
            for n in degs {
                if n as usize >= g.node_deg.len() {
                    return Err(corrupt("relationship endpoint out of range"));
                }
                let d = g.node_deg[n as usize] + 1;
                g.node_deg.set(n as usize, d);
            }
        }
        if version >= 2 {
            let n_idx = r.count()?;
            let mut defs = Vec::with_capacity(n_idx);
            for _ in 0..n_idx {
                defs.push(get_index_def(&mut r)?);
            }
            let n_con = r.count()?;
            let mut cons = Vec::with_capacity(n_con);
            for _ in 0..n_con {
                cons.push(get_constraint_def(&mut r)?);
            }
            let in_range = |g: &Graph, label: u32, props: &[u32]| {
                (label as usize) < g.label_members.len()
                    && props.iter().all(|&p| (p as usize) < n_keys)
            };
            for d in defs {
                if !in_range(&g, d.label, &d.props) {
                    return Err(corrupt("index references an unknown label or key"));
                }
                g.create_index(d)
                    .map_err(|e| corrupt(&format!("index: {e}")))?;
            }
            for c in cons {
                if !in_range(&g, c.label, &c.props) {
                    return Err(corrupt("constraint references an unknown label or key"));
                }
                g.create_constraint(c)
                    .map_err(|e| corrupt(&format!("constraint: {e}")))?;
            }
        }
        if !r.is_empty() {
            return Err(corrupt("trailing bytes"));
        }
        g.pool.detach_index();
        Ok(g)
    }
}
