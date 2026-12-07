//! Materializing operators: aggregation, distinct, sort (with top-k), skip/limit.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::batch::{BATCH, Batch, Col};
use super::eval::{BatchRow, PExpr, eval, eval_col};
use super::ops::{Ctx, Op};
use super::plan::{AggFn, AggSpec};
use super::val::{GroupKey, Val, order_cmp};
use crate::error::{Error, Result};
use crate::temporal::{Duration, Temporal};

#[derive(Default)]
struct Acc {
    count: i64,
    int_sum: i64,
    float_sum: f64,
    is_float: bool,
    dur: Option<Duration>,
    best: Option<Val>,
    vals: Vec<Val>,
    mean: f64,
    m2: f64,
    pct: Option<f64>,
    seen: Option<HashSet<GroupKey>>,
}

fn overflow() -> Error {
    Error::classified(
        "ArithmeticError",
        "IntegerOverflow: integer overflow in sum",
    )
}

impl Acc {
    fn add(&mut self, f: AggFn, v: Val) -> Result<()> {
        match f {
            AggFn::Count => self.count += 1,
            AggFn::Sum | AggFn::Avg => {
                self.count += 1;
                match v {
                    Val::Int(i) => {
                        if self.is_float {
                            self.float_sum += i as f64;
                        } else {
                            match self.int_sum.checked_add(i) {
                                Some(s) => self.int_sum = s,
                                None => return Err(overflow()),
                            }
                        }
                        self.float_sum += if self.is_float { 0.0 } else { i as f64 };
                    }
                    Val::Float(x) => {
                        if !self.is_float {
                            self.is_float = true;
                            self.float_sum = self.int_sum as f64;
                        }
                        self.float_sum += x;
                    }
                    Val::Temporal(t) => match &*t {
                        Temporal::Duration(d) => {
                            self.dur = Some(self.dur.map_or(*d, |a| a.add(*d)));
                        }
                        _ => return Err(type_err(f, &Val::Temporal(t))),
                    },
                    other => return Err(type_err(f, &other)),
                }
            }
            AggFn::Min | AggFn::Max => {
                let better = match &self.best {
                    None => true,
                    Some(b) => {
                        let o = order_cmp(&v, b);
                        if f == AggFn::Min {
                            o == Ordering::Less
                        } else {
                            o == Ordering::Greater
                        }
                    }
                };
                if better {
                    self.best = Some(v);
                }
            }
            AggFn::Collect => self.vals.push(v),
            AggFn::StDev | AggFn::StDevP => {
                let x = match v {
                    Val::Int(i) => i as f64,
                    Val::Float(x) => x,
                    other => return Err(type_err(f, &other)),
                };
                self.count += 1;
                let d = x - self.mean;
                self.mean += d / self.count as f64;
                self.m2 += d * (x - self.mean);
            }
            AggFn::PercentileCont | AggFn::PercentileDisc => match v {
                Val::Int(_) | Val::Float(_) => self.vals.push(v),
                other => return Err(type_err(f, &other)),
            },
        }
        Ok(())
    }

    fn finish(&self, f: AggFn) -> Result<Val> {
        Ok(match f {
            AggFn::Count => Val::Int(self.count),
            AggFn::Sum => {
                if let Some(d) = self.dur {
                    Val::temporal(Temporal::Duration(d))
                } else if self.is_float {
                    Val::Float(self.float_sum)
                } else {
                    Val::Int(self.int_sum)
                }
            }
            AggFn::Avg => {
                if self.count == 0 {
                    Val::Null
                } else if let Some(d) = self.dur {
                    Val::temporal(Temporal::Duration(d.mul(1.0 / self.count as f64)))
                } else if self.is_float {
                    Val::Float(self.float_sum / self.count as f64)
                } else {
                    Val::Float(self.int_sum as f64 / self.count as f64)
                }
            }
            AggFn::Min | AggFn::Max => self.best.clone().unwrap_or(Val::Null),
            AggFn::Collect => Val::list(self.vals.clone()),
            AggFn::StDev => {
                if self.count < 2 {
                    Val::Float(0.0)
                } else {
                    Val::Float((self.m2 / (self.count - 1) as f64).sqrt())
                }
            }
            AggFn::StDevP => {
                if self.count < 1 {
                    Val::Float(0.0)
                } else {
                    Val::Float((self.m2 / self.count as f64).sqrt())
                }
            }
            AggFn::PercentileCont | AggFn::PercentileDisc => {
                let p = self.pct.unwrap_or(0.5);
                if !(0.0..=1.0).contains(&p) {
                    return Err(Error::argument(
                        "NumberOutOfRange: percentile must be between 0.0 and 1.0",
                    ));
                }
                let mut xs: Vec<f64> = self
                    .vals
                    .iter()
                    .map(|v| match v {
                        Val::Int(i) => *i as f64,
                        Val::Float(x) => *x,
                        _ => f64::NAN,
                    })
                    .collect();
                if xs.is_empty() {
                    return Ok(Val::Null);
                }
                xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
                let n = xs.len();
                if f == AggFn::PercentileDisc {
                    let idx = if p == 0.0 {
                        0
                    } else {
                        ((p * n as f64).ceil() as usize)
                            .saturating_sub(1)
                            .min(n - 1)
                    };
                    // Return the original value (keeps integer type).
                    let target = xs[idx];
                    self.vals
                        .iter()
                        .find(|v| {
                            matches!(v, Val::Int(i) if *i as f64 == target)
                                || matches!(v, Val::Float(x) if *x == target)
                        })
                        .cloned()
                        .unwrap_or(Val::Float(target))
                } else {
                    let pos = p * (n - 1) as f64;
                    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
                    let frac = pos - lo as f64;
                    Val::Float(xs[lo] + (xs[hi] - xs[lo]) * frac)
                }
            }
        })
    }
}

fn type_err(f: AggFn, v: &Val) -> Error {
    Error::type_error(format!(
        "InvalidArgumentType: {f:?}() cannot aggregate a {}",
        v.type_name()
    ))
}

pub(crate) struct Aggregate {
    input: Box<dyn Op>,
    keys: Vec<PExpr>,
    aggs: Vec<AggSpec>,
    done: bool,
}

impl Aggregate {
    pub(crate) fn new(input: Box<dyn Op>, keys: Vec<PExpr>, aggs: Vec<AggSpec>) -> Self {
        Self {
            input,
            keys,
            aggs,
            done: false,
        }
    }
}

impl Op for Aggregate {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let ev = cx.ev();
        let mut index: HashMap<GroupKey, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Val>, Vec<Acc>)> = Vec::new();
        let new_accs = || -> Vec<Acc> {
            self.aggs
                .iter()
                .map(|a| Acc {
                    seen: a.distinct.then(HashSet::new),
                    ..Acc::default()
                })
                .collect()
        };
        while let Some(b) = self.input.next(cx)? {
            cx.ctl.check()?;
            let rows = b.rows();
            let key_cols = self
                .keys
                .iter()
                .map(|k| eval_col(k, &b, &rows, &ev))
                .collect::<Result<Vec<_>>>()?;
            let arg_cols = self
                .aggs
                .iter()
                .map(|a| {
                    a.arg
                        .as_ref()
                        .map(|e| eval_col(e, &b, &rows, &ev))
                        .transpose()
                })
                .collect::<Result<Vec<_>>>()?;
            for (i, row) in rows.iter().enumerate() {
                cx.ctl.tick()?;
                let key = GroupKey(key_cols.iter().map(|c| c.get(i)).collect());
                let gi = match index.get(&key) {
                    Some(&g) => g,
                    None => {
                        cx.ctl.reserve(
                            key.0.iter().map(Val::approx_size).sum::<usize>()
                                + 96 * self.aggs.len()
                                + 64,
                        )?;
                        groups.push((key.0.clone(), new_accs()));
                        index.insert(key, groups.len() - 1);
                        groups.len() - 1
                    }
                };
                for (j, spec) in self.aggs.iter().enumerate() {
                    let acc = &mut groups[gi].1[j];
                    let v = match &arg_cols[j] {
                        None => {
                            acc.count += 1;
                            continue;
                        }
                        Some(c) => c.get(i),
                    };
                    if v.is_null() {
                        continue;
                    }
                    if let Some(seen) = &mut acc.seen
                        && !seen.insert(GroupKey(vec![v.clone()]))
                    {
                        continue;
                    }
                    if acc.pct.is_none()
                        && let Some(e) = &spec.extra
                    {
                        acc.pct = match eval(
                            e,
                            &BatchRow {
                                b: &b,
                                row: *row as usize,
                            },
                            &ev,
                        )? {
                            Val::Int(x) => Some(x as f64),
                            Val::Float(x) => Some(x),
                            _ => None,
                        };
                    }
                    if matches!(
                        spec.func,
                        AggFn::Collect | AggFn::PercentileCont | AggFn::PercentileDisc
                    ) {
                        cx.ctl.reserve(v.approx_size())?;
                    }
                    acc.add(spec.func, v)?;
                }
            }
        }
        if groups.is_empty() && self.keys.is_empty() {
            groups.push((Vec::new(), new_accs()));
        }
        if groups.is_empty() {
            return Ok(None);
        }
        let width = self.keys.len() + self.aggs.len();
        let mut cols: Vec<Vec<Val>> = (0..width)
            .map(|_| Vec::with_capacity(groups.len()))
            .collect();
        for (keys, accs) in &groups {
            for (c, k) in cols.iter_mut().zip(keys) {
                c.push(k.clone());
            }
            for (j, spec) in self.aggs.iter().enumerate() {
                cols[self.keys.len() + j].push(accs[j].finish(spec.func)?);
            }
        }
        let len = groups.len();
        Ok(Some(Batch::new(
            cols.into_iter()
                .map(|c| Arc::new(Col::from_vals(c)))
                .collect(),
            len,
        )))
    }
}

pub(crate) struct Distinct {
    input: Box<dyn Op>,
    width: usize,
    seen: HashSet<GroupKey>,
}

impl Distinct {
    pub(crate) fn new(input: Box<dyn Op>, width: usize) -> Self {
        Self {
            input,
            width,
            seen: HashSet::new(),
        }
    }
}

impl Op for Distinct {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        while let Some(mut b) = self.input.next(cx)? {
            let mut keep = Vec::new();
            for r in b.rows() {
                cx.ctl.tick()?;
                let key = GroupKey(b.row_vals(r as usize, self.width));
                let size: usize = key.0.iter().map(Val::approx_size).sum::<usize>() + 48;
                if self.seen.insert(key) {
                    cx.ctl.reserve(size)?;
                    keep.push(r);
                }
            }
            if keep.is_empty() {
                continue;
            }
            b.sel = Some(keep);
            return Ok(Some(b));
        }
        Ok(None)
    }
}

fn count_arg(e: &PExpr, cx: &Ctx<'_>, what: &str) -> Result<u64> {
    let empty: Vec<Val> = Vec::new();
    match eval(e, &empty, &cx.ev())? {
        Val::Int(i) if i >= 0 => Ok(i as u64),
        Val::Int(_) => Err(Error::argument(format!(
            "NegativeIntegerArgument: {what} must be non-negative"
        ))),
        other => Err(Error::type_error(format!(
            "InvalidArgumentType: {what} must be an integer, was {}",
            other.type_name()
        ))),
    }
}

pub(crate) struct SkipLimit {
    input: Box<dyn Op>,
    skip: Option<PExpr>,
    limit: Option<PExpr>,
    state: Option<(u64, u64)>,
}

impl SkipLimit {
    pub(crate) fn new(input: Box<dyn Op>, skip: Option<PExpr>, limit: Option<PExpr>) -> Self {
        Self {
            input,
            skip,
            limit,
            state: None,
        }
    }
}

impl Op for SkipLimit {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        if self.state.is_none() {
            let s = self
                .skip
                .as_ref()
                .map(|e| count_arg(e, cx, "SKIP"))
                .transpose()?
                .unwrap_or(0);
            let l = self
                .limit
                .as_ref()
                .map(|e| count_arg(e, cx, "LIMIT"))
                .transpose()?
                .unwrap_or(u64::MAX);
            self.state = Some((s, l));
        }
        let (skip, limit) = self.state.as_mut().unwrap();
        loop {
            if *limit == 0 {
                return Ok(None);
            }
            let Some(mut b) = self.input.next(cx)? else {
                return Ok(None);
            };
            let mut rows = b.rows();
            let drop = (*skip as usize).min(rows.len());
            *skip -= drop as u64;
            rows.drain(..drop);
            if rows.len() as u64 > *limit {
                rows.truncate(*limit as usize);
            }
            *limit -= rows.len() as u64;
            if rows.is_empty() {
                continue;
            }
            b.sel = Some(rows);
            return Ok(Some(b));
        }
    }
}

pub(crate) struct Sort {
    input: Box<dyn Op>,
    keys: Vec<(PExpr, bool)>,
    top: Option<(Option<PExpr>, PExpr)>,
    out: Option<std::collections::VecDeque<Batch>>,
}

impl Sort {
    pub(crate) fn new(
        input: Box<dyn Op>,
        keys: Vec<(PExpr, bool)>,
        top: Option<(Option<PExpr>, PExpr)>,
    ) -> Self {
        Self {
            input,
            keys,
            top,
            out: None,
        }
    }

    fn cmp(&self, a: &[Val], b: &[Val]) -> Ordering {
        for (i, (_, desc)) in self.keys.iter().enumerate() {
            let o = order_cmp(&a[i], &b[i]);
            let o = if *desc { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }

    fn run(&mut self, cx: &Ctx<'_>) -> Result<std::collections::VecDeque<Batch>> {
        let ev = cx.ev();
        let top_n = match &self.top {
            Some((skip, limit)) => {
                let l = count_arg(limit, cx, "LIMIT")?;
                let s = skip
                    .as_ref()
                    .map(|e| count_arg(e, cx, "SKIP"))
                    .transpose()?
                    .unwrap_or(0);
                Some(l.saturating_add(s) as usize)
            }
            None => None,
        };
        if let Some(n) = top_n {
            // Top-k: keep only the best `n` rows (row-major) and prune when the buffer doubles.
            let mut buf: Vec<(Vec<Val>, Vec<Val>)> = Vec::new();
            let mut width = 0;
            let mut held = 0usize;
            while let Some(b) = self.input.next(cx)? {
                cx.ctl.check()?;
                width = width.max(b.cols.len());
                let rows = b.rows();
                let kc = self
                    .keys
                    .iter()
                    .map(|(k, _)| eval_col(k, &b, &rows, &ev))
                    .collect::<Result<Vec<_>>>()?;
                for (i, &r) in rows.iter().enumerate() {
                    let row = b.row_vals(r as usize, b.cols.len());
                    let sz: usize = row.iter().map(Val::approx_size).sum();
                    held += sz;
                    cx.ctl.reserve(sz)?;
                    buf.push((kc.iter().map(|c| c.get(i)).collect(), row));
                }
                if buf.len() > (2 * n).max(BATCH) {
                    buf.sort_by(|a, b| self.cmp(&a.0, &b.0));
                    buf.truncate(n);
                }
            }
            buf.sort_by(|a, b| self.cmp(&a.0, &b.0));
            buf.truncate(n);
            cx.ctl.release(held);
            let rows: Vec<Vec<Val>> = buf
                .into_iter()
                .map(|(_, r)| {
                    r.into_iter()
                        .chain(std::iter::repeat(Val::Null))
                        .take(width)
                        .collect()
                })
                .collect();
            return Ok(rows
                .chunks(BATCH)
                .map(|c| Batch::from_rows(width, c.to_vec()))
                .collect());
        }
        let mut batches: Vec<Batch> = Vec::new();
        let mut recs: Vec<(Vec<Val>, usize)> = Vec::new();
        let mut offset = 0usize;
        while let Some(b) = self.input.next(cx)? {
            cx.ctl.check()?;
            let b = b.compact();
            let rows: Vec<u32> = (0..b.len as u32).collect();
            let kc = self
                .keys
                .iter()
                .map(|(k, _)| eval_col(k, &b, &rows, &ev))
                .collect::<Result<Vec<_>>>()?;
            cx.ctl.reserve(b.approx_size() + b.len * 48)?;
            for i in 0..b.len {
                recs.push((kc.iter().map(|c| c.get(i)).collect(), offset + i));
            }
            offset += b.len;
            batches.push(b);
        }
        recs.sort_by(|a, b| self.cmp(&a.0, &b.0));
        let width = batches.iter().map(|b| b.cols.len()).max().unwrap_or(0);
        let cols: Vec<Arc<Col>> = (0..width)
            .map(|s| {
                let parts: Vec<(Arc<Col>, usize)> =
                    batches.iter().map(|b| (b.col(s), b.len)).collect();
                Arc::new(if parts.iter().all(|(c, _)| matches!(**c, Col::Const(_))) {
                    Col::concat(&parts)
                } else {
                    // Materialize constants so the concatenation has real rows.
                    let parts: Vec<(Arc<Col>, usize)> = parts
                        .into_iter()
                        .map(|(c, n)| match &*c {
                            Col::Const(v) => (Arc::new(Col::from_vals(vec![v.clone(); n])), n),
                            _ => (c, n),
                        })
                        .collect();
                    Col::concat(&parts)
                })
            })
            .collect();
        let big = Batch::new(cols, offset);
        let order: Vec<u32> = recs.iter().map(|r| r.1 as u32).collect();
        let mut out = std::collections::VecDeque::new();
        for chunk in order.chunks(BATCH) {
            let cols = big.cols.iter().map(|c| Arc::new(c.gather(chunk))).collect();
            out.push_back(Batch::new(cols, chunk.len()));
        }
        Ok(out)
    }
}

impl Op for Sort {
    fn next(&mut self, cx: &Ctx<'_>) -> Result<Option<Batch>> {
        if self.out.is_none() {
            let o = self.run(cx)?;
            self.out = Some(o);
        }
        Ok(self.out.as_mut().unwrap().pop_front())
    }
}
