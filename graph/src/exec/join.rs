//! Joins and sub-plan application: `Apply` (including the optional, left-outer form), Cartesian
//! product, hash join and `UNION`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use super::batch::{BATCH, Batch, Col};
use super::eval::eval_col;
use super::ops::{Ctx, Op, build, drain};
use super::plan::Plan;
use super::val::{GroupKey, Val};
use crate::error::Result;

/// Concatenates batches (compacting selections) into one.
fn concat_batches(bs: Vec<Batch>) -> Batch {
    let bs: Vec<Batch> = bs.into_iter().map(Batch::compact).collect();
    let width = bs.iter().map(|b| b.cols.len()).max().unwrap_or(0);
    let len = bs.iter().map(|b| b.len).sum();
    let cols = (0..width)
        .map(|s| {
            let parts: Vec<(Arc<Col>, usize)> = bs
                .iter()
                .map(|b| match &*b.col(s) {
                    Col::Const(v) => (Arc::new(Col::from_vals(vec![v.clone(); b.len])), b.len),
                    _ => (b.col(s), b.len),
                })
                .collect();
            Arc::new(Col::concat(&parts))
        })
        .collect();
    Batch::new(cols, len)
}

pub(crate) struct Apply {
    left: Box<dyn Op>,
    right: Plan,
    optional: bool,
    origin: usize,
    pending: VecDeque<Batch>,
}

impl Apply {
    pub(crate) fn new(left: Box<dyn Op>, right: Plan, optional: bool, origin: usize) -> Self {
        Self {
            left,
            right,
            optional,
            origin,
            pending: VecDeque::new(),
        }
    }
}

impl Op for Apply {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        loop {
            if let Some(b) = self.pending.pop_front() {
                return Ok(Some(b));
            }
            let Some(lb) = self.left.next(cx)? else {
                return Ok(None);
            };
            let lb = lb.compact();
            let n = lb.len;
            let lw = lb.cols.len();
            let mut arg = lb.clone();
            arg.set_col(
                self.origin,
                Col::Int((0..n as i64).collect(), vec![true; n]),
            );
            cx.args.borrow_mut().push(arg);
            let res = build(&self.right, cx).and_then(|mut op| drain(&mut *op, cx));
            cx.args.borrow_mut().pop();
            let rb = concat_batches(res?);
            cx.ctl.reserve(rb.approx_size())?;
            let origin_col = rb.col(self.origin);
            // Right rows grouped by the left row they came from.
            let mut by_left: Vec<Vec<u32>> = vec![Vec::new(); n];
            for r in 0..rb.len {
                if let Val::Int(i) = origin_col.get(r) {
                    by_left[i as usize].push(r as u32);
                }
            }
            let width = lw.max(rb.cols.len());
            let mut out_rows: Vec<Vec<Val>> = Vec::new();
            for (l, matches) in by_left.iter().enumerate() {
                if matches.is_empty() {
                    if self.optional {
                        let mut row = lb.row_vals(l, lw);
                        row.resize(width, Val::Null);
                        out_rows.push(row);
                    }
                } else {
                    for &r in matches {
                        out_rows.push(rb.row_vals(r as usize, width));
                    }
                }
            }
            cx.ctl.release(rb.approx_size());
            for chunk in out_rows.chunks(BATCH) {
                self.pending
                    .push_back(Batch::from_rows(width, chunk.to_vec()));
            }
        }
    }
}

pub(crate) struct Cartesian {
    left: Box<dyn Op>,
    right: Option<Box<dyn Op>>,
    split: usize,
    rbatch: Option<Batch>,
    pending: VecDeque<Batch>,
}

impl Cartesian {
    pub(crate) fn new(left: Box<dyn Op>, right: Box<dyn Op>, split: usize) -> Self {
        Self {
            left,
            right: Some(right),
            split,
            rbatch: None,
            pending: VecDeque::new(),
        }
    }
}

impl Op for Cartesian {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        if self.rbatch.is_none() {
            let mut r = self.right.take().expect("right side consumed once");
            let rb = concat_batches(drain(&mut *r, cx)?);
            cx.ctl.reserve(rb.approx_size())?;
            self.rbatch = Some(rb);
        }
        let rb = self.rbatch.as_ref().unwrap();
        if rb.len == 0 {
            return Ok(None);
        }
        loop {
            if let Some(b) = self.pending.pop_front() {
                return Ok(Some(b));
            }
            let Some(lb) = self.left.next(cx)? else {
                return Ok(None);
            };
            let lb = lb.compact();
            let width = lb.cols.len().max(rb.cols.len());
            let per = (8 * BATCH / rb.len).max(1);
            for lchunk in (0..lb.len as u32).collect::<Vec<_>>().chunks(per) {
                cx.ctl.check()?;
                let mut lidx = Vec::new();
                let mut ridx = Vec::new();
                for &l in lchunk {
                    for r in 0..rb.len as u32 {
                        lidx.push(l);
                        ridx.push(r);
                    }
                }
                let cols = (0..width)
                    .map(|s| {
                        let (src, idx) = if s < self.split {
                            (&lb, &lidx)
                        } else {
                            (rb, &ridx)
                        };
                        let c = src.col(s);
                        Arc::new(if matches!(*c, Col::Const(_)) {
                            (*c).clone()
                        } else {
                            c.gather(idx)
                        })
                    })
                    .collect();
                self.pending.push_back(Batch::new(cols, lidx.len()));
            }
        }
    }
}

pub(crate) struct HashJoin {
    left: Box<dyn Op>,
    right: Option<Box<dyn Op>>,
    split: usize,
    lkeys: Vec<super::eval::PExpr>,
    rkeys: Vec<super::eval::PExpr>,
    table: Option<(Batch, HashMap<GroupKey, Vec<u32>>)>,
}

impl HashJoin {
    pub(crate) fn new(
        left: Box<dyn Op>,
        right: Box<dyn Op>,
        split: usize,
        lkeys: Vec<super::eval::PExpr>,
        rkeys: Vec<super::eval::PExpr>,
    ) -> Self {
        Self {
            left,
            right: Some(right),
            split,
            lkeys,
            rkeys,
            table: None,
        }
    }
}

impl Op for HashJoin {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        let ev = cx.ev();
        if self.table.is_none() {
            let mut r = self.right.take().expect("right side consumed once");
            let rb = concat_batches(drain(&mut *r, cx)?);
            cx.ctl.reserve(rb.approx_size() + rb.len * 64)?;
            let rows: Vec<u32> = (0..rb.len as u32).collect();
            let kc = self
                .rkeys
                .iter()
                .map(|k| eval_col(k, &rb, &rows, &ev))
                .collect::<Result<Vec<_>>>()?;
            let mut map: HashMap<GroupKey, Vec<u32>> = HashMap::new();
            for i in 0..rb.len {
                let key: Vec<Val> = kc.iter().map(|c| c.get(i)).collect();
                if key.iter().any(Val::is_null) {
                    continue;
                }
                map.entry(GroupKey(key)).or_default().push(i as u32);
            }
            self.table = Some((rb, map));
        }
        let (rb, map) = self.table.as_ref().unwrap();
        while let Some(lb) = self.left.next(cx)? {
            let rows = lb.rows();
            let kc = self
                .lkeys
                .iter()
                .map(|k| eval_col(k, &lb, &rows, &ev))
                .collect::<Result<Vec<_>>>()?;
            let (mut lidx, mut ridx) = (Vec::new(), Vec::new());
            for (i, &l) in rows.iter().enumerate() {
                let key: Vec<Val> = kc.iter().map(|c| c.get(i)).collect();
                if key.iter().any(Val::is_null) {
                    continue;
                }
                if let Some(ms) = map.get(&GroupKey(key)) {
                    for &r in ms {
                        lidx.push(l);
                        ridx.push(r);
                    }
                }
            }
            if lidx.is_empty() {
                continue;
            }
            let width = lb.cols.len().max(rb.cols.len());
            let cols = (0..width)
                .map(|s| {
                    let (src, idx) = if s < self.split {
                        (&lb, &lidx)
                    } else {
                        (rb, &ridx)
                    };
                    let c = src.col(s);
                    Arc::new(if matches!(*c, Col::Const(_)) {
                        (*c).clone()
                    } else {
                        c.gather(idx)
                    })
                })
                .collect();
            return Ok(Some(Batch::new(cols, lidx.len())));
        }
        Ok(None)
    }
}

pub(crate) struct Union {
    pub inputs: Vec<Box<dyn Op>>,
    pub cur: usize,
}

impl Op for Union {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        while self.cur < self.inputs.len() {
            if let Some(b) = self.inputs[self.cur].next(cx)? {
                return Ok(Some(b));
            }
            self.cur += 1;
        }
        Ok(None)
    }
}
