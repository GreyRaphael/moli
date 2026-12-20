use std::{cell::RefCell, collections::HashMap};

use crate::CssDirection;
use style::{Atom, LocalName, Namespace, values::AtomIdent};

pub(super) fn normalized_direction(value: &str) -> Option<CssDirection> {
    if value.eq_ignore_ascii_case("ltr") {
        Some(CssDirection::Ltr)
    } else if value.eq_ignore_ascii_case("rtl") {
        Some(CssDirection::Rtl)
    } else {
        None
    }
}

pub(super) fn lang_matches(actual: &str, expected: &str) -> bool {
    style::servo::selector_parser::extended_filtering(actual, expected)
}

#[derive(Debug, Default)]
pub(super) struct QueryAtomCache {
    atoms: RefCell<HashMap<String, Box<Atom>>>,
    atom_idents: RefCell<HashMap<String, Box<AtomIdent>>>,
    local_names: RefCell<HashMap<String, Box<LocalName>>>,
    namespaces: RefCell<HashMap<String, Box<Namespace>>>,
}

impl QueryAtomCache {
    pub(super) fn atom(&self, value: &str) -> &Atom {
        intern_cached(value, &self.atoms, |value| Atom::from(value))
    }

    pub(super) fn atom_ident(&self, value: &str) -> &AtomIdent {
        intern_cached(value, &self.atom_idents, |value| AtomIdent::from(value))
    }

    pub(super) fn local_name(&self, value: &str) -> &LocalName {
        intern_cached(value, &self.local_names, |value| LocalName::from(value))
    }

    pub(super) fn namespace(&self, value: &str) -> &Namespace {
        intern_cached(value, &self.namespaces, |value| Namespace::from(value))
    }

    #[cfg(test)]
    fn atom_len(&self) -> usize {
        self.atoms.borrow().len()
    }

    #[cfg(test)]
    fn atom_ident_len(&self) -> usize {
        self.atom_idents.borrow().len()
    }

    #[cfg(test)]
    fn local_name_len(&self) -> usize {
        self.local_names.borrow().len()
    }

    #[cfg(test)]
    fn namespace_len(&self) -> usize {
        self.namespaces.borrow().len()
    }
}

fn intern_cached<'cache, T, F>(
    value: &str,
    cache: &'cache RefCell<HashMap<String, Box<T>>>,
    make: F,
) -> &'cache T
where
    F: FnOnce(&str) -> T,
{
    let mut guard = cache.borrow_mut();
    let ptr = if let Some(existing) = guard.get(value) {
        &**existing as *const T
    } else {
        let entry = guard
            .entry(value.to_owned())
            .or_insert_with(|| Box::new(make(value)));
        &**entry as *const T
    };
    drop(guard);

    // SAFETY: QueryAtomCache never removes entries. A returned reference is
    // tied to &self, so the cache cannot be dropped while callers can still use
    // the reference. HashMap rehashing may move the Box values, but the heap
    // allocation containing T remains stable.
    unsafe { &*ptr }
}

#[cfg(test)]
mod tests {
    use super::QueryAtomCache;

    #[test]
    fn query_atom_cache_reuses_entries_without_global_interning() {
        let cache = QueryAtomCache::default();
        let first = cache.local_name("custom-one");
        let second = cache.local_name("custom-one");
        assert!(std::ptr::eq(first, second));
        assert_eq!(cache.local_name_len(), 1);

        let third = cache.local_name("custom-two");
        assert!(!std::ptr::eq(first, third));
        assert_eq!(cache.local_name_len(), 2);
    }

    #[test]
    fn query_atom_cache_hits_reuse_stable_pointers_across_all_caches_and_rehash() {
        let cache = QueryAtomCache::default();

        let atom_a = cache.atom("hero-id");
        let atom_b = cache.atom("hero-id");
        assert!(std::ptr::eq(atom_a, atom_b));
        assert_eq!(cache.atom_len(), 1);

        let ident_a = cache.atom_ident("card-primary");
        let ident_b = cache.atom_ident("card-primary");
        assert!(std::ptr::eq(ident_a, ident_b));
        assert_eq!(cache.atom_ident_len(), 1);

        let ns_a = cache.namespace("http://www.w3.org/1999/xhtml");
        let ns_b = cache.namespace("http://www.w3.org/1999/xhtml");
        assert!(std::ptr::eq(ns_a, ns_b));
        assert_eq!(cache.namespace_len(), 1);

        let pinned = cache.local_name("pinned-tag");
        for index in 0..128 {
            let name = format!("dynamic-tag-{index}");
            let inserted = cache.local_name(&name);
            let cached = cache.local_name(&name);
            assert!(std::ptr::eq(inserted, cached));
        }
        assert_eq!(cache.local_name_len(), 129);
        assert!(std::ptr::eq(pinned, cache.local_name("pinned-tag")));
        assert_eq!(pinned.as_ref(), "pinned-tag");
    }
}
