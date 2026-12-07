//! A small type lattice for a dynamically typed language.
//!
//! A [`Ty`] is the *set of runtime types an expression might have* (a bit mask), plus, for lists,
//! the set of types its elements might have. `NULL` is a member of every type in Cypher, so it is
//! ignored when checking compatibility: an expression only fails type-checking when *none* of its
//! possible types is acceptable.

#![allow(dead_code)]

/// Bit mask of possible runtime types.
pub(crate) type Mask = u16;

pub(crate) const NULL: Mask = 1;
pub(crate) const BOOL: Mask = 1 << 1;
pub(crate) const INT: Mask = 1 << 2;
pub(crate) const FLOAT: Mask = 1 << 3;
pub(crate) const STR: Mask = 1 << 4;
pub(crate) const LIST: Mask = 1 << 5;
pub(crate) const MAP: Mask = 1 << 6;
pub(crate) const NODE: Mask = 1 << 7;
pub(crate) const REL: Mask = 1 << 8;
pub(crate) const PATH: Mask = 1 << 9;
/// Dates, times, date-times and durations.
pub(crate) const TEMPORAL: Mask = 1 << 10;
pub(crate) const POINT: Mask = 1 << 11;

pub(crate) const NUM: Mask = INT | FLOAT;
pub(crate) const ANY: Mask = (1 << 12) - 1;
/// Things that have properties.
pub(crate) const HAS_PROPS: Mask = MAP | NODE | REL | TEMPORAL | POINT;

/// An inferred type: possible runtime types and, for lists, the possible element types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ty {
    pub mask: Mask,
    pub elem: Mask,
}

impl Ty {
    pub(crate) const ANY: Ty = Ty {
        mask: ANY,
        elem: ANY,
    };

    pub(crate) const fn of(mask: Mask) -> Ty {
        Ty { mask, elem: ANY }
    }

    pub(crate) const fn list_of(elem: Mask) -> Ty {
        Ty { mask: LIST, elem }
    }

    /// `NULL` is acceptable everywhere, so only the non-null part is compared.
    pub(crate) fn fits(self, accepted: Mask) -> bool {
        let m = self.mask & !NULL;
        m == 0 || m & accepted != 0
    }

    pub(crate) fn union(self, other: Ty) -> Ty {
        Ty {
            mask: self.mask | other.mask,
            elem: if self.mask & LIST != 0 && other.mask & LIST != 0 {
                self.elem | other.elem
            } else if self.mask & LIST != 0 {
                self.elem
            } else if other.mask & LIST != 0 {
                other.elem
            } else {
                ANY
            },
        }
    }

    pub(crate) fn element(self) -> Ty {
        if self.mask & LIST != 0 {
            Ty::of(self.elem)
        } else {
            Ty::ANY
        }
    }

    pub(crate) fn nullable(self) -> Ty {
        Ty {
            mask: self.mask | NULL,
            elem: self.elem,
        }
    }
}

/// Human-readable name of a mask for messages.
pub(crate) fn describe(mask: Mask) -> String {
    let names = [
        (BOOL, "Boolean"),
        (INT, "Integer"),
        (FLOAT, "Float"),
        (STR, "String"),
        (LIST, "List"),
        (MAP, "Map"),
        (NODE, "Node"),
        (REL, "Relationship"),
        (PATH, "Path"),
        (TEMPORAL, "temporal value"),
        (POINT, "Point"),
    ];
    let m = mask & !NULL;
    if m & ANY == ANY & !NULL {
        return "any value".to_string();
    }
    let v: Vec<&str> = names
        .iter()
        .filter(|(b, _)| m & b != 0)
        .map(|(_, n)| *n)
        .collect();
    match v.len() {
        0 => "null".to_string(),
        1 => v[0].to_string(),
        _ => {
            let (last, init) = v.split_last().expect("non-empty");
            format!("{} or {last}", init.join(", "))
        }
    }
}
