mod callbacks;
mod constructors;
mod exceptions;
mod json;
mod microtasks;
mod object_readers;
mod properties;
mod strings;
mod symbols;

pub use callbacks::*;
pub use constructors::*;
pub use exceptions::*;
pub use json::*;
pub use microtasks::*;
pub use object_readers::*;
pub use properties::*;
pub use strings::*;
pub use symbols::*;

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use super::{
        get_own_property, get_own_static_property, indexed_callback_data, object_own_bool_property,
        object_own_number_property, object_own_property_as_array, object_own_property_as_object,
        object_own_static_number_property, object_own_static_string_property,
        object_own_string_property, set_static_property, v8str,
    };
    use moli_v8_test_util::ensure_v8;

    #[test]
    fn indexed_callback_data_returns_expected_item() {
        assert_eq!(
            indexed_callback_data(&["alpha", "beta"], 1, "test slots"),
            Some("beta")
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "callback data index 2 out of bounds for test slots")]
    fn indexed_callback_data_debug_panics_on_out_of_bounds_index() {
        let _ = indexed_callback_data(&["alpha"], 2, "test slots");
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn indexed_callback_data_returns_none_on_out_of_bounds_index() {
        assert_eq!(indexed_callback_data(&["alpha"], 2, "test slots"), None);
    }

    #[test]
    fn own_property_readers_ignore_prototype_properties() {
        ensure_v8();
        let mut isolate = v8::Isolate::new(v8::CreateParams::default());
        let scope = pin!(v8::HandleScope::new(&mut isolate));
        let scope = &mut scope.init();
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        let prototype = v8::Object::new(scope);
        let prototype_slot = v8::Number::new(scope, 99.0);
        set_static_property(scope, prototype, "__moliSlot", prototype_slot.into());
        let object = v8::Object::new(scope);
        let _ = object.set_prototype(scope, prototype.into());

        assert!(get_own_static_property(scope, object, "__moliSlot").is_none());
        assert!(get_own_property(scope, object, "__moliSlot").is_none());
        assert!(object_own_static_number_property(scope, object, "__moliSlot").is_none());

        let object_slot = v8::Number::new(scope, 7.0);
        set_static_property(scope, object, "__moliSlot", object_slot.into());
        assert_eq!(
            object_own_static_number_property(scope, object, "__moliSlot"),
            Some(7.0)
        );
        assert_eq!(
            get_own_property(scope, object, "__moliSlot")
                .and_then(|value| value.number_value(scope)),
            Some(7.0)
        );
        assert!(
            object
                .get(scope, v8str(scope, "__moliSlot").into())
                .is_some()
        );
    }

    #[test]
    fn own_dynamic_property_readers_are_typed_and_own_only() {
        ensure_v8();
        let mut isolate = v8::Isolate::new(v8::CreateParams::default());
        let scope = pin!(v8::HandleScope::new(&mut isolate));
        let scope = &mut scope.init();
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        let prototype = v8::Object::new(scope);
        let inherited_name = v8::String::new(scope, "inherited").unwrap();
        set_static_property(scope, prototype, "name", inherited_name.into());
        let object = v8::Object::new(scope);
        let _ = object.set_prototype(scope, prototype.into());

        assert_eq!(object_own_string_property(scope, object, "name"), None);
        assert_eq!(
            object_own_static_string_property(scope, object, "name"),
            None
        );
        assert_eq!(object_own_number_property(scope, object, "count"), None);
        assert_eq!(object_own_bool_property(scope, object, "enabled"), None);
        assert!(object_own_property_as_object(scope, object, "child").is_none());
        assert!(object_own_property_as_array(scope, object, "items").is_none());

        let name = v8::String::new(scope, "own").unwrap();
        set_static_property(scope, object, "name", name.into());
        let count = v8::Number::new(scope, 3.0);
        set_static_property(scope, object, "count", count.into());
        let enabled = v8::Boolean::new(scope, true);
        set_static_property(scope, object, "enabled", enabled.into());
        let child = v8::Object::new(scope);
        set_static_property(scope, object, "child", child.into());
        let items = v8::Array::new(scope, 0);
        set_static_property(scope, object, "items", items.into());

        assert_eq!(
            object_own_string_property(scope, object, "name"),
            Some("own".into())
        );
        assert_eq!(
            object_own_static_string_property(scope, object, "name"),
            Some("own".into())
        );
        assert_eq!(
            object_own_number_property(scope, object, "count"),
            Some(3.0)
        );
        assert_eq!(
            object_own_bool_property(scope, object, "enabled"),
            Some(true)
        );
        assert!(object_own_property_as_object(scope, object, "child").is_some());
        assert!(object_own_property_as_array(scope, object, "items").is_some());
    }

    #[test]
    fn private_key_caches_per_isolate_and_shares_across_contexts() {
        use super::{get_private_value, private_key, set_private_value};
        use crate::symbols::cached_private_key_count;

        ensure_v8();
        for _ in 0..2 {
            let mut isolate = v8::Isolate::new(v8::CreateParams::default());
            {
                let scope = pin!(v8::HandleScope::new(&mut isolate));
                let scope = &mut scope.init();
                let ctx_a = v8::Context::new(scope, Default::default());
                let ctx_b = v8::Context::new(scope, Default::default());

                let obj = {
                    let scope = &mut v8::ContextScope::new(scope, ctx_a);
                    let first = private_key(scope, "__moliCachedSlot").unwrap();
                    let second = private_key(scope, "__moliCachedSlot").unwrap();
                    assert_eq!(first, second);
                    assert_eq!(cached_private_key_count(scope), 1);

                    let obj = v8::Object::new(scope);
                    let num = v8::Number::new(scope, 42.0);
                    set_private_value(scope, obj, "__moliCachedSlot", num.into());
                    assert_eq!(cached_private_key_count(scope), 1);
                    v8::Global::new(scope, obj)
                };

                {
                    let scope = &mut v8::ContextScope::new(scope, ctx_b);
                    let local_obj = v8::Local::new(scope, &obj);
                    let value = get_private_value(scope, local_obj, "__moliCachedSlot")
                        .and_then(|v| v.number_value(scope));
                    assert_eq!(value, Some(42.0));
                    assert_eq!(cached_private_key_count(scope), 1);

                    let other = private_key(scope, "__moliOtherSlot").unwrap();
                    assert_ne!(other, private_key(scope, "__moliCachedSlot").unwrap());
                    assert_eq!(cached_private_key_count(scope), 2);
                }
            }
            // Isolate drop must cleanly release cached v8::Global<v8::Private> handles.
            drop(isolate);
        }
    }

    #[test]
    fn private_key_cache_cleans_up_before_snapshot_creator_blob() {
        use super::{get_private_value, set_private_value};

        ensure_v8();
        let mut creator = v8::Isolate::snapshot_creator(None, None);
        {
            let scope = pin!(v8::HandleScope::new(&mut creator));
            let scope = &mut scope.init();
            let context = v8::Context::new(scope, Default::default());
            {
                let scope = &mut v8::ContextScope::new(scope, context);
                let obj = v8::Object::new(scope);
                let val = v8::Number::new(scope, 7.0);
                set_private_value(scope, obj, "__moliSnapshotSlot", val.into());
                assert_eq!(
                    get_private_value(scope, obj, "__moliSnapshotSlot")
                        .and_then(|v| v.number_value(scope)),
                    Some(7.0)
                );
            }
            scope.set_default_context(context);
        }
        let blob = creator
            .create_blob(v8::FunctionCodeHandling::Clear)
            .expect("snapshot creator should create blob with cached private keys");
        assert!(!blob.is_empty());
    }
}
