use std::{cell::RefCell, collections::HashMap, rc::Rc};

use v8::{Global, Local, Object, PinScope, Private, PropertyAttribute, Symbol};

use crate::strings::{v8_string, v8str};

#[derive(Default)]
struct PrivateKeyCache {
    store: Rc<RefCell<HashMap<Box<str>, Global<Private>>>>,
}

impl PrivateKeyCache {
    fn clone_store(&self) -> Rc<RefCell<HashMap<Box<str>, Global<Private>>>> {
        Rc::clone(&self.store)
    }
}

pub fn define_symbol_to_string_tag(
    scope: &mut PinScope<'_, '_>,
    object: Local<'_, Object>,
    tag: &str,
    attributes: PropertyAttribute,
) {
    let Some(tag) = v8_string(scope, tag) else {
        return;
    };
    let _ = object.define_own_property(
        scope,
        Symbol::get_to_string_tag(scope).into(),
        tag.into(),
        attributes,
    );
}

pub fn define_static_symbol_to_string_tag(
    scope: &mut PinScope<'_, '_>,
    object: Local<'_, Object>,
    tag: &'static str,
    attributes: PropertyAttribute,
) {
    let _ = object.define_own_property(
        scope,
        Symbol::get_to_string_tag(scope).into(),
        v8str(scope, tag).into(),
        attributes,
    );
}

pub fn set_symbol_to_string_tag(
    scope: &mut PinScope<'_, '_>,
    object: Local<'_, Object>,
    tag: &str,
) {
    define_symbol_to_string_tag(scope, object, tag, PropertyAttribute::DONT_ENUM);
}

pub fn private_key<'s>(scope: &mut PinScope<'s, '_>, name: &str) -> Option<Local<'s, Private>> {
    // V8 named API private symbols are isolate-wide, not context-local. Cache
    // each resolved `v8::Private` in an Isolate slot so repeated lookups avoid
    // allocating a `v8::String` and calling `Private::for_api`. Isolate slots
    // are dropped before `v8::Isolate` disposal and `SnapshotCreator::create_blob`.
    if let Some(store) = scope
        .get_slot::<PrivateKeyCache>()
        .map(PrivateKeyCache::clone_store)
    {
        if let Some(existing) = store.borrow().get(name) {
            return Some(Local::new(scope, existing));
        }
        let v8_name = v8_string(scope, name)?;
        let key = Private::for_api(scope, Some(v8_name));
        let global = Global::new(scope, key);
        store.borrow_mut().insert(Box::from(name), global);
        return Some(key);
    }

    let v8_name = v8_string(scope, name)?;
    let key = Private::for_api(scope, Some(v8_name));
    let cache = PrivateKeyCache::default();
    let global = Global::new(scope, key);
    cache.store.borrow_mut().insert(Box::from(name), global);
    scope.set_slot(cache);
    Some(key)
}

#[cfg(test)]
pub(crate) fn cached_private_key_count(isolate: &v8::Isolate) -> usize {
    isolate
        .get_slot::<PrivateKeyCache>()
        .map_or(0, |cache| cache.store.borrow().len())
}

pub fn set_private_value(
    scope: &mut PinScope<'_, '_>,
    object: Local<'_, Object>,
    slot: &str,
    value: Local<'_, v8::Value>,
) {
    let Some(key) = private_key(scope, slot) else {
        return;
    };
    let _ = object.set_private(scope, key, value);
}

pub fn get_private_value<'s>(
    scope: &mut PinScope<'s, '_>,
    object: Local<'_, Object>,
    slot: &str,
) -> Option<Local<'s, v8::Value>> {
    let key = private_key(scope, slot)?;
    let value = object.get_private(scope, key)?;
    if value.is_undefined() {
        None
    } else {
        Some(value)
    }
}

pub fn get_private_object<'s>(
    scope: &mut PinScope<'s, '_>,
    object: Local<'_, Object>,
    slot: &str,
) -> Option<Local<'s, Object>> {
    get_private_value(scope, object, slot).and_then(|value| Local::<Object>::try_from(value).ok())
}
