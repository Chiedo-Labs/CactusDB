//! The catalog: names of labels, relationship types and property keys, mapped to dense ids.

use std::collections::HashMap;

/// Name interner: dense `u32` ids in first-use order.
#[derive(Debug, Default, Clone)]
pub(crate) struct Interner {
    names: Vec<String>,
    map: HashMap<String, u32>,
}

impl Interner {
    pub(crate) fn get(&self, name: &str) -> Option<u32> {
        self.map.get(name).copied()
    }

    /// Returns `(id, newly_created)`.
    pub(crate) fn intern(&mut self, name: &str) -> (u32, bool) {
        if let Some(&id) = self.map.get(name) {
            return (id, false);
        }
        let id = u32::try_from(self.names.len()).expect("catalog overflow");
        self.names.push(name.to_string());
        self.map.insert(name.to_string(), id);
        (id, true)
    }

    pub(crate) fn name(&self, id: u32) -> &str {
        &self.names[id as usize]
    }

    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    #[allow(dead_code)] // used by tests
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u32, &str)> {
        self.names
            .iter()
            .enumerate()
            .map(|(i, n)| (i as u32, n.as_str()))
    }
}

/// Labels, relationship types and property keys of one graph.
#[derive(Debug, Default, Clone)]
pub(crate) struct Catalog {
    pub(crate) labels: Interner,
    pub(crate) rel_types: Interner,
    pub(crate) prop_keys: Interner,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_dense_and_stable() {
        let mut c = Catalog::default();
        assert_eq!(c.labels.intern("Person"), (0, true));
        assert_eq!(c.labels.intern("City"), (1, true));
        assert_eq!(c.labels.intern("Person"), (0, false));
        assert_eq!(
            c.rel_types.intern("Person"),
            (0, true),
            "namespaces are independent"
        );
        assert_eq!(c.labels.name(1), "City");
        assert_eq!(c.labels.get("Nope"), None);
        assert_eq!(c.labels.iter().count(), 2);
    }
}
