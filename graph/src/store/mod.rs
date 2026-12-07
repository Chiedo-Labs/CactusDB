//! The in-memory graph store: one immutable-when-published *version*.
//!
//! * A [`Catalog`] maps label, relationship-type and property-key names to dense ids.
//! * Node ids and relationship indexes come from [`IdAllocator`]s (lowest free id first, so ids
//!   and property rows are reused after deletes).
//! * Properties are stored per property table (nodes: the first label's table at creation, which
//!   a node keeps even when labels change; relationships: one table per type) as chunked typed
//!   columns ([`column`]) with interned strings.
//! * Topology is, per relationship type, a completed main matrix pair plus a small delta
//!   ([`topo`]); a cell holds the per-type local edge index or, with the high bit set, a slot in
//!   the multi-edge arena (the edge-ID layer, ADR 0005).
//! * Every per-node and per-row structure is a copy-on-write chunked container ([`crate::cow`]),
//!   so [`Graph::fork`] costs one pointer per chunk and a write copies one chunk.
//!
//! A `Graph` is used in two roles. A *published* version is shared by `Arc` between any number of
//! reader threads and is never mutated; every matrix in it is completed. A *working* version is a
//! fork owned by the single write transaction: it is mutated through the methods below, each of
//! which also records a logical [`Mutation`] so the transaction can be written to the log, and it
//! must be [`Graph::prepare`]d (deltas settled, matrices completed) before it is read through
//! matrices or published.

pub(crate) mod catalog;
pub(crate) mod column;
pub(crate) mod ids;
pub(crate) mod index;
mod persist;
mod ptree;
pub(crate) mod topo;

use std::sync::Arc;

use crate::cow::{ChunkedBits, ChunkedVec};
use crate::error::{Error, Result};
pub(crate) use catalog::Catalog;
use column::PropTable;
pub(crate) use column::{Gathered, PropValue, StringPool};
use ids::IdAllocator;
use index::{ConstraintDef, ConstraintKind, IndexData, IndexDef, Key, KeyPart};
pub(crate) use topo::MergePolicy;
use topo::{MULTI_FLAG, RelTopo};

/// Default node-capacity growth block for relationship matrices.
pub(crate) const DEFAULT_BLOCK: u64 = 16_384;

/// Default baseline: delta entries a relationship type may always hold before a merge into main.
pub(crate) const DEFAULT_MERGE_THRESHOLD: usize = 10_000;

/// Default size-relative rule: merge once the delta exceeds this fraction of main.
pub(crate) const DEFAULT_MERGE_RATIO: f64 = 0.05;

/// Default ceiling on the delta size, whatever the ratio says.
pub(crate) const DEFAULT_MERGE_MAX: usize = 30_000;

/// Identifies one relationship: its type and its index within that type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct RelRef {
    pub ty: u32,
    pub idx: u64,
}

impl RelRef {
    /// An opaque id unique across types. Clients must not interpret it.
    pub(crate) fn external_id(self) -> u64 {
        (u64::from(self.ty) << 40) | self.idx
    }
}

/// Traversal direction through a relationship matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dir {
    Out,
    In,
}

/// One logical change to a graph. The write path applies exactly these, the write-ahead log
/// stores exactly these, and recovery replays exactly these, so a replayed log reproduces the
/// committed state (ids included: creates carry the id the allocator handed out, and replay
/// verifies it hands out the same one).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Mutation {
    Label(String),
    RelType(String),
    PropKey(String),
    CreateNode {
        id: u64,
        labels: Vec<u32>,
        props: Vec<(u32, PropValue)>,
    },
    CreateRel {
        ty: u32,
        idx: u64,
        src: u64,
        dst: u64,
        props: Vec<(u32, PropValue)>,
    },
    /// `value: None` removes the property.
    SetNodeProp {
        id: u64,
        key: u32,
        value: Option<PropValue>,
    },
    SetRelProp {
        rel: RelRef,
        key: u32,
        value: Option<PropValue>,
    },
    AddLabel {
        id: u64,
        label: u32,
    },
    RemoveLabel {
        id: u64,
        label: u32,
    },
    DeleteRel {
        rel: RelRef,
    },
    DeleteNode {
        id: u64,
    },
    CreateIndex(IndexDef),
    DropIndex(String),
    CreateConstraint(ConstraintDef),
    DropConstraint(String),
}

/// One built index: its definition and its data.
#[derive(Debug, Clone)]
pub(crate) struct IndexEntry {
    pub(crate) def: IndexDef,
    pub(crate) data: IndexData,
}

/// The multi-edge arena of one relationship type: sorted edge-index lists for `(src, dst)` pairs
/// that hold parallel edges, addressed by slot. Lists are replaced, never edited in place, so a
/// forked version keeps seeing its own lists.
#[derive(Debug, Clone, Default)]
struct Multi {
    lists: ChunkedVec<Arc<[u64]>>,
    slots: IdAllocator,
}

impl Multi {
    fn new_list(&mut self, ids: Vec<u64>) -> u64 {
        let slot = self.slots.alloc();
        let list: Arc<[u64]> = ids.into();
        self.lists
            .set_grow(slot as usize, list, &Arc::from(Vec::new()));
        slot
    }

    fn get(&self, slot: u64) -> &[u64] {
        &self.lists[slot as usize]
    }

    fn replace(&mut self, slot: u64, ids: Vec<u64>) {
        self.lists.set(slot as usize, ids.into());
    }

    fn free(&mut self, slot: u64) {
        self.lists.set(slot as usize, Arc::from(Vec::new()));
        self.slots.release(slot);
    }
}

#[derive(Debug, Clone)]
struct RelStore {
    topo: RelTopo,
    ids: IdAllocator,
    multi: Multi,
    endpoints: ChunkedVec<(u64, u64)>,
    props: PropTable,
}

/// A graph version.
#[derive(Debug, Clone)]
pub(crate) struct Graph {
    pub(crate) catalog: Catalog,
    pub(crate) pool: StringPool,
    node_ids: IdAllocator,
    node_labels: ChunkedVec<Arc<[u32]>>,
    node_loc: ChunkedVec<(u32, u32)>,
    /// Incident relationship endpoints per node (a self-loop counts twice).
    node_deg: ChunkedVec<u32>,
    label_members: Vec<ChunkedBits>,
    /// Index 0: unlabeled nodes; index `l + 1`: nodes whose first label is `l`.
    node_tables: Vec<PropTable>,
    rels: Vec<RelStore>,
    block: u64,
    capacity: u64,
    merge: MergePolicy,
    /// Mutations applied since this version was forked (write transactions only).
    wlog: Vec<Mutation>,
    logging: bool,
    /// Sequence number of the last committed transaction reflected in this version.
    pub(crate) lsn: u64,
    /// Property indexes (ADR 0020). Cloning shares every tree node and hash shard.
    indexes: Vec<IndexEntry>,
    constraints: Vec<ConstraintDef>,
    /// Bumped by every schema change; a cached plan is only valid for the version it saw.
    schema_version: u64,
    /// Nodes changed since constraints were last verified (write transactions only).
    touched: Vec<u64>,
}

fn empty_labels() -> Arc<[u32]> {
    Arc::from(Vec::new())
}

impl Graph {
    pub(crate) fn new(block: u64) -> Self {
        let block = block.max(1);
        Self {
            catalog: Catalog::default(),
            pool: StringPool::default(),
            node_ids: IdAllocator::new(),
            node_labels: ChunkedVec::new(),
            node_loc: ChunkedVec::new(),
            node_deg: ChunkedVec::new(),
            label_members: Vec::new(),
            node_tables: vec![PropTable::default()],
            rels: Vec::new(),
            block,
            capacity: block,
            merge: MergePolicy::absolute(DEFAULT_MERGE_THRESHOLD),
            wlog: Vec::new(),
            logging: false,
            lsn: 0,
            indexes: Vec::new(),
            constraints: Vec::new(),
            schema_version: 0,
            touched: Vec::new(),
        }
    }

    /// A fixed merge threshold (tests).
    #[cfg(test)]
    pub(crate) fn set_merge_threshold(&mut self, n: usize) {
        self.merge = MergePolicy::absolute(n);
    }

    pub(crate) fn set_merge_policy(&mut self, p: MergePolicy) {
        self.merge = p;
    }

    /// A working copy for a write transaction: shares every chunk and matrix with `self`, starts
    /// an empty mutation log, and records mutations.
    pub(crate) fn fork(&self) -> Graph {
        let mut g = self.clone();
        g.wlog = Vec::new();
        g.logging = true;
        g
    }

    /// Turns mutation recording on or off (recovery replays with it off).
    pub(crate) fn set_logging(&mut self, on: bool) {
        self.logging = on;
    }

    /// Takes the mutations recorded so far.
    pub(crate) fn take_log(&mut self) -> Vec<Mutation> {
        std::mem::take(&mut self.wlog)
    }

    fn log(&mut self, m: Mutation) {
        if self.logging {
            self.wlog.push(m);
        }
    }

    pub(crate) fn intern_label(&mut self, name: &str) -> u32 {
        let (id, new) = self.catalog.labels.intern(name);
        if new {
            self.label_members.push(ChunkedBits::new());
            self.node_tables.push(PropTable::default());
            self.log(Mutation::Label(name.to_string()));
        }
        id
    }

    pub(crate) fn intern_rel_type(&mut self, name: &str) -> Result<u32> {
        let (id, new) = self.catalog.rel_types.intern(name);
        if new {
            self.rels.push(RelStore {
                topo: RelTopo::new(self.capacity)?,
                ids: IdAllocator::new(),
                multi: Multi::default(),
                endpoints: ChunkedVec::new(),
                props: PropTable::default(),
            });
            self.log(Mutation::RelType(name.to_string()));
        }
        Ok(id)
    }

    pub(crate) fn intern_prop_key(&mut self, name: &str) -> u32 {
        let (id, new) = self.catalog.prop_keys.intern(name);
        if new {
            self.log(Mutation::PropKey(name.to_string()));
        }
        id
    }

    pub(crate) fn label_id(&self, name: &str) -> Option<u32> {
        self.catalog.labels.get(name)
    }
    pub(crate) fn rel_type_id(&self, name: &str) -> Option<u32> {
        self.catalog.rel_types.get(name)
    }
    pub(crate) fn prop_key_id(&self, name: &str) -> Option<u32> {
        self.catalog.prop_keys.get(name)
    }
    pub(crate) fn label_name(&self, id: u32) -> &str {
        self.catalog.labels.name(id)
    }
    pub(crate) fn rel_type_name(&self, id: u32) -> &str {
        self.catalog.rel_types.name(id)
    }
    pub(crate) fn prop_key_name(&self, id: u32) -> &str {
        self.catalog.prop_keys.name(id)
    }
    pub(crate) fn rel_type_count(&self) -> usize {
        self.catalog.rel_types.len()
    }
    pub(crate) fn label_count_total(&self) -> usize {
        self.catalog.labels.len()
    }

    /// Number of live nodes.
    pub(crate) fn node_count(&self) -> u64 {
        self.node_ids.live_count()
    }

    /// One past the largest node id: the dimension of node-indexed structures.
    pub(crate) fn node_high_water(&self) -> u64 {
        self.node_ids.high_water()
    }

    pub(crate) fn node_exists(&self, id: u64) -> bool {
        self.node_ids.is_live(id)
    }

    pub(crate) fn nodes_dense(&self) -> bool {
        self.node_ids.is_dense()
    }

    /// Live node ids, ascending.
    pub(crate) fn live_nodes(&self) -> impl Iterator<Item = u64> + '_ {
        self.node_ids.iter_live()
    }

    pub(crate) fn rel_count(&self) -> u64 {
        self.rels.iter().map(|r| r.ids.live_count()).sum()
    }

    #[allow(dead_code)] // tests and diagnostics
    pub(crate) fn rel_count_of(&self, ty: u32) -> u64 {
        self.rels[ty as usize].ids.live_count()
    }

    #[allow(dead_code)] // tests and diagnostics
    pub(crate) fn string_pool_len(&self) -> usize {
        self.pool.len()
    }

    pub(crate) fn rel_exists(&self, r: RelRef) -> bool {
        self.rels
            .get(r.ty as usize)
            .is_some_and(|rs| rs.ids.is_live(r.idx))
    }

    /// Number of relationship endpoints attached to a node (a self-loop counts twice).
    pub(crate) fn node_degree(&self, id: u64) -> u32 {
        self.node_deg.get(id as usize).copied().unwrap_or(0)
    }

    fn sorted_labels(labels: &[u32]) -> Vec<u32> {
        let mut sorted = labels.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        sorted
    }

    /// Stores a node whose id has already been allocated.
    fn install_node(&mut self, id: u64, labels: &[u32], props: &[(u32, PropValue)]) {
        let table = labels.first().map_or(0, |l| *l as usize + 1);
        let row = self.node_tables[table].add_row();
        for (k, v) in props {
            self.node_tables[table].set(row, *k, v.clone(), &mut self.pool);
        }
        let loc = (table as u32, row as u32);
        let sorted: Arc<[u32]> = Self::sorted_labels(labels).into();
        for &l in sorted.iter() {
            self.label_members[l as usize].set(id, true);
        }
        let i = id as usize;
        self.node_loc.set_grow(i, loc, &(0, 0));
        self.node_labels.set_grow(i, sorted, &empty_labels());
        self.node_deg.set_grow(i, 0, &0);
        self.index_insert_entries(id, |_| true);
        self.touch(id);
    }

    pub(crate) fn create_node(&mut self, labels: &[u32], props: Vec<(u32, PropValue)>) -> u64 {
        let id = self.node_ids.alloc();
        // The first label decides the property table, so keep the caller's order for it.
        self.install_node(id, labels, &props);
        let labels = if self.logging {
            labels.to_vec()
        } else {
            Vec::new()
        };
        self.log(Mutation::CreateNode { id, labels, props });
        id
    }

    pub(crate) fn node_labels(&self, id: u64) -> &[u32] {
        &self.node_labels[id as usize]
    }

    pub(crate) fn node_has_label(&self, id: u64, label: u32) -> bool {
        self.node_labels[id as usize].binary_search(&label).is_ok()
    }

    /// Number of nodes carrying `label`.
    pub(crate) fn label_count(&self, label: u32) -> u64 {
        self.label_members[label as usize].count_ones()
    }

    /// Node ids carrying `label`, ascending.
    pub(crate) fn label_members(&self, label: u32) -> impl Iterator<Item = u64> + '_ {
        self.label_members[label as usize].iter_ones()
    }

    /// Adds `label` to a node. Returns `true` if the node did not have it.
    pub(crate) fn add_label(&mut self, id: u64, label: u32) -> bool {
        if self.node_has_label(id, label) {
            return false;
        }
        let mut v = self.node_labels[id as usize].to_vec();
        v.push(label);
        v.sort_unstable();
        self.node_labels.set(id as usize, v.into());
        self.label_members[label as usize].set(id, true);
        self.index_insert_entries(id, |d| d.label == label);
        self.touch(id);
        self.log(Mutation::AddLabel { id, label });
        true
    }

    /// Removes `label` from a node. Returns `true` if the node had it.
    pub(crate) fn remove_label(&mut self, id: u64, label: u32) -> bool {
        if !self.node_has_label(id, label) {
            return false;
        }
        self.index_remove_entries(id, |d| d.label == label);
        let v: Vec<u32> = self.node_labels[id as usize]
            .iter()
            .copied()
            .filter(|&l| l != label)
            .collect();
        self.node_labels.set(id as usize, v.into());
        self.label_members[label as usize].set(id, false);
        self.log(Mutation::RemoveLabel { id, label });
        true
    }

    pub(crate) fn node_prop(&self, id: u64, key: u32) -> Option<PropValue> {
        let (t, r) = self.node_loc[id as usize];
        self.node_tables[t as usize].get(r as usize, key, &self.pool)
    }

    pub(crate) fn node_props(&self, id: u64) -> Vec<(u32, PropValue)> {
        let (t, r) = self.node_loc[id as usize];
        self.node_tables[t as usize].row_props(r as usize, &self.pool)
    }

    /// Sets (`Some`) or removes (`None`) one node property. Returns the previous value.
    pub(crate) fn set_node_prop(
        &mut self,
        id: u64,
        key: u32,
        value: Option<PropValue>,
    ) -> Option<PropValue> {
        let old = self.node_prop(id, key);
        if old == value {
            return old;
        }
        self.index_remove_entries(id, |d| d.props.contains(&key));
        let (t, r) = self.node_loc[id as usize];
        let table = &mut self.node_tables[t as usize];
        match &value {
            Some(v) => table.set(r as usize, key, v.clone(), &mut self.pool),
            None => {
                table.remove(r as usize, key);
            }
        }
        self.index_insert_entries(id, |d| d.props.contains(&key));
        self.touch(id);
        self.log(Mutation::SetNodeProp { id, key, value });
        old
    }

    /// Deletes a node that has no relationships; its id and property row become reusable.
    pub(crate) fn delete_node(&mut self, id: u64) -> Result<()> {
        if !self.node_exists(id) {
            return Err(Error::classified(
                "EntityNotFound",
                format!("EntityNotFound: node {id} does not exist"),
            ));
        }
        if self.node_degree(id) > 0 {
            return Err(Error::classified(
                "ConstraintVerificationFailed",
                "DeleteConnectedNode: cannot delete a node that still has relationships; \
                 use DETACH DELETE",
            ));
        }
        self.uninstall_node(id);
        self.log(Mutation::DeleteNode { id });
        Ok(())
    }

    fn uninstall_node(&mut self, id: u64) {
        self.index_remove_entries(id, |_| true);
        let i = id as usize;
        let labels = self.node_labels[i].clone();
        for &l in labels.iter() {
            self.label_members[l as usize].set(id, false);
        }
        self.node_labels.set(i, empty_labels());
        let (t, r) = self.node_loc[i];
        self.node_tables[t as usize].free_row(r as usize);
        self.node_ids.release(id);
    }

    /// Reads one property for many nodes, typed when the nodes share a property table.
    pub(crate) fn node_prop_gather(&self, ids: &[u64], key: u32) -> Gathered {
        let tables: Vec<(u32, u32)> = ids.iter().map(|&i| self.node_loc[i as usize]).collect();
        if let Some(&(t0, _)) = tables.first()
            && tables.iter().all(|&(t, _)| t == t0)
        {
            return match self.node_tables[t0 as usize].column(key) {
                Some(c) => {
                    let rows: Vec<usize> = tables.iter().map(|&(_, r)| r as usize).collect();
                    c.gather(&rows, &self.pool)
                }
                None => Gathered::Mixed(vec![None; ids.len()]),
            };
        }
        Gathered::Mixed(
            tables
                .iter()
                .map(|&(t, r)| self.node_tables[t as usize].get(r as usize, key, &self.pool))
                .collect(),
        )
    }

    /// Reads one property for many relationships.
    pub(crate) fn rel_prop_gather(&self, refs: &[RelRef], key: u32) -> Gathered {
        if let Some(first) = refs.first()
            && refs.iter().all(|r| r.ty == first.ty)
        {
            return match self.rels[first.ty as usize].props.column(key) {
                Some(c) => {
                    let rows: Vec<usize> = refs.iter().map(|r| r.idx as usize).collect();
                    c.gather(&rows, &self.pool)
                }
                None => Gathered::Mixed(vec![None; refs.len()]),
            };
        }
        Gathered::Mixed(refs.iter().map(|r| self.rel_prop(*r, key)).collect())
    }

    /// Records `(src, dst) -> idx` in the topology, creating or extending a multi list when the
    /// pair already holds an edge.
    fn link(&mut self, ty: u32, src: u64, dst: u64, idx: u64) -> Result<()> {
        let rs = &mut self.rels[ty as usize];
        match rs.topo.cell(src, dst)? {
            None => rs.topo.set_cell(src, dst, idx),
            Some(c) if c & MULTI_FLAG == 0 => {
                let mut ids = vec![c, idx];
                ids.sort_unstable();
                let slot = rs.multi.new_list(ids);
                rs.topo.set_cell(src, dst, MULTI_FLAG | slot);
            }
            Some(c) => {
                let slot = c & !MULTI_FLAG;
                let mut ids = rs.multi.get(slot).to_vec();
                let pos = ids.partition_point(|&x| x < idx);
                ids.insert(pos, idx);
                rs.multi.replace(slot, ids);
            }
        }
        Ok(())
    }

    /// Removes edge `idx` from the cell of `(src, dst)`.
    fn unlink(&mut self, ty: u32, src: u64, dst: u64, idx: u64) -> Result<()> {
        let rs = &mut self.rels[ty as usize];
        match rs.topo.cell(src, dst)? {
            Some(c) if c & MULTI_FLAG == 0 => {
                debug_assert_eq!(c, idx);
                rs.topo.clear_cell(src, dst);
            }
            Some(c) => {
                let slot = c & !MULTI_FLAG;
                let ids: Vec<u64> = rs
                    .multi
                    .get(slot)
                    .iter()
                    .copied()
                    .filter(|&x| x != idx)
                    .collect();
                if ids.is_empty() {
                    rs.multi.free(slot);
                    rs.topo.clear_cell(src, dst);
                } else {
                    rs.multi.replace(slot, ids);
                }
            }
            None => {
                return Err(Error::Corrupt(format!(
                    "relationship {idx} of type {ty} has no topology cell"
                )));
            }
        }
        Ok(())
    }

    fn install_rel(
        &mut self,
        ty: u32,
        idx: u64,
        src: u64,
        dst: u64,
        props: &[(u32, PropValue)],
    ) -> Result<()> {
        let rs = &mut self.rels[ty as usize];
        rs.endpoints.set_grow(idx as usize, (src, dst), &(0, 0));
        rs.props.claim_row(idx as usize);
        for (k, v) in props {
            rs.props.set(idx as usize, *k, v.clone(), &mut self.pool);
        }
        self.link(ty, src, dst, idx)?;
        for n in [src, dst] {
            let d = self.node_deg[n as usize] + 1;
            self.node_deg.set(n as usize, d);
        }
        Ok(())
    }

    pub(crate) fn create_edge(
        &mut self,
        ty: u32,
        src: u64,
        dst: u64,
        props: Vec<(u32, PropValue)>,
    ) -> Result<RelRef> {
        assert!(
            self.node_exists(src) && self.node_exists(dst),
            "dangling edge"
        );
        let idx = self.rels[ty as usize].ids.alloc();
        self.install_rel(ty, idx, src, dst, &props)?;
        self.log(Mutation::CreateRel {
            ty,
            idx,
            src,
            dst,
            props,
        });
        Ok(RelRef { ty, idx })
    }

    pub(crate) fn rel_endpoints(&self, r: RelRef) -> (u64, u64) {
        self.rels[r.ty as usize].endpoints[r.idx as usize]
    }

    pub(crate) fn rel_prop(&self, r: RelRef, key: u32) -> Option<PropValue> {
        self.rels[r.ty as usize]
            .props
            .get(r.idx as usize, key, &self.pool)
    }

    pub(crate) fn rel_props(&self, r: RelRef) -> Vec<(u32, PropValue)> {
        self.rels[r.ty as usize]
            .props
            .row_props(r.idx as usize, &self.pool)
    }

    /// Sets (`Some`) or removes (`None`) one relationship property. Returns the previous value.
    pub(crate) fn set_rel_prop(
        &mut self,
        r: RelRef,
        key: u32,
        value: Option<PropValue>,
    ) -> Option<PropValue> {
        let old = self.rel_prop(r, key);
        if old == value {
            return old;
        }
        let rs = &mut self.rels[r.ty as usize];
        match &value {
            Some(v) => rs.props.set(r.idx as usize, key, v.clone(), &mut self.pool),
            None => {
                rs.props.remove(r.idx as usize, key);
            }
        }
        self.log(Mutation::SetRelProp { rel: r, key, value });
        old
    }

    /// Deletes one relationship; its index and property row become reusable.
    pub(crate) fn delete_rel(&mut self, r: RelRef) -> Result<()> {
        if !self.rel_exists(r) {
            return Err(Error::classified(
                "EntityNotFound",
                format!("EntityNotFound: relationship {} does not exist", r.idx),
            ));
        }
        let (src, dst) = self.rel_endpoints(r);
        self.unlink(r.ty, src, dst, r.idx)?;
        let rs = &mut self.rels[r.ty as usize];
        rs.props.free_row(r.idx as usize);
        rs.ids.release(r.idx);
        for n in [src, dst] {
            let d = self.node_deg[n as usize] - 1;
            self.node_deg.set(n as usize, d);
        }
        self.log(Mutation::DeleteRel { rel: r });
        Ok(())
    }

    /// Every relationship of a type, in local-index order.
    #[allow(dead_code)] // tests, snapshots and diagnostics
    pub(crate) fn rels_of_type(&self, ty: u32) -> impl Iterator<Item = RelRef> + '_ {
        self.rels[ty as usize]
            .ids
            .iter_live()
            .map(move |idx| RelRef { ty, idx })
    }

    /// Applies one logged mutation. Used by recovery; with logging off nothing is recorded.
    pub(crate) fn apply(&mut self, m: &Mutation) -> Result<()> {
        let diverged = |what: &str| Error::Corrupt(format!("log replay diverged: {what}"));
        match m {
            Mutation::Label(n) => {
                let before = self.catalog.labels.len();
                self.intern_label(n);
                if self.catalog.labels.len() == before {
                    return Err(diverged("label already exists"));
                }
            }
            Mutation::RelType(n) => {
                let before = self.catalog.rel_types.len();
                self.intern_rel_type(n)?;
                if self.catalog.rel_types.len() == before {
                    return Err(diverged("relationship type already exists"));
                }
            }
            Mutation::PropKey(n) => {
                let before = self.catalog.prop_keys.len();
                self.intern_prop_key(n);
                if self.catalog.prop_keys.len() == before {
                    return Err(diverged("property key already exists"));
                }
            }
            Mutation::CreateNode { id, labels, props } => {
                if labels
                    .iter()
                    .any(|&l| l as usize >= self.label_members.len())
                {
                    return Err(diverged("unknown label"));
                }
                if self.create_node(labels, props.clone()) != *id {
                    return Err(diverged("node id"));
                }
            }
            Mutation::CreateRel {
                ty,
                idx,
                src,
                dst,
                props,
            } => {
                if *ty as usize >= self.rels.len()
                    || !self.node_exists(*src)
                    || !self.node_exists(*dst)
                {
                    return Err(diverged("relationship endpoints"));
                }
                if self.create_edge(*ty, *src, *dst, props.clone())?.idx != *idx {
                    return Err(diverged("relationship index"));
                }
            }
            Mutation::SetNodeProp { id, key, value } => {
                if !self.node_exists(*id) {
                    return Err(diverged("set property on a missing node"));
                }
                self.set_node_prop(*id, *key, value.clone());
            }
            Mutation::SetRelProp { rel, key, value } => {
                if !self.rel_exists(*rel) {
                    return Err(diverged("set property on a missing relationship"));
                }
                self.set_rel_prop(*rel, *key, value.clone());
            }
            Mutation::AddLabel { id, label } => {
                if !self.node_exists(*id) || *label as usize >= self.label_members.len() {
                    return Err(diverged("add label"));
                }
                self.add_label(*id, *label);
            }
            Mutation::RemoveLabel { id, label } => {
                if !self.node_exists(*id) || *label as usize >= self.label_members.len() {
                    return Err(diverged("remove label"));
                }
                self.remove_label(*id, *label);
            }
            Mutation::DeleteRel { rel } => self.delete_rel(*rel)?,
            Mutation::DeleteNode { id } => self.delete_node(*id)?,
            Mutation::CreateIndex(def) => self.create_index(def.clone())?,
            Mutation::DropIndex(name) => self.drop_index(name)?,
            Mutation::CreateConstraint(def) => self.create_constraint(def.clone())?,
            Mutation::DropConstraint(name) => self.drop_constraint(name)?,
        }
        Ok(())
    }

    pub(crate) fn indexes(&self) -> &[IndexEntry] {
        &self.indexes
    }

    pub(crate) fn constraints(&self) -> &[ConstraintDef] {
        &self.constraints
    }

    pub(crate) fn schema_version(&self) -> u64 {
        self.schema_version
    }

    pub(crate) fn index_position(&self, name: &str) -> Option<usize> {
        self.indexes.iter().position(|e| e.def.name == name)
    }

    /// The key of node `id` for `props`: `None` unless every property is present.
    fn index_key(&self, id: u64, props: &[u32]) -> Option<Key> {
        let mut parts = Vec::with_capacity(props.len());
        for &p in props {
            parts.push(KeyPart::of(&self.node_prop(id, p)?));
        }
        Some(parts.into())
    }

    fn index_insert_entries(&mut self, id: u64, affects: impl Fn(&IndexDef) -> bool) {
        if self.indexes.is_empty() {
            return;
        }
        let mut todo: Vec<(usize, Key)> = Vec::new();
        for (i, e) in self.indexes.iter().enumerate() {
            if affects(&e.def)
                && self.node_has_label(id, e.def.label)
                && let Some(k) = self.index_key(id, &e.def.props)
            {
                todo.push((i, k));
            }
        }
        for (i, k) in todo {
            self.indexes[i].data.insert(k, id);
        }
    }

    fn index_remove_entries(&mut self, id: u64, affects: impl Fn(&IndexDef) -> bool) {
        if self.indexes.is_empty() {
            return;
        }
        let mut todo: Vec<(usize, Key)> = Vec::new();
        for (i, e) in self.indexes.iter().enumerate() {
            if affects(&e.def)
                && self.node_has_label(id, e.def.label)
                && let Some(k) = self.index_key(id, &e.def.props)
            {
                todo.push((i, k));
            }
        }
        for (i, k) in todo {
            self.indexes[i].data.remove(&k, id);
        }
    }

    fn touch(&mut self, id: u64) {
        if !self.constraints.is_empty() {
            self.touched.push(id);
        }
    }

    fn build_index_data(&self, def: &IndexDef) -> IndexData {
        let mut data = IndexData::new(def.kind);
        if (def.label as usize) < self.label_members.len() {
            for id in self.label_members[def.label as usize].iter_ones() {
                if let Some(k) = self.index_key(id, &def.props) {
                    data.insert(k, id);
                }
            }
        }
        data
    }

    fn schema_error(code: &'static str, msg: String) -> Error {
        Error::classified(code, msg)
    }

    /// Creates an index and fills it from the existing data.
    pub(crate) fn create_index(&mut self, def: IndexDef) -> Result<()> {
        if self
            .indexes
            .iter()
            .any(|e| e.def.label == def.label && e.def.props == def.props && e.def.kind == def.kind)
        {
            return Err(Self::schema_error(
                "EquivalentSchemaRuleAlreadyExists",
                "an equivalent index already exists".to_string(),
            ));
        }
        if self.index_position(&def.name).is_some()
            || self.constraints.iter().any(|c| c.name == def.name)
        {
            return Err(Self::schema_error(
                "IndexAlreadyExists",
                format!("an index or constraint named `{}` already exists", def.name),
            ));
        }
        let data = self.build_index_data(&def);
        self.log(Mutation::CreateIndex(def.clone()));
        self.indexes.push(IndexEntry { def, data });
        self.schema_version += 1;
        Ok(())
    }

    pub(crate) fn drop_index(&mut self, name: &str) -> Result<()> {
        let Some(i) = self.index_position(name) else {
            return Err(Self::schema_error(
                "IndexNotFound",
                format!("no index named `{name}`"),
            ));
        };
        if let Some(owner) = &self.indexes[i].def.owner {
            return Err(Self::schema_error(
                "IndexBelongsToConstraint",
                format!("index `{name}` backs constraint `{owner}`; drop the constraint instead"),
            ));
        }
        self.indexes.remove(i);
        self.log(Mutation::DropIndex(name.to_string()));
        self.schema_version += 1;
        Ok(())
    }

    fn fmt_value(v: &PropValue) -> String {
        match v {
            PropValue::Str(s) => format!("{s:?}"),
            PropValue::Int(i) => i.to_string(),
            PropValue::Float(f) => f.to_string(),
            PropValue::Bool(b) => b.to_string(),
            other => format!("{other:?}"),
        }
    }

    fn violation(&self, c: &ConstraintDef, id: u64, other: Option<u64>) -> Error {
        let label = self.label_name(c.label);
        let props: Vec<String> = c
            .props
            .iter()
            .map(|&p| {
                let v = self
                    .node_prop(id, p)
                    .map_or("null".to_string(), |v| Self::fmt_value(&v));
                format!("`{}` = {v}", self.prop_key_name(p))
            })
            .collect();
        let msg = match (c.kind, other) {
            (ConstraintKind::Unique, Some(o)) => format!(
                "Node({o}) already exists with label `{label}` and {} (constraint `{}`)",
                props.join(", "),
                c.name
            ),
            _ => format!(
                "Node({id}) with label `{label}` must have the property `{}` (constraint `{}`)",
                self.prop_key_name(c.props[0]),
                c.name
            ),
        };
        Error::classified("ConstraintValidationFailed", msg)
    }

    /// Creates a constraint after checking that the existing data satisfies it. A uniqueness
    /// constraint owns a range index on the same properties.
    pub(crate) fn create_constraint(&mut self, def: ConstraintDef) -> Result<()> {
        if self.constraints.iter().any(|c| c.name == def.name)
            || self.index_position(&def.name).is_some()
        {
            return Err(Self::schema_error(
                "ConstraintAlreadyExists",
                format!("an index or constraint named `{}` already exists", def.name),
            ));
        }
        if self
            .constraints
            .iter()
            .any(|c| c.kind == def.kind && c.label == def.label && c.props == def.props)
        {
            return Err(Self::schema_error(
                "EquivalentSchemaRuleAlreadyExists",
                "an equivalent constraint already exists".to_string(),
            ));
        }
        match def.kind {
            ConstraintKind::NotNull => {
                let members: Vec<u64> =
                    self.label_members[def.label as usize].iter_ones().collect();
                for id in members {
                    if self.index_key(id, &def.props).is_none() {
                        let mut e = self.violation(&def, id, None);
                        e = Error::classified(
                            "ConstraintCreationFailed",
                            format!("cannot create the constraint: {e}"),
                        );
                        return Err(e);
                    }
                }
            }
            ConstraintKind::Unique => {
                let idef = IndexDef {
                    name: def.name.clone(),
                    kind: index::IndexKind::Range,
                    label: def.label,
                    props: def.props.clone(),
                    owner: Some(def.name.clone()),
                };
                let data = self.build_index_data(&idef);
                // Adjacent equal keys are duplicates.
                if let IndexData::Range(set) = &data {
                    let mut prev: Option<(Key, u64)> = None;
                    for (k, n) in set.iter_from(None) {
                        if let Some((pk, pn)) = &prev
                            && pk.len() == k.len()
                            && pk.iter().zip(k.iter()).all(|(a, b)| a == b)
                        {
                            let e = self.violation(&def, n, Some(*pn));
                            return Err(Error::classified(
                                "ConstraintCreationFailed",
                                format!("cannot create the constraint: {e}"),
                            ));
                        }
                        prev = Some((k, n));
                    }
                }
                self.indexes.push(IndexEntry { def: idef, data });
            }
        }
        self.log(Mutation::CreateConstraint(def.clone()));
        self.constraints.push(def);
        self.schema_version += 1;
        Ok(())
    }

    pub(crate) fn drop_constraint(&mut self, name: &str) -> Result<()> {
        let Some(i) = self.constraints.iter().position(|c| c.name == name) else {
            return Err(Self::schema_error(
                "ConstraintNotFound",
                format!("no constraint named `{name}`"),
            ));
        };
        self.constraints.remove(i);
        self.indexes
            .retain(|e| e.def.owner.as_deref() != Some(name));
        self.log(Mutation::DropConstraint(name.to_string()));
        self.schema_version += 1;
        Ok(())
    }

    /// Checks every constraint against the nodes changed since the last call, and fails with
    /// `ConstraintValidationFailed` on the first violation. The engine calls this at the end of
    /// each statement and again at commit, so a statement may pass through states that violate a
    /// constraint as long as it ends in one that does not.
    pub(crate) fn verify_constraints(&mut self) -> Result<()> {
        if self.touched.is_empty() {
            return Ok(());
        }
        let mut touched = std::mem::take(&mut self.touched);
        touched.sort_unstable();
        touched.dedup();
        for id in touched {
            if !self.node_exists(id) {
                continue;
            }
            for c in &self.constraints {
                if !self.node_has_label(id, c.label) {
                    continue;
                }
                match c.kind {
                    ConstraintKind::NotNull => {
                        if self.node_prop(id, c.props[0]).is_none() {
                            return Err(self.violation(c, id, None));
                        }
                    }
                    ConstraintKind::Unique => {
                        let Some(key) = self.index_key(id, &c.props) else {
                            continue;
                        };
                        let Some(ix) = self
                            .indexes
                            .iter()
                            .find(|e| e.def.owner.as_deref() == Some(c.name.as_str()))
                        else {
                            continue;
                        };
                        if let Some(other) = ix.data.other_holder(&key, id) {
                            return Err(self.violation(c, id, Some(other)));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Folds pending topology changes into the deltas (merging deltas past the threshold) and
    /// completes every matrix. Call before reading through matrices and before publishing.
    pub(crate) fn prepare(&mut self) -> Result<()> {
        let needed = self.node_ids.high_water().div_ceil(self.block).max(1) * self.block;
        if needed > self.capacity {
            self.capacity = needed;
        }
        let (cap, policy) = (self.capacity, self.merge);
        for rs in &mut self.rels {
            rs.topo.settle(cap, &policy)?;
        }
        Ok(())
    }

    /// Total delta entries across relationship types (diagnostics and tests).
    pub(crate) fn delta_entries(&self) -> usize {
        self.rels.iter().map(|r| r.topo.delta_len()).sum()
    }

    fn decode(&self, ty: u32, cell: u64) -> impl Iterator<Item = RelRef> + '_ {
        let (single, multi): (Option<u64>, &[u64]) = if cell & MULTI_FLAG == 0 {
            (Some(cell), &[])
        } else {
            (None, self.rels[ty as usize].multi.get(cell & !MULTI_FLAG))
        };
        single
            .into_iter()
            .chain(multi.iter().copied())
            .map(move |idx| RelRef { ty, idx })
    }

    /// One traversal step for a batch of source nodes over one relationship type.
    ///
    /// Returns `(source position, neighbour, relationship)` triples ordered by source position
    /// then neighbour id. A single source uses a vector-matrix product (`vxm`); several sources use
    /// one matrix-matrix product (`mxm`) with a frontier matrix whose row `i` selects `sources[i]`;
    /// both gather the stored cells with the `ANY.SECOND` semiring, over the main matrix with the
    /// delta's hidden cells removed and over the delta's added-cells matrix. With `dst_label`,
    /// cells whose destination does not carry the label are dropped before any cell is decoded.
    ///
    /// Requires [`Graph::prepare`] to have been called since the last write.
    pub(crate) fn expand(
        &self,
        ty: u32,
        dir: Dir,
        sources: &[u64],
        dst_label: Option<u32>,
    ) -> Result<Vec<(usize, u64, RelRef)>> {
        let rs = &self.rels[ty as usize];
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let mut cells = rs.topo.expand(dir, sources)?;
        if let Some(l) = dst_label {
            cells.retain(|&(_, j, _)| self.node_has_label(j, l));
        }
        let mut out = Vec::with_capacity(cells.len());
        for (i, j, cell) in cells {
            out.extend(self.decode(ty, cell).map(|r| (i, j, r)));
        }
        Ok(out)
    }

    /// Neighbours of one node over one relationship type, from the CSR view of main (built on
    /// first use, shared between versions) with the delta applied. Yields `(neighbour,
    /// relationship)`, parallel edges included, ordered by neighbour id.
    pub(crate) fn neighbors(
        &self,
        ty: u32,
        dir: Dir,
        node: u64,
    ) -> Result<impl Iterator<Item = (u64, RelRef)> + '_> {
        let cells = self.rels[ty as usize].topo.neighbors(dir, node)?;
        Ok(cells
            .into_iter()
            .flat_map(move |(n, c)| self.decode(ty, c).map(move |r| (n, r))))
    }

    /// Every relationship attached to `node`, in either direction, each once (a self-loop is
    /// returned once). Requires a prepared graph.
    pub(crate) fn incident_rels(&self, node: u64) -> Result<Vec<RelRef>> {
        let mut out = Vec::new();
        for ty in 0..self.rels.len() as u32 {
            for dir in [Dir::Out, Dir::In] {
                for (_, _, r) in self.expand(ty, dir, &[node], None)? {
                    out.push(r);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// How much of this version's storage `other` shares: `(shared, total)` counted in chunks
    /// (and one unit per relationship type for its main matrices). A reader pinned to an old
    /// version keeps alive exactly the chunks the newest version no longer shares.
    pub(crate) fn sharing(&self, other: &Graph) -> (usize, usize) {
        let mut acc = (0usize, 0usize);
        let mut add = |p: (usize, usize)| {
            acc.0 += p.0;
            acc.1 += p.1;
        };
        add(self.node_ids.sharing(&other.node_ids));
        add(self.node_labels.sharing(&other.node_labels));
        add(self.node_loc.sharing(&other.node_loc));
        add(self.node_deg.sharing(&other.node_deg));
        for (a, b) in self.label_members.iter().zip(&other.label_members) {
            add(a.sharing(b));
        }
        for (a, b) in self.node_tables.iter().zip(&other.node_tables) {
            add(a.sharing(b));
        }
        for (a, b) in self.rels.iter().zip(&other.rels) {
            add(a.ids.sharing(&b.ids));
            add(a.endpoints.sharing(&b.endpoints));
            add(a.multi.lists.sharing(&b.multi.lists));
            add(a.props.sharing(&b.props));
            add((usize::from(a.topo.shares_main(&b.topo)), 1));
        }
        acc
    }

    /// Whether this version shares storage with `other`: chunk counts for tests and metrics.
    #[cfg(test)]
    pub(crate) fn shared_node_chunks(&self, other: &Graph) -> usize {
        self.node_labels.shared_chunks(&other.node_labels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph_with_nodes(n: usize) -> (Graph, u32) {
        let mut g = Graph::new(8);
        let ty = g.intern_rel_type("R").unwrap();
        for _ in 0..n {
            g.create_node(&[], vec![]);
        }
        (g, ty)
    }

    #[test]
    fn parallel_edges_and_self_loops_round_trip() {
        let (mut g, ty) = graph_with_nodes(4);
        g.create_edge(ty, 0, 1, vec![]).unwrap();
        g.create_edge(ty, 0, 1, vec![]).unwrap();
        g.create_edge(ty, 2, 2, vec![]).unwrap();
        g.prepare().unwrap();
        g.create_edge(ty, 0, 1, vec![]).unwrap();
        g.create_edge(ty, 2, 2, vec![]).unwrap();
        g.prepare().unwrap();

        let out = g.expand(ty, Dir::Out, &[0, 2, 3], None).unwrap();
        let summary: Vec<(usize, u64, u64)> = out.iter().map(|(i, j, r)| (*i, *j, r.idx)).collect();
        assert_eq!(
            summary,
            vec![(0, 1, 0), (0, 1, 1), (0, 1, 3), (1, 2, 2), (1, 2, 4)]
        );
        let inc = g.expand(ty, Dir::In, &[1], None).unwrap();
        assert_eq!(
            inc.iter().map(|t| (t.1, t.2.idx)).collect::<Vec<_>>(),
            vec![(0, 0), (0, 1), (0, 3)]
        );
    }

    #[test]
    fn csr_neighbors_agree_with_the_matrix_product() {
        let (mut g, ty) = graph_with_nodes(20);
        for i in 0..20u64 {
            g.create_edge(ty, i, (i * 7 + 3) % 20, vec![]).unwrap();
            g.create_edge(ty, i, (i * 3 + 1) % 20, vec![]).unwrap();
            g.create_edge(ty, i, (i * 3 + 1) % 20, vec![]).unwrap();
        }
        g.prepare().unwrap();
        for dir in [Dir::Out, Dir::In] {
            for s in 0..20u64 {
                let a: Vec<_> = g
                    .expand(ty, dir, &[s], None)
                    .unwrap()
                    .into_iter()
                    .map(|t| (t.1, t.2))
                    .collect();
                let b: Vec<_> = g.neighbors(ty, dir, s).unwrap().collect();
                assert_eq!(a, b);
            }
        }
    }

    #[test]
    fn single_source_and_batch_agree() {
        let (mut g, ty) = graph_with_nodes(20);
        for i in 0..20u64 {
            g.create_edge(ty, i, (i * 7 + 3) % 20, vec![]).unwrap();
            g.create_edge(ty, i, (i * 3 + 1) % 20, vec![]).unwrap();
        }
        g.prepare().unwrap();
        for s in 0..20u64 {
            let one = g.expand(ty, Dir::Out, &[s], None).unwrap();
            let batch = g.expand(ty, Dir::Out, &[19, s], None).unwrap();
            let from_batch: Vec<_> = batch
                .into_iter()
                .filter(|t| t.0 == 1)
                .map(|t| (t.1, t.2))
                .collect();
            let from_one: Vec<_> = one.into_iter().map(|t| (t.1, t.2)).collect();
            assert_eq!(from_one, from_batch);
        }
    }

    #[test]
    fn label_diagonal_mask_filters_destinations() {
        let mut g = Graph::new(8);
        let ty = g.intern_rel_type("R").unwrap();
        let a = g.intern_label("A");
        let b = g.intern_label("B");
        let ids: Vec<u64> = (0..10)
            .map(|i| g.create_node(&[if i % 2 == 0 { a } else { b }], vec![]))
            .collect();
        for &i in &ids {
            for &j in &ids {
                if (i + j) % 3 == 0 {
                    g.create_edge(ty, i, j, vec![]).unwrap();
                }
            }
        }
        g.prepare().unwrap();
        let srcs: Vec<u64> = ids.clone();
        let all = g.expand(ty, Dir::Out, &srcs, None).unwrap();
        let masked = g.expand(ty, Dir::Out, &srcs, Some(a)).unwrap();
        let want: Vec<_> = all
            .into_iter()
            .filter(|t| g.node_has_label(t.1, a))
            .collect();
        assert_eq!(masked, want);
        assert!(!masked.is_empty());
        // A new node of the label invalidates the cached matrix.
        let n = g.create_node(&[a], vec![]);
        g.create_edge(ty, 0, n, vec![]).unwrap();
        g.prepare().unwrap();
        assert!(
            g.expand(ty, Dir::Out, &[0], Some(a))
                .unwrap()
                .iter()
                .any(|t| t.1 == n)
        );
    }

    #[test]
    fn matrices_grow_with_the_node_count() {
        let (mut g, ty) = graph_with_nodes(3);
        g.create_edge(ty, 0, 2, vec![]).unwrap();
        g.prepare().unwrap();
        for _ in 0..40 {
            g.create_node(&[], vec![]);
        }
        g.create_edge(ty, 41, 0, vec![]).unwrap();
        g.prepare().unwrap();
        assert_eq!(g.expand(ty, Dir::Out, &[41], None).unwrap().len(), 1);
        assert_eq!(g.expand(ty, Dir::In, &[0], None).unwrap()[0].1, 41);
    }

    #[test]
    fn labels_and_properties() {
        let mut g = Graph::new(8);
        let person = g.intern_label("Person");
        let emp = g.intern_label("Employee");
        let name = g.intern_prop_key("name");
        let a = g.create_node(&[person, emp], vec![(name, PropValue::Str("Ann".into()))]);
        let b = g.create_node(&[emp], vec![]);
        let c = g.create_node(&[], vec![(name, PropValue::Int(3))]);
        assert!(g.node_has_label(a, person) && g.node_has_label(a, emp));
        assert!(!g.node_has_label(b, person));
        assert_eq!(g.label_members(emp).collect::<Vec<_>>(), vec![a, b]);
        assert_eq!(g.node_prop(a, name), Some(PropValue::Str("Ann".into())));
        assert_eq!(g.node_prop(b, name), None);
        assert_eq!(g.node_prop(c, name), Some(PropValue::Int(3)));
    }

    use std::collections::{BTreeMap, BTreeSet};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[derive(Clone, Default, PartialEq, Debug)]
    struct MNode {
        labels: BTreeSet<u32>,
        props: BTreeMap<u32, i64>,
    }

    #[derive(Clone, PartialEq, Debug)]
    struct MRel {
        src: u64,
        dst: u64,
        props: BTreeMap<u32, i64>,
    }

    #[derive(Clone, Default)]
    struct Model {
        nodes: BTreeMap<u64, MNode>,
        rels: BTreeMap<(u32, u64), MRel>,
    }

    fn int_props(p: &BTreeMap<u32, i64>) -> Vec<(u32, PropValue)> {
        p.iter().map(|(k, v)| (*k, PropValue::Int(*v))).collect()
    }

    /// A canonical text form of everything observable about a prepared version.
    fn dump(g: &Graph) -> String {
        let mut out = String::new();
        for id in g.live_nodes() {
            let labels: Vec<&str> = g.node_labels(id).iter().map(|l| g.label_name(*l)).collect();
            let props: Vec<String> = g
                .node_props(id)
                .iter()
                .map(|(k, v)| format!("{}={v:?}", g.prop_key_name(*k)))
                .collect();
            out += &format!("N{id} {labels:?} {props:?} deg={}\n", g.node_degree(id));
        }
        for ty in 0..g.rel_type_count() as u32 {
            for r in g.rels_of_type(ty) {
                let (s, d) = g.rel_endpoints(r);
                let props: Vec<String> = g
                    .rel_props(r)
                    .iter()
                    .map(|(k, v)| format!("{}={v:?}", g.prop_key_name(*k)))
                    .collect();
                out += &format!("R{}#{} {s}->{d} {props:?}\n", g.rel_type_name(ty), r.idx);
            }
            for s in g.live_nodes() {
                let n: Vec<(u64, u64)> = g
                    .neighbors(ty, Dir::Out, s)
                    .unwrap()
                    .map(|(n, r)| (n, r.idx))
                    .collect();
                if !n.is_empty() {
                    out += &format!("T{}:{s}->{n:?}\n", g.rel_type_name(ty));
                }
            }
        }
        out
    }

    fn check_against_model(g: &Graph, m: &Model) {
        assert_eq!(g.node_count(), m.nodes.len() as u64);
        for (&id, n) in &m.nodes {
            assert!(g.node_exists(id));
            let labels: BTreeSet<u32> = g.node_labels(id).iter().copied().collect();
            assert_eq!(labels, n.labels, "labels of {id}");
            let props: BTreeMap<u32, i64> = g
                .node_props(id)
                .into_iter()
                .map(|(k, v)| match v {
                    PropValue::Int(i) => (k, i),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(props, n.props, "props of {id}");
        }
        for l in 0..g.label_count_total() as u32 {
            let want: Vec<u64> = m
                .nodes
                .iter()
                .filter(|(_, n)| n.labels.contains(&l))
                .map(|(i, _)| *i)
                .collect();
            assert_eq!(
                g.label_members(l).collect::<Vec<_>>(),
                want,
                "members of {l}"
            );
            assert_eq!(g.label_count(l), want.len() as u64);
        }
        assert_eq!(g.rel_count(), m.rels.len() as u64);
        let mut deg: BTreeMap<u64, u32> = BTreeMap::new();
        for (&(ty, idx), r) in &m.rels {
            let rr = RelRef { ty, idx };
            assert!(g.rel_exists(rr));
            assert_eq!(g.rel_endpoints(rr), (r.src, r.dst));
            let props: BTreeMap<u32, i64> = g
                .rel_props(rr)
                .into_iter()
                .map(|(k, v)| match v {
                    PropValue::Int(i) => (k, i),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(props, r.props);
            *deg.entry(r.src).or_default() += 1;
            *deg.entry(r.dst).or_default() += 1;
        }
        for &id in m.nodes.keys() {
            assert_eq!(
                g.node_degree(id),
                deg.get(&id).copied().unwrap_or(0),
                "degree {id}"
            );
        }
        // Topology: each (type, src) neighbour list equals the model's, in both directions, via
        // the CSR path and the matrix path.
        for ty in 0..g.rel_type_count() as u32 {
            for &s in m.nodes.keys() {
                for dir in [Dir::Out, Dir::In] {
                    let mut want: Vec<(u64, u64)> = m
                        .rels
                        .iter()
                        .filter(|(k, _)| k.0 == ty)
                        .filter_map(|(k, r)| match dir {
                            Dir::Out if r.src == s => Some((r.dst, k.1)),
                            Dir::In if r.dst == s => Some((r.src, k.1)),
                            _ => None,
                        })
                        .collect();
                    want.sort_unstable();
                    let mut csr: Vec<(u64, u64)> = g
                        .neighbors(ty, dir, s)
                        .unwrap()
                        .map(|(n, r)| (n, r.idx))
                        .collect();
                    csr.sort_unstable();
                    assert_eq!(csr, want, "neighbors ty={ty} {dir:?} {s}");
                    let mut mat: Vec<(u64, u64)> = g
                        .expand(ty, dir, &[s], None)
                        .unwrap()
                        .into_iter()
                        .map(|(_, n, r)| (n, r.idx))
                        .collect();
                    mat.sort_unstable();
                    assert_eq!(mat, want, "expand ty={ty} {dir:?} {s}");
                }
            }
        }
    }

    fn random_step(g: &mut Graph, m: &mut Model, rng: &mut Rng, labels: u32, tys: u32, keys: u32) {
        let ids: Vec<u64> = m.nodes.keys().copied().collect();
        match rng.below(12) {
            0..=2 => {
                let nl = rng.below(3);
                let ls: Vec<u32> = (0..nl).map(|_| rng.next() as u32 % labels).collect();
                let props: BTreeMap<u32, i64> = (0..rng.below(3))
                    .map(|_| (rng.next() as u32 % keys, rng.next() as i64 % 100))
                    .collect();
                let id = g.create_node(&ls, int_props(&props));
                assert!(
                    m.nodes
                        .insert(
                            id,
                            MNode {
                                labels: ls.into_iter().collect(),
                                props
                            }
                        )
                        .is_none()
                );
            }
            3..=5 if ids.len() >= 2 => {
                let (s, d) = (ids[rng.below(ids.len())], ids[rng.below(ids.len())]);
                let ty = rng.next() as u32 % tys;
                let props: BTreeMap<u32, i64> = (0..rng.below(2))
                    .map(|_| (rng.next() as u32 % keys, rng.next() as i64 % 100))
                    .collect();
                let r = g.create_edge(ty, s, d, int_props(&props)).unwrap();
                assert!(
                    m.rels
                        .insert(
                            (r.ty, r.idx),
                            MRel {
                                src: s,
                                dst: d,
                                props
                            }
                        )
                        .is_none()
                );
            }
            6 if !ids.is_empty() => {
                let id = ids[rng.below(ids.len())];
                let k = rng.next() as u32 % keys;
                if rng.below(3) == 0 {
                    g.set_node_prop(id, k, None);
                    m.nodes.get_mut(&id).unwrap().props.remove(&k);
                } else {
                    let v = rng.next() as i64 % 100;
                    g.set_node_prop(id, k, Some(PropValue::Int(v)));
                    m.nodes.get_mut(&id).unwrap().props.insert(k, v);
                }
            }
            7 if !m.rels.is_empty() => {
                let keys_: Vec<(u32, u64)> = m.rels.keys().copied().collect();
                let (ty, idx) = keys_[rng.below(keys_.len())];
                let k = rng.next() as u32 % keys;
                let v = rng.next() as i64 % 100;
                g.set_rel_prop(RelRef { ty, idx }, k, Some(PropValue::Int(v)));
                m.rels.get_mut(&(ty, idx)).unwrap().props.insert(k, v);
            }
            8 if !ids.is_empty() => {
                let id = ids[rng.below(ids.len())];
                let l = rng.next() as u32 % labels;
                if rng.below(2) == 0 {
                    let added = g.add_label(id, l);
                    assert_eq!(added, m.nodes.get_mut(&id).unwrap().labels.insert(l));
                } else {
                    let had = g.remove_label(id, l);
                    assert_eq!(had, m.nodes.get_mut(&id).unwrap().labels.remove(&l));
                }
            }
            9 | 10 if !m.rels.is_empty() => {
                let keys_: Vec<(u32, u64)> = m.rels.keys().copied().collect();
                let (ty, idx) = keys_[rng.below(keys_.len())];
                g.delete_rel(RelRef { ty, idx }).unwrap();
                m.rels.remove(&(ty, idx));
            }
            11 if !ids.is_empty() => {
                let id = ids[rng.below(ids.len())];
                let connected = m.rels.values().any(|r| r.src == id || r.dst == id);
                if connected {
                    assert!(
                        g.delete_node(id).is_err(),
                        "deleting a connected node must fail"
                    );
                    g.prepare().unwrap();
                    for r in g.incident_rels(id).unwrap() {
                        g.delete_rel(r).unwrap();
                        m.rels.remove(&(r.ty, r.idx));
                    }
                }
                g.delete_node(id).unwrap();
                m.nodes.remove(&id);
            }
            _ => {}
        }
    }

    fn fresh_graph(
        rng: &mut Rng,
        labels: u32,
        tys: u32,
        keys: u32,
        block: u64,
        thr: usize,
    ) -> Graph {
        let mut g = Graph::new(block);
        g.set_merge_threshold(thr);
        g.set_logging(true);
        for i in 0..labels {
            g.intern_label(&format!("L{i}"));
        }
        for i in 0..tys {
            g.intern_rel_type(&format!("T{i}")).unwrap();
        }
        for i in 0..keys {
            g.intern_prop_key(&format!("k{i}"));
        }
        let _ = rng;
        g
    }

    #[test]
    fn random_operations_match_a_model_replay_and_snapshot_round_trip() {
        for seed in 1..=8u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let (labels, tys, keys) = (3, 2, 3);
            // Tiny blocks and thresholds force capacity growth and constant merges.
            let block = 4 + (rng.next() % 5);
            let thr = (rng.next() % 6) as usize;
            let mut g = fresh_graph(&mut rng, labels, tys, keys, block, thr);
            let mut m = Model::default();
            let mut frozen: Vec<(Graph, String, Model)> = Vec::new();
            for step in 0..400 {
                random_step(&mut g, &mut m, &mut rng, labels, tys, keys);
                if step % 7 == 0 {
                    g.prepare().unwrap();
                    check_against_model(&g, &m);
                }
                if step % 60 == 59 {
                    // Fork a "published" version and keep writing: the fork must never change.
                    g.prepare().unwrap();
                    let published = g.clone();
                    frozen.push((published.clone(), dump(&published), m.clone()));
                }
            }
            g.prepare().unwrap();
            check_against_model(&g, &m);
            for (old, text, model) in &mut frozen {
                assert_eq!(&dump(old), text, "an older version changed (seed {seed})");
                check_against_model(old, model);
            }

            // Replaying the recorded mutations on an empty graph reproduces the state exactly
            // (ids, indexes, topology).
            let log = g.take_log();
            let mut replayed = Graph::new(block);
            replayed.set_merge_threshold(thr);
            for mu in &log {
                replayed.apply(mu).unwrap();
            }
            replayed.prepare().unwrap();
            assert_eq!(dump(&replayed), dump(&g), "replay diverged (seed {seed})");
            check_against_model(&replayed, &m);

            // The log also survives the binary codec.
            let decoded =
                crate::codec::decode_mutations(&crate::codec::encode_mutations(&log)).unwrap();
            assert_eq!(decoded, log);

            // A snapshot round trip is exact, and the loaded graph keeps allocating the same ids.
            g.lsn = 7;
            let bytes = g.encode_snapshot().unwrap();
            let mut loaded = Graph::decode_snapshot(&bytes, MergePolicy::absolute(thr)).unwrap();
            assert_eq!(loaded.lsn, 7);
            assert_eq!(dump(&loaded), dump(&g), "snapshot round trip (seed {seed})");
            check_against_model(&loaded, &m);
            let _ = &mut loaded;
        }
    }

    #[test]
    fn loaded_snapshot_continues_exactly_like_the_original() {
        let mut rng = Rng(99);
        let (labels, tys, keys) = (2, 2, 2);
        let mut g = fresh_graph(&mut rng, labels, tys, keys, 8, 3);
        let mut m = Model::default();
        for _ in 0..250 {
            random_step(&mut g, &mut m, &mut rng, labels, tys, keys);
        }
        g.prepare().unwrap();
        let mut loaded =
            Graph::decode_snapshot(&g.encode_snapshot().unwrap(), MergePolicy::absolute(3))
                .unwrap();
        loaded.set_logging(true);
        g.take_log();
        let (mut m2, mut r2) = (m.clone(), Rng(5));
        let mut r1 = Rng(5);
        for _ in 0..150 {
            random_step(&mut g, &mut m, &mut r1, labels, tys, keys);
            random_step(&mut loaded, &mut m2, &mut r2, labels, tys, keys);
        }
        g.prepare().unwrap();
        loaded.prepare().unwrap();
        assert_eq!(dump(&g), dump(&loaded));
        assert_eq!(
            g.take_log(),
            loaded.take_log(),
            "same operations, same recorded log"
        );
    }

    #[test]
    fn forking_shares_chunks_and_a_write_copies_one() {
        let mut g = Graph::new(64);
        let l = g.intern_label("A");
        for _ in 0..20_000 {
            g.create_node(&[l], vec![]);
        }
        g.prepare().unwrap();
        let published = g.clone();
        let mut w = published.fork();
        let total = published.shared_node_chunks(&w);
        assert!(total >= 19, "a fresh fork shares every chunk ({total})");
        w.add_label(5, l); // no-op: already has it
        let k = w.intern_prop_key("p");
        w.set_node_prop(5, k, Some(PropValue::Int(1)));
        w.delete_node(7).unwrap();
        // Node 7's label list and the id bitmap were rewritten; nearly everything is still shared.
        assert!(published.shared_node_chunks(&w) >= total - 1);
        assert!(published.node_exists(7) && !w.node_exists(7));
        assert_eq!(published.node_prop(5, k), None);
        // The sharing statistic agrees: a handful of chunks diverged out of many.
        let (shared, total) = w.sharing(&published);
        assert!(
            total > 40 && total - shared <= 8,
            "{shared} of {total} shared"
        );
        assert_eq!(
            published.sharing(&published).0,
            published.sharing(&published).1
        );
    }

    #[test]
    fn deleting_nodes_and_relationships_reuses_ids_and_rows() {
        let mut g = Graph::new(16);
        let a = g.intern_label("A");
        let ty = g.intern_rel_type("R").unwrap();
        let k = g.intern_prop_key("k");
        let n: Vec<u64> = (0..4)
            .map(|i| g.create_node(&[a], vec![(k, PropValue::Int(i))]))
            .collect();
        let r0 = g
            .create_edge(ty, n[0], n[1], vec![(k, PropValue::Int(9))])
            .unwrap();
        let r1 = g.create_edge(ty, n[0], n[1], vec![]).unwrap(); // parallel
        g.prepare().unwrap();
        assert_eq!(g.expand(ty, Dir::Out, &[n[0]], None).unwrap().len(), 2);
        g.delete_rel(r0).unwrap();
        assert_eq!(g.rel_prop(r1, k), None);
        g.prepare().unwrap();
        assert_eq!(g.expand(ty, Dir::Out, &[n[0]], None).unwrap().len(), 1);
        assert!(g.delete_node(n[0]).is_err(), "still connected");
        g.delete_rel(r1).unwrap();
        g.delete_node(n[0]).unwrap();
        // The freed id comes back first, with a clean property row.
        let again = g.create_node(&[], vec![]);
        assert_eq!(again, n[0]);
        assert!(g.node_props(again).is_empty());
        assert!(g.node_labels(again).is_empty());
        let r2 = g.create_edge(ty, again, n[1], vec![]).unwrap();
        assert_eq!(r2.idx, r0.idx, "freed relationship indexes are reused too");
        assert_eq!(g.rel_prop(r2, k), None);
    }
}
