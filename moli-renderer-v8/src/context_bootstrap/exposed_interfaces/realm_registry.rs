use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Result, anyhow};

use crate::util::{get_private_object, set_private_value};

use super::metadata::{InterfaceId, RealmKind};

const INTRINSIC_INTERFACE_OBJECTS_SLOT: &str = "__moliIntrinsicInterfaceObjects";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RealmInterfaceState {
    Uninitialized,
    Materializing,
    Finalizing,
    Ready,
    Failed,
}

pub(super) struct IntrinsicInterfaceRegistry {
    realm_kind: RealmKind,
    states: RefCell<Vec<RealmInterfaceState>>,
}

impl IntrinsicInterfaceRegistry {
    fn new(interface_count: usize, realm_kind: RealmKind) -> Self {
        Self {
            realm_kind,
            states: RefCell::new(vec![RealmInterfaceState::Uninitialized; interface_count]),
        }
    }

    pub(super) fn initialize_for_current_context(
        scope: &mut v8::PinScope<'_, '_>,
        interface_count: usize,
        realm_kind: RealmKind,
    ) -> Result<Rc<Self>> {
        let context = scope.get_current_context();
        if let Some(registry) = context.get_slot::<Self>() {
            if registry.states.borrow().len() != interface_count {
                return Err(anyhow!(
                    "realm interface registry size changed from {} to {interface_count}",
                    registry.states.borrow().len()
                ));
            }
            if registry.realm_kind != realm_kind {
                return Err(anyhow!(
                    "realm interface registry kind changed from {:?} to {realm_kind:?}",
                    registry.realm_kind
                ));
            }
            return Ok(registry);
        }
        let registry = Rc::new(Self::new(interface_count, realm_kind));
        if let Some(previous) = context.set_slot(registry.clone()) {
            if previous.states.borrow().len() != interface_count
                || previous.realm_kind != realm_kind
            {
                return Err(anyhow!(
                    "realm interface registry was concurrently initialized with incompatible metadata"
                ));
            }
            Ok(previous)
        } else {
            Ok(registry)
        }
    }

    pub(super) fn for_current_context(
        scope: &mut v8::PinScope<'_, '_>,
        interface_count: usize,
    ) -> Result<Rc<Self>> {
        let registry = scope
            .get_current_context()
            .get_slot::<Self>()
            .ok_or_else(|| anyhow!("realm interface registry is not initialized"))?;
        if registry.states.borrow().len() != interface_count {
            return Err(anyhow!(
                "realm interface registry size changed from {} to {interface_count}",
                registry.states.borrow().len()
            ));
        }
        Ok(registry)
    }

    pub(super) fn state(&self, id: InterfaceId) -> Option<RealmInterfaceState> {
        self.states.borrow().get(id.index()).copied()
    }

    pub(super) fn set_state(&self, id: InterfaceId, state: RealmInterfaceState) -> Result<()> {
        let interface_count = self.states.borrow().len();
        let mut states = self.states.borrow_mut();
        let slot = states.get_mut(id.index()).ok_or_else(|| {
            anyhow!(
                "interface state id {} is out of range for {interface_count} entries",
                id.index()
            )
        })?;
        *slot = state;
        Ok(())
    }

    fn interface_objects_array<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        create_with_len: Option<usize>,
    ) -> Option<v8::Local<'s, v8::Array>> {
        // Store per-realm interface objects on the Context's GC-traced extras
        // binding object rather than strong `v8::Global` handles inside
        // `ContextAnnex`. This breaks the `Context -> ContextAnnex -> Global ->
        // Object -> Context` GC cycle while keeping objects reachable after
        // `context.detach_global()` for as long as the Context itself stays alive.
        let extras = scope.get_current_context().get_extras_binding_object(scope);
        if let Some(existing) = get_private_object(scope, extras, INTRINSIC_INTERFACE_OBJECTS_SLOT)
            && let Ok(array) = v8::Local::<v8::Array>::try_from(existing)
        {
            return Some(array);
        }
        let len = create_with_len?;
        let array = v8::Array::new(scope, (len * 3) as i32);
        set_private_value(
            scope,
            extras,
            INTRINSIC_INTERFACE_OBJECTS_SLOT,
            array.into(),
        );
        Some(array)
    }

    pub(super) fn register_objects<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        id: InterfaceId,
        constructor: v8::Local<'s, v8::Object>,
        prototype: v8::Local<'s, v8::Object>,
        public_interface: v8::Local<'s, v8::Object>,
    ) -> Result<()> {
        let interface_count = self.states.borrow().len();
        if id.index() >= interface_count {
            return Err(anyhow!(
                "interface object id {} is out of range for {interface_count} entries",
                id.index()
            ));
        }
        let array = Self::interface_objects_array(scope, Some(interface_count))
            .expect("interface objects array should initialize on context extras object");
        let base = (id.index() * 3) as u32;
        if let Some(existing_constructor) = array
            .get_index(scope, base)
            .and_then(|v| v8::Local::<v8::Object>::try_from(v).ok())
            && let Some(existing_prototype) = array
                .get_index(scope, base + 1)
                .and_then(|v| v8::Local::<v8::Object>::try_from(v).ok())
            && let Some(existing_public_interface) = array
                .get_index(scope, base + 2)
                .and_then(|v| v8::Local::<v8::Object>::try_from(v).ok())
        {
            let same_constructor = existing_constructor.strict_equals(constructor.into());
            let same_prototype = existing_prototype.strict_equals(prototype.into());
            let same_public_interface =
                existing_public_interface.strict_equals(public_interface.into());
            if same_constructor && same_prototype && same_public_interface {
                return Ok(());
            }
            return Err(anyhow!(
                "interface objects for id {} were replaced after registration",
                id.index()
            ));
        }
        let _ = array.set_index(scope, base, constructor.into());
        let _ = array.set_index(scope, base + 1, prototype.into());
        let _ = array.set_index(scope, base + 2, public_interface.into());
        Ok(())
    }

    fn stored_object<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        id: InterfaceId,
        offset: u32,
    ) -> Option<v8::Local<'s, v8::Object>> {
        if id.index() >= self.states.borrow().len() {
            return None;
        }
        let array = Self::interface_objects_array(scope, None)?;
        let index = (id.index() * 3) as u32 + offset;
        array
            .get_index(scope, index)
            .and_then(|value| v8::Local::<v8::Object>::try_from(value).ok())
    }

    pub(super) fn constructor<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        id: InterfaceId,
    ) -> Option<v8::Local<'s, v8::Object>> {
        self.stored_object(scope, id, 0)
    }

    pub(super) fn prototype<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        id: InterfaceId,
    ) -> Option<v8::Local<'s, v8::Object>> {
        self.stored_object(scope, id, 1)
    }

    pub(super) fn public_interface<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        id: InterfaceId,
    ) -> Option<v8::Local<'s, v8::Object>> {
        self.stored_object(scope, id, 2)
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use super::*;

    #[test]
    fn set_state_updates_a_registered_interface() {
        let registry = IntrinsicInterfaceRegistry::new(1, RealmKind::Window);
        let id = InterfaceId::from_callback_data(0);

        registry
            .set_state(id, RealmInterfaceState::Ready)
            .expect("registered interface state should update");

        assert_eq!(registry.state(id), Some(RealmInterfaceState::Ready));
    }

    #[test]
    fn set_state_rejects_an_out_of_range_interface() {
        let registry = IntrinsicInterfaceRegistry::new(1, RealmKind::Window);
        let error = registry
            .set_state(
                InterfaceId::from_callback_data(1),
                RealmInterfaceState::Ready,
            )
            .expect_err("out-of-range interface state must fail");

        assert_eq!(
            error.to_string(),
            "interface state id 1 is out of range for 1 entries"
        );
    }

    #[test]
    fn realm_owned_interface_objects_survive_window_proxy_detachment() {
        crate::ensure_v8_for_test();
        let mut isolate = v8::Isolate::new(Default::default());
        let scope = pin!(v8::HandleScope::new(&mut isolate));
        let scope = &mut scope.init();
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let id = InterfaceId::from_callback_data(0);
        let registry = IntrinsicInterfaceRegistry::new(1, RealmKind::Window);
        let constructor = v8::Object::new(scope);
        let prototype = v8::Object::new(scope);
        let public_interface = v8::Object::new(scope);

        registry
            .register_objects(scope, id, constructor, prototype, public_interface)
            .expect("realm interface objects should register");
        context.detach_global();

        assert!(
            registry
                .constructor(scope, id)
                .expect("detached realm constructor")
                .strict_equals(constructor.into())
        );
        assert!(
            registry
                .prototype(scope, id)
                .expect("detached realm prototype")
                .strict_equals(prototype.into())
        );
        assert!(
            registry
                .public_interface(scope, id)
                .expect("detached realm public interface")
                .strict_equals(public_interface.into())
        );
    }

    #[test]
    fn realm_interface_registry_does_not_pin_context_against_gc() {
        use std::cell::Cell;

        struct ContextDropCounter(Rc<Cell<usize>>);
        impl Drop for ContextDropCounter {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        crate::ensure_v8_for_test();
        let dropped = Rc::new(Cell::new(0));
        let mut isolate = v8::Isolate::new(Default::default());
        const CONTEXT_COUNT: usize = 8;

        for _ in 0..CONTEXT_COUNT {
            let scope = pin!(v8::HandleScope::new(&mut isolate));
            let scope = &mut scope.init();
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let _ = context.set_slot(Rc::new(ContextDropCounter(Rc::clone(&dropped))));
            let registry = IntrinsicInterfaceRegistry::initialize_for_current_context(
                scope,
                4,
                RealmKind::Window,
            )
            .expect("registry should initialize");
            let id = InterfaceId::from_callback_data(0);
            let ctor = v8::Object::new(scope);
            let proto = v8::Object::new(scope);
            let public_iface = v8::Object::new(scope);
            registry
                .register_objects(scope, id, ctor, proto, public_iface)
                .expect("interface objects should register");
            context.detach_global();
        }

        for _ in 0..4 {
            isolate.low_memory_notification();
        }
        assert_eq!(
            dropped.get(),
            CONTEXT_COUNT,
            "contexts with IntrinsicInterfaceRegistry must be collected once unreachable"
        );
    }
}
