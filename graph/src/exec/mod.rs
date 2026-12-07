//! Query execution: planning, expression evaluation, operators.

pub(crate) mod agg;
pub(crate) mod batch;
pub(crate) mod ctl;
pub(crate) mod eval;
pub(crate) mod funcs;
pub(crate) mod indexops;
pub(crate) mod join;
pub(crate) mod ops;
pub(crate) mod plan;
pub(crate) mod planner;
pub(crate) mod profile;
pub(crate) mod temporal_fns;
pub(crate) mod val;
pub(crate) mod write;
