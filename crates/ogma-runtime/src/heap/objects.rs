//! Shared ECMAScript object, array, function and lexical-environment semantics.
//!
//! This backend-neutral layer is consumed by interpreter and native backends.
//! M1 implements ordinary data properties, string atoms, prototypes, sparse
//! arrays, function closures and lexical binding cells. Accessors, Symbols,
//! Proxy, classes and primitive boxing are intentionally not claimed.

use std::collections::BinaryHeap;
use std::marker::PhantomData;
use std::rc::Rc;

use crate::value::{Value, ValueRepr, ValueType};

use super::{CellKind, GcRef, Heap, HeapError, HostHandle, release_vec_capacity, reserve_vec};

/// Stable function-table identity. It is metadata, never a code pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FunctionId(
    /// Numeric identity in the backend-owned function table.
    pub u32,
);
/// Opaque identity of one registered host function.
///
/// A token is not a callback pointer and does not authorize dispatch by itself.
/// The owning host registry must revalidate its registry identity, slot
/// generation and ABI version every time the function is invoked.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostFunctionToken {
    registry_id: u64,
    slot_index: u32,
    slot_generation: u32,
    abi_major: u16,
    abi_minor: u16,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl std::fmt::Debug for HostFunctionToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HostFunctionToken(<opaque>)")
    }
}

impl HostFunctionToken {
    /// Constructs an opaque token from registry-issued identity fields.
    ///
    /// Construction does not register or authorize a callback. A host
    /// dispatcher must validate the complete token against its live registry.
    #[must_use]
    pub const fn new(
        registry_id: u64,
        slot_index: u32,
        slot_generation: u32,
        abi_major: u16,
        abi_minor: u16,
    ) -> Self {
        Self {
            registry_id,
            slot_index,
            slot_generation,
            abi_major,
            abi_minor,
            _thread_affinity: PhantomData,
        }
    }

    /// Returns the owning registry identity.
    #[must_use]
    pub const fn registry_id(self) -> u64 {
        self.registry_id
    }

    /// Returns the zero-based registry slot index.
    #[must_use]
    pub const fn slot_index(self) -> u32 {
        self.slot_index
    }

    /// Returns the registry slot generation.
    #[must_use]
    pub const fn slot_generation(self) -> u32 {
        self.slot_generation
    }

    /// Returns the ABI major version captured by this token.
    #[must_use]
    pub const fn abi_major(self) -> u16 {
        self.abi_major
    }

    /// Returns the minimum ABI minor version captured by this token.
    #[must_use]
    pub const fn abi_minor(self) -> u16 {
        self.abi_minor
    }
}

/// Stable lexical binding identity within a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BindingId(
    /// Numeric identity in the function's lexical environment.
    pub u32,
);

/// Opaque interned string property key owned by one Runtime.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PropertyKey {
    heap_id: u64,
    index: u32,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl std::fmt::Debug for PropertyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PropertyKey(<atom>)")
    }
}

/// Partial data descriptor. Accessor descriptors are outside this M1 model.
#[derive(Clone, Copy, Debug, Default)]
pub struct PropertyDescriptor {
    /// Optional data value.
    pub value: Option<Value>,
    /// Optional writable flag.
    pub writable: Option<bool>,
    /// Optional enumerable flag.
    pub enumerable: Option<bool>,
    /// Optional configurable flag.
    pub configurable: Option<bool>,
}

impl PropertyDescriptor {
    /// Constructs a complete data descriptor.
    #[must_use]
    pub const fn data(value: Value, writable: bool, enumerable: bool, configurable: bool) -> Self {
        Self {
            value: Some(value),
            writable: Some(writable),
            enumerable: Some(enumerable),
            configurable: Some(configurable),
        }
    }

    /// Constructs a value-only descriptor update.
    #[must_use]
    pub const fn value(value: Value) -> Self {
        Self {
            value: Some(value),
            writable: None,
            enumerable: None,
            configurable: None,
        }
    }
}

/// Fully materialized own data descriptor.
#[derive(Clone, Copy, Debug)]
pub struct CompletePropertyDescriptor {
    /// Property value.
    pub value: Value,
    /// Whether assignment may change the value.
    pub writable: bool,
    /// Whether the key is enumerable.
    pub enumerable: bool,
    /// Whether the property may be reconfigured or deleted.
    pub configurable: bool,
}

/// Opaque GC-managed lexical environment. It is not a JavaScript Value.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct LexicalEnvironment {
    pub(super) reference: GcRef,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl std::fmt::Debug for LexicalEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LexicalEnvironment(<opaque>)")
    }
}

/// Binding state when a lexical environment is created.
#[derive(Clone, Copy, Debug)]
pub struct BindingDefinition {
    /// Stable binding identity.
    pub id: BindingId,
    /// Whether the binding is mutable.
    pub mutable: bool,
    /// Initial value. None means uninitialized (TDZ).
    pub initial_value: Option<Value>,
}

impl BindingDefinition {
    /// Creates an initialized mutable binding.
    #[must_use]
    pub const fn mutable(id: BindingId, value: Value) -> Self {
        Self {
            id,
            mutable: true,
            initial_value: Some(value),
        }
    }

    /// Creates a binding in TDZ.
    #[must_use]
    pub const fn uninitialized(id: BindingId, mutable: bool) -> Self {
        Self {
            id,
            mutable,
            initial_value: None,
        }
    }

    /// Creates an initialized immutable binding.
    #[must_use]
    pub const fn immutable(id: BindingId, value: Value) -> Self {
        Self {
            id,
            mutable: false,
            initial_value: Some(value),
        }
    }
}

/// Closure capture storage contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// Share an enclosing mutable binding cell.
    Cell,
    /// Copy an initialized immutable value.
    Value,
}

/// One captured lexical binding, mapped to a closure-local alias.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureDefinition {
    /// Binding in the enclosing environment.
    pub source: BindingId,
    /// Binding alias in the closure environment.
    pub alias: BindingId,
    /// Shared cell or copied value.
    pub mode: CaptureMode,
}

/// Static function metadata required to create a closure and prepare calls.
#[derive(Clone, Debug)]
pub struct FunctionDefinition {
    /// Stable function-table identity.
    pub id: FunctionId,
    /// Mutable formal parameters in source order.
    pub parameters: Vec<BindingDefinition>,
    /// Local bindings created for every activation.
    pub locals: Vec<BindingDefinition>,
    /// Explicit outer bindings imported into the closure.
    pub captures: Vec<CaptureDefinition>,
    /// Ordinary or lexical-receiver function.
    pub kind: FunctionKind,
    /// Ordinary strict functions preserve the supplied receiver.
    pub strict: bool,
}

/// Function receiver behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FunctionKind {
    /// Ordinary function with call-site receiver.
    Ordinary,
    /// Arrow function with creation-time lexical receiver.
    Arrow,
}

/// Rooted function activation returned to a backend dispatcher.
///
/// The dispatcher must call leave_function_call on both normal and abrupt exit.
#[derive(Clone, Copy, Debug)]
pub struct CallActivation {
    frame: super::FrameToken,
    environment: LexicalEnvironment,
    function_id: FunctionId,
    this_value: Value,
}

impl CallActivation {
    /// Function-table identity to dispatch.
    #[must_use]
    pub const fn function_id(self) -> FunctionId {
        self.function_id
    }

    /// Activation lexical environment.
    #[must_use]
    pub const fn environment(self) -> LexicalEnvironment {
        self.environment
    }

    /// Receiver visible to the function body.
    #[must_use]
    pub const fn this_value(self) -> Value {
        self.this_value
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OwnProperty {
    pub(super) key: u32,
    pub(super) descriptor: PropertyDescriptorData,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PropertyDescriptorData {
    pub(super) value: Value,
    pub(super) writable: bool,
    pub(super) enumerable: bool,
    pub(super) configurable: bool,
}

#[derive(Debug)]
pub(super) struct ObjectData {
    pub(super) prototype: Option<GcRef>,
    pub(super) properties: Vec<OwnProperty>,
    pub(super) extensible: bool,
}

impl ObjectData {
    pub(super) fn new() -> Self {
        Self {
            prototype: None,
            properties: Vec::new(),
            extensible: true,
        }
    }
}

/// Maximum array index kept in the directly indexed dense element vector.
pub(super) const DENSE_ARRAY_LIMIT: u32 = 1024;

#[derive(Clone, Copy, Debug)]
pub(super) struct SparseArrayElement {
    pub(super) index: u32,
    pub(super) descriptor: PropertyDescriptorData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnPropertyLocation {
    ObjectProperty(usize),
    DenseArrayElement(usize),
    SparseArrayElement(usize),
}

#[derive(Debug)]
pub(super) struct ArrayData {
    pub(super) object: ObjectData,
    /// Packed/holey low indices. An empty slot represents an absent own property.
    pub(super) elements: Vec<Option<PropertyDescriptorData>>,
    /// Sorted dictionary-like storage for canonical indices outside the dense range.
    pub(super) sparse_elements: Vec<SparseArrayElement>,
    pub(super) length: u32,
    pub(super) length_writable: bool,
}

impl ArrayData {
    pub(super) fn new() -> Self {
        Self {
            object: ObjectData::new(),
            elements: Vec::new(),
            sparse_elements: Vec::new(),
            length: 0,
            length_writable: true,
        }
    }
}

#[derive(Debug)]
pub(super) struct EnvironmentData {
    pub(super) parent: Option<GcRef>,
    pub(super) bindings: Vec<EnvironmentBinding>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EnvironmentBinding {
    pub(super) id: BindingId,
    pub(super) storage: BindingStorage,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum BindingStorage {
    Cell(GcRef),
    Value {
        value: Value,
        initialized: bool,
    },
    /// Read-only live alias to another lexical binding (for ESM imports).
    Alias {
        environment: GcRef,
        binding: BindingId,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct BindingCellData {
    pub(super) value: Value,
    pub(super) mutable: bool,
    pub(super) initialized: bool,
}

#[derive(Debug)]
pub(super) struct FunctionData {
    pub(super) object: ObjectData,
    pub(super) id: Option<FunctionId>,
    pub(super) closure_environment: Option<GcRef>,
    pub(super) kind: FunctionKind,
    /// Whether this Function object supports ECMAScript construction.
    ///
    /// Module Program closures are internal execution entrypoints, not JavaScript
    /// constructors, even though they reuse the ordinary call receiver semantics.
    pub(super) constructable: bool,
    pub(super) strict: bool,
    pub(super) lexical_this: Value,
    pub(super) host_function: Option<HostFunctionToken>,
}

impl FunctionData {
    pub(super) fn unbound() -> Self {
        Self {
            object: ObjectData::new(),
            id: None,
            closure_environment: None,
            kind: FunctionKind::Ordinary,
            constructable: false,
            strict: true,
            lexical_this: Value::undefined(),
            host_function: None,
        }
    }

    pub(super) fn closure(
        id: FunctionId,
        environment: GcRef,
        kind: FunctionKind,
        constructable: bool,
        strict: bool,
        lexical_this: Value,
    ) -> Self {
        Self {
            object: ObjectData::new(),
            id: Some(id),
            closure_environment: Some(environment),
            kind,
            constructable,
            strict,
            lexical_this,
            host_function: None,
        }
    }

    /// Creates an internal module Program entrypoint. It is callable by the
    /// interpreter but is never exposed as a JavaScript constructor.
    pub(super) fn module_program(id: FunctionId, environment: GcRef, strict: bool) -> Self {
        Self {
            object: ObjectData::new(),
            id: Some(id),
            closure_environment: Some(environment),
            kind: FunctionKind::Ordinary,
            constructable: false,
            strict,
            lexical_this: Value::undefined(),
            host_function: None,
        }
    }

    pub(super) fn host(token: HostFunctionToken) -> Self {
        Self {
            object: ObjectData::new(),
            id: None,
            closure_environment: None,
            kind: FunctionKind::Ordinary,
            constructable: true,
            strict: true,
            lexical_this: Value::undefined(),
            host_function: Some(token),
        }
    }
}

impl Heap {
    /// Initializes the own prototype object required by ordinary constructable
    /// functions, including their default prototype.constructor back-reference.
    ///
    /// Both objects are rooted while allocation/property storage is prepared. The
    /// resulting bidirectional edge is intentional: the Function owns its default
    /// prototype and the prototype points back to the Function.
    fn initialize_default_function_prototype(&mut self, function: Value) -> Result<(), HeapError> {
        let scope = self.open_scope()?;
        let result = (|| {
            self.scope_root(scope, function)?;
            let prototype = self.allocate_object()?;
            self.scope_root(scope, prototype)?;
            let prototype_key = self.intern_property_key("prototype")?;
            let constructor_key = self.intern_property_key("constructor")?;
            if !self.define_own_property(
                function,
                prototype_key,
                PropertyDescriptor::data(prototype, true, false, false),
            )? {
                return Err(HeapError::ReadOnlyProperty);
            }
            if !self.define_own_property(
                prototype,
                constructor_key,
                PropertyDescriptor::data(function, true, false, true),
            )? {
                return Err(HeapError::ReadOnlyProperty);
            }
            Ok(())
        })();
        let cleanup = self.close_scope(scope);
        match (result, cleanup) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
        }
    }

    /// Creates a GC-managed JavaScript Function value for a registered host callback.
    ///
    /// The function is immediately promoted to a persistent Runtime root so the
    /// returned host handle remains valid across subsequent allocations/collections.
    pub fn create_host_function(
        &mut self,
        token: HostFunctionToken,
    ) -> Result<HostHandle, HeapError> {
        let scope = self.open_scope()?;
        let result = (|| {
            let function = self.allocate_cell_with_retry(|| {
                CellKind::Function(Box::new(FunctionData::host(token)))
            })?;
            let value = Value::from_function(function);
            self.scope_root(scope, value)?;
            self.initialize_default_function_prototype(value)?;
            self.retain_host_value(value)
        })();
        let cleanup = self.close_scope(scope);
        match (result, cleanup) {
            (Ok(handle), Ok(())) => Ok(handle),
            (Err(error), _) => Err(error),
            (Ok(handle), Err(error)) => {
                let _ = self.release_host_handle(handle);
                Err(error)
            }
        }
    }

    /// Returns the registry token when a Function value represents a host callback.
    pub fn host_function_token(
        &self,
        function: Value,
    ) -> Result<Option<HostFunctionToken>, HeapError> {
        let index = self.function_index(function)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(data) => Ok(data.host_function),
            _ => Err(HeapError::NotCallable),
        }
    }

    /// Interns UTF-8 text as an ECMAScript property-key atom.
    pub fn intern_property_key(&mut self, text: &str) -> Result<PropertyKey, HeapError> {
        if let Some(index) = self
            .atoms
            .iter()
            .position(|entry| entry.iter().copied().eq(text.encode_utf16()))
        {
            return Ok(self.property_key_for_index(
                u32::try_from(index).map_err(|_| HeapError::HeapCapacityExceeded)?,
            ));
        }
        if self.atoms.len() >= u32::MAX as usize {
            return Err(HeapError::HeapCapacityExceeded);
        }
        let unit_count = text.encode_utf16().count();
        let mut atom = Vec::new();
        reserve_vec(&mut self.budget, &mut atom, unit_count)?;
        atom.extend(text.encode_utf16());
        if let Err(error) = reserve_vec(&mut self.budget, &mut self.atoms, 1) {
            release_vec_capacity(&mut self.budget, &atom)?;
            return Err(error);
        }
        let index = u32::try_from(self.atoms.len()).map_err(|_| HeapError::HeapCapacityExceeded)?;
        self.atoms.push(atom);
        Ok(self.property_key_for_index(index))
    }

    /// Interns UTF-16 key units without replacing lone surrogates.
    pub fn intern_property_key_utf16(&mut self, units: &[u16]) -> Result<PropertyKey, HeapError> {
        if let Some(index) = self
            .atoms
            .iter()
            .position(|entry| entry.as_slice() == units)
        {
            return Ok(self.property_key_for_index(
                u32::try_from(index).map_err(|_| HeapError::HeapCapacityExceeded)?,
            ));
        }
        if self.atoms.len() >= u32::MAX as usize {
            return Err(HeapError::HeapCapacityExceeded);
        }
        let mut atom = Vec::new();
        reserve_vec(&mut self.budget, &mut atom, units.len())?;
        atom.extend_from_slice(units);
        if let Err(error) = reserve_vec(&mut self.budget, &mut self.atoms, 1) {
            release_vec_capacity(&mut self.budget, &atom)?;
            return Err(error);
        }
        let index = u32::try_from(self.atoms.len()).map_err(|_| HeapError::HeapCapacityExceeded)?;
        self.atoms.push(atom);
        Ok(self.property_key_for_index(index))
    }

    /// Returns the UTF-16 units for a key owned by this heap.
    pub fn property_key_utf16(&self, key: PropertyKey) -> Result<&[u16], HeapError> {
        let index = self.validate_property_key(key)?;
        Ok(&self.atoms[index])
    }

    /// Performs primitive ToPropertyKey conversion for M1 values.
    ///
    /// Object-to-primitive conversion is deliberately rejected until the
    /// observable coercion hooks exist. Symbols are not in the M1 Value model.
    pub fn to_property_key(&mut self, value: Value) -> Result<PropertyKey, HeapError> {
        self.validate_value(value)?;
        match value.repr() {
            ValueRepr::String(reference) => self.intern_string_property_key(reference),
            ValueRepr::Undefined => self.intern_property_key("undefined"),
            ValueRepr::Null => self.intern_property_key("null"),
            ValueRepr::Boolean(false) => self.intern_property_key("false"),
            ValueRepr::Boolean(true) => self.intern_property_key("true"),
            ValueRepr::Number(number) => {
                self.intern_property_key(&number_to_property_string(number))
            }
            ValueRepr::Object(_) | ValueRepr::Function(_) => Err(HeapError::UnsupportedCoercion),
        }
    }

    /// Allocates an array with length zero, writable length and sparse elements.
    pub fn allocate_array(&mut self) -> Result<Value, HeapError> {
        let reference =
            self.allocate_cell_with_retry(|| CellKind::Array(Box::new(ArrayData::new())))?;
        Ok(Value::from_object(reference))
    }

    /// Returns an array's current length.
    pub fn array_length(&self, array: Value) -> Result<u32, HeapError> {
        let index = self.array_index(array)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(data) => Ok(data.length),
            _ => Err(HeapError::InvalidObjectKind),
        }
    }

    /// Reads an indexed Array element without materializing a decimal property key
    /// when the element is present in the managed dense or sparse element storage.
    ///
    /// Missing elements use the ordinary property path so prototype lookup remains
    /// observable. The maximum uint32 value is not an ECMAScript array index.
    pub fn read_array_element(&mut self, array: Value, index: u32) -> Result<Value, HeapError> {
        let object_index = self.array_index(array)?;
        self.read_array_element_at(object_index, array, index)
    }

    /// Writes an indexed Array element directly when an own element exists.
    ///
    /// Missing elements follow OrdinarySet, including inherited-property and
    /// length-writability checks. Values are published to the GC edge graph
    /// before the descriptor is replaced.
    pub fn write_array_element(
        &mut self,
        array: Value,
        index: u32,
        value: Value,
    ) -> Result<(), HeapError> {
        let object_index = self.array_index(array)?;
        self.write_array_element_at(object_index, array, index, value)
    }

    fn read_array_element_at(
        &mut self,
        object_index: usize,
        array: Value,
        index: u32,
    ) -> Result<Value, HeapError> {
        if index != u32::MAX
            && let Some(descriptor) = self.array_element_descriptor_at(object_index, index)?
        {
            return Ok(descriptor.value);
        }
        let key = self.intern_property_key(&index.to_string())?;
        self.get_property(array, key)
    }

    fn write_array_element_at(
        &mut self,
        object_index: usize,
        array: Value,
        index: u32,
        value: Value,
    ) -> Result<(), HeapError> {
        self.validate_value(value)?;
        if index != u32::MAX
            && let Some(current) = self.array_element_descriptor_at(object_index, index)?
        {
            if !current.writable {
                return Err(HeapError::ReadOnlyProperty);
            }
            self.replace_property_value(object_index, current.value, value)?;
            self.set_array_element_descriptor(
                object_index,
                index,
                PropertyDescriptorData { value, ..current },
            )?;
            return Ok(());
        }
        let key = self.intern_property_key(&index.to_string())?;
        self.set_property_or_throw(array, key, value)
    }

    /// Reads a JavaScript element with a guarded fast path for existing Array indices.
    ///
    /// Numeric and canonical decimal-string keys are resolved without atom
    /// interning when the element is present. Holes and all other keys retain
    /// generic ToPropertyKey and prototype semantics.
    pub fn get_element(&mut self, object: Value, key: Value) -> Result<Value, HeapError> {
        if let Some((_, _, descriptor)) = self.own_array_element(object, key)? {
            return Ok(descriptor.value);
        }
        let property_key = self.to_property_key(key)?;
        self.get_property(object, property_key)
    }

    /// Performs JavaScript element assignment with a guarded Array-own-element fast path.
    ///
    /// Holes, inherited properties, non-index keys and non-Array receivers use
    /// the ordinary property assignment path.
    pub fn set_element(
        &mut self,
        object: Value,
        key: Value,
        value: Value,
    ) -> Result<(), HeapError> {
        if let Some((object_index, array_index, current)) = self.own_array_element(object, key)? {
            self.validate_value(value)?;
            if !current.writable {
                return Err(HeapError::ReadOnlyProperty);
            }
            self.replace_property_value(object_index, current.value, value)?;
            self.set_array_element_descriptor(
                object_index,
                array_index,
                PropertyDescriptorData { value, ..current },
            )?;
            return Ok(());
        }
        let property_key = self.to_property_key(key)?;
        self.set_property_or_throw(object, property_key, value)
    }
    /// Returns an own data descriptor, including an array's special length.
    pub fn get_own_property_descriptor(
        &self,
        object: Value,
        key: PropertyKey,
    ) -> Result<Option<CompletePropertyDescriptor>, HeapError> {
        let key_index = self.validate_property_key(key)?;
        let object_index = self.object_index(object)?;
        if self.is_array_length_key(key_index)
            && let CellKind::Array(array) = &self.slots[object_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
        {
            return Ok(Some(CompletePropertyDescriptor {
                value: Value::number(f64::from(array.length)),
                writable: array.length_writable,
                enumerable: false,
                configurable: false,
            }));
        }
        let Some(location) = self.find_own_property(object_index, key_index)? else {
            return Ok(None);
        };
        let descriptor = self.own_property_descriptor(object_index, location)?;
        Ok(Some(CompletePropertyDescriptor {
            value: descriptor.value,
            writable: descriptor.writable,
            enumerable: descriptor.enumerable,
            configurable: descriptor.configurable,
        }))
    }

    /// Performs generic own/inherited data-property lookup.
    pub fn get_property(&self, object: Value, key: PropertyKey) -> Result<Value, HeapError> {
        let key_index = self.validate_property_key(key)?;
        let mut current = self.object_reference(object)?;
        for _ in 0..=self.slots.len() {
            let index = self.validate_ref(current)?;
            if self.is_array_length_key(key_index)
                && let CellKind::Array(array) = &self.slots[index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind
            {
                return Ok(Value::number(f64::from(array.length)));
            }
            if let Some(location) = self.find_own_property(index, key_index)? {
                return Ok(self.own_property_descriptor(index, location)?.value);
            }
            let Some(prototype) = self.object_data(index)?.prototype else {
                return Ok(Value::undefined());
            };
            current = prototype;
        }
        Err(HeapError::PrototypeCycle)
    }

    /// Checks own-property presence, including array length.
    pub fn has_own_property(&self, object: Value, key: PropertyKey) -> Result<bool, HeapError> {
        let key_index = self.validate_property_key(key)?;
        let index = self.object_index(object)?;
        if self.is_array_length_key(key_index)
            && matches!(
                &self.slots[index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind,
                CellKind::Array(_)
            )
        {
            return Ok(true);
        }
        Ok(self.find_own_property(index, key_index)?.is_some())
    }

    /// Checks own and inherited property presence.
    pub fn has_property(&self, object: Value, key: PropertyKey) -> Result<bool, HeapError> {
        let key_index = self.validate_property_key(key)?;
        let mut current = self.object_reference(object)?;
        for _ in 0..=self.slots.len() {
            let index = self.validate_ref(current)?;
            if self.is_array_length_key(key_index)
                && matches!(
                    &self.slots[index]
                        .cell
                        .as_ref()
                        .ok_or(HeapError::StaleReference)?
                        .kind,
                    CellKind::Array(_)
                )
            {
                return Ok(true);
            }
            if self.find_own_property(index, key_index)?.is_some() {
                return Ok(true);
            }
            let Some(prototype) = self.object_data(index)?.prototype else {
                return Ok(false);
            };
            current = prototype;
        }
        Err(HeapError::PrototypeCycle)
    }

    /// Defines an own data property, enforcing non-configurable descriptor rules.
    ///
    /// Returns false rather than throwing when a descriptor is incompatible or
    /// the object is non-extensible. Callers apply strict assignment policy.
    pub fn define_own_property(
        &mut self,
        object: Value,
        key: PropertyKey,
        descriptor: PropertyDescriptor,
    ) -> Result<bool, HeapError> {
        let key_index = self.validate_property_key(key)?;
        let object_index = self.object_index(object)?;
        if let Some(value) = descriptor.value {
            self.validate_value(value)?;
        }
        if self.is_array_length_key(key_index)
            && matches!(
                &self.slots[object_index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind,
                CellKind::Array(_)
            )
        {
            return self.define_array_length(object_index, descriptor);
        }

        if let Some(location) = self.find_own_property(object_index, key_index)? {
            let current = self.own_property_descriptor(object_index, location)?;
            if !current.configurable {
                if descriptor.configurable == Some(true)
                    || descriptor
                        .enumerable
                        .is_some_and(|v| v != current.enumerable)
                {
                    return Ok(false);
                }
                if !current.writable {
                    if descriptor.writable == Some(true) {
                        return Ok(false);
                    }
                    if let Some(value) = descriptor.value
                        && !self.same_value(current.value, value)?
                    {
                        return Ok(false);
                    }
                }
            }
            let next = PropertyDescriptorData {
                value: descriptor.value.unwrap_or(current.value),
                writable: descriptor.writable.unwrap_or(current.writable),
                enumerable: descriptor.enumerable.unwrap_or(current.enumerable),
                configurable: descriptor.configurable.unwrap_or(current.configurable),
            };
            self.replace_property_value(object_index, current.value, next.value)?;
            self.set_own_property_descriptor(object_index, location, next)?;
            return Ok(true);
        }

        if !self.object_data(object_index)?.extensible {
            return Ok(false);
        }
        if let Some(array_index) = self.array_index_from_atom(key_index)
            && let CellKind::Array(array) = &self.slots[object_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            && array_index >= array.length
            && !array.length_writable
        {
            return Ok(false);
        }
        let next = PropertyDescriptorData {
            value: descriptor.value.unwrap_or_else(Value::undefined),
            writable: descriptor.writable.unwrap_or(false),
            enumerable: descriptor.enumerable.unwrap_or(false),
            configurable: descriptor.configurable.unwrap_or(false),
        };
        if let Some(array_index) = self.array_index_from_atom(key_index)
            && matches!(
                &self.slots[object_index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind,
                CellKind::Array(_)
            )
        {
            self.insert_array_element(object_index, array_index, next)?;
            if let CellKind::Array(array) = &mut self.slots[object_index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
                && array_index >= array.length
            {
                array.length = array_index + 1;
            }
            return Ok(true);
        }

        self.reserve_object_properties(object_index, 1)?;
        self.add_value_edge(object_index, next.value)?;
        self.object_data_mut(object_index)?
            .properties
            .push(OwnProperty {
                key: key_index as u32,
                descriptor: next,
            });
        Ok(true)
    }

    /// OrdinarySet for data properties with an explicit receiver.
    pub fn set_property_with_receiver(
        &mut self,
        target: Value,
        key: PropertyKey,
        value: Value,
        receiver: Value,
    ) -> Result<bool, HeapError> {
        self.validate_value(value)?;
        let key_index = self.validate_property_key(key)?;
        let target_ref = self.object_reference(target)?;
        let receiver_index = self.object_index(receiver)?;
        let mut current = Some(target_ref);
        for _ in 0..=self.slots.len() {
            let Some(reference) = current else {
                return self.define_assignment_property(receiver_index, key_index, value);
            };
            let index = self.validate_ref(reference)?;
            if self.is_array_length_key(key_index)
                && let CellKind::Array(array) = &self.slots[index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind
            {
                if !array.length_writable {
                    return Ok(false);
                }
                if receiver_index != index {
                    return self.define_assignment_property(receiver_index, key_index, value);
                }
                return self.define_array_length(index, PropertyDescriptor::value(value));
            }
            if let Some(location) = self.find_own_property(index, key_index)? {
                if !self.own_property_descriptor(index, location)?.writable {
                    return Ok(false);
                }
                return self.define_assignment_property(receiver_index, key_index, value);
            }
            current = self.object_data(index)?.prototype;
        }
        Err(HeapError::PrototypeCycle)
    }

    /// Sets a property with the target object as receiver.
    pub fn set_property(
        &mut self,
        object: Value,
        key: PropertyKey,
        value: Value,
    ) -> Result<bool, HeapError> {
        self.set_property_with_receiver(object, key, value, object)
    }

    /// Strict assignment form: a rejected write becomes a TypeError-equivalent error.
    pub fn set_property_or_throw(
        &mut self,
        object: Value,
        key: PropertyKey,
        value: Value,
    ) -> Result<(), HeapError> {
        if self.set_property(object, key, value)? {
            Ok(())
        } else {
            Err(HeapError::ReadOnlyProperty)
        }
    }

    /// Deletes an own property. Deleting an array index leaves a hole.
    pub fn delete_property(&mut self, object: Value, key: PropertyKey) -> Result<bool, HeapError> {
        let key_index = self.validate_property_key(key)?;
        let object_index = self.object_index(object)?;
        if self.is_array_length_key(key_index)
            && matches!(
                &self.slots[object_index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind,
                CellKind::Array(_)
            )
        {
            return Ok(false);
        }
        let Some(location) = self.find_own_property(object_index, key_index)? else {
            return Ok(true);
        };
        let descriptor = self.own_property_descriptor(object_index, location)?;
        if !descriptor.configurable {
            return Ok(false);
        }
        let removed = self.remove_own_property(object_index, location)?;
        self.remove_value_edge(object_index, removed.value)?;
        Ok(true)
    }

    /// Prevents creation of new own properties.
    pub fn prevent_extensions(&mut self, object: Value) -> Result<(), HeapError> {
        let index = self.object_index(object)?;
        self.object_data_mut(index)?.extensible = false;
        Ok(())
    }

    /// Returns the current extensibility flag.
    pub fn is_extensible(&self, object: Value) -> Result<bool, HeapError> {
        Ok(self.object_data(self.object_index(object)?)?.extensible)
    }

    /// Returns the prototype or None for null.
    pub fn get_prototype_of(&self, object: Value) -> Result<Option<Value>, HeapError> {
        let index = self.object_index(object)?;
        self.object_data(index)?
            .prototype
            .map(|r| self.value_for_object_ref(r))
            .transpose()
    }

    /// Sets the prototype, returning false for cycles or a non-extensible target.
    pub fn set_prototype_of(
        &mut self,
        object: Value,
        prototype: Option<Value>,
    ) -> Result<bool, HeapError> {
        let object_ref = self.object_reference(object)?;
        let object_index = self.validate_ref(object_ref)?;
        let prototype_ref = prototype.map(|v| self.object_reference(v)).transpose()?;
        if prototype_ref == self.object_data(object_index)?.prototype {
            return Ok(true);
        }
        if !self.object_data(object_index)?.extensible {
            return Ok(false);
        }
        if let Some(mut current) = prototype_ref {
            for _ in 0..=self.slots.len() {
                if current == object_ref {
                    return Ok(false);
                }
                let index = self.validate_ref(current)?;
                let Some(next) = self.object_data(index)?.prototype else {
                    break;
                };
                current = next;
            }
        }
        if let Some(reference) = prototype_ref {
            self.add_edge_ref(object_ref, reference)?;
        }
        let previous = self.object_data(object_index)?.prototype;
        self.object_data_mut(object_index)?.prototype = prototype_ref;
        if let Some(reference) = previous {
            self.remove_edge_ref(object_ref, reference)?;
        }
        Ok(true)
    }

    /// Returns own keys: integer indices sorted numerically, then strings in insertion order.
    pub fn own_property_keys(&mut self, object: Value) -> Result<Vec<PropertyKey>, HeapError> {
        let index = self.object_index(object)?;
        let mut indices = Vec::new();
        let mut strings = Vec::new();
        let is_array;
        {
            let cell = self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?;
            let (array, properties) = match &cell.kind {
                CellKind::Object(data) => (None, data.properties.as_slice()),
                CellKind::Array(data) => (Some(data.as_ref()), data.object.properties.as_slice()),
                CellKind::Function(data) => (None, data.object.properties.as_slice()),
                _ => return Err(HeapError::NotObject),
            };
            is_array = array.is_some();
            let dense_count = array.map_or(0, |data| {
                data.elements
                    .iter()
                    .filter(|element| element.is_some())
                    .count()
            });
            let array_index_count = dense_count
                .checked_add(array.map_or(0, |data| data.sparse_elements.len()))
                .ok_or(HeapError::SizeOverflow)?;
            let index_capacity = properties
                .len()
                .checked_add(array_index_count)
                .ok_or(HeapError::SizeOverflow)?;
            indices
                .try_reserve_exact(index_capacity)
                .map_err(|_| HeapError::AllocationFailed)?;
            strings
                .try_reserve_exact(properties.len())
                .map_err(|_| HeapError::AllocationFailed)?;

            if let Some(array) = array {
                for (position, descriptor) in array.elements.iter().enumerate() {
                    if descriptor.is_some() {
                        indices.push(u32::try_from(position).map_err(|_| HeapError::SizeOverflow)?);
                    }
                }
                indices.extend(array.sparse_elements.iter().map(|element| element.index));
            }
            for property in properties {
                if let Some(array_index) = self.array_index_from_atom(property.key as usize) {
                    indices.push(array_index);
                } else {
                    strings.push(property.key);
                }
            }
        }

        indices.sort_unstable();
        let length_key = if is_array {
            Some(self.intern_property_key("length")?)
        } else {
            None
        };
        let key_count = indices
            .len()
            .checked_add(strings.len())
            .and_then(|count| count.checked_add(usize::from(length_key.is_some())))
            .ok_or(HeapError::SizeOverflow)?;
        let mut result = Vec::new();
        result
            .try_reserve_exact(key_count)
            .map_err(|_| HeapError::AllocationFailed)?;
        for array_index in indices {
            let name = array_index.to_string();
            result.push(self.intern_property_key(&name)?);
        }
        if let Some(key) = length_key {
            result.push(key);
        }
        for key in strings {
            result.push(self.property_key_for_index(key));
        }
        Ok(result)
    }

    /// Returns at most `limit` own keys in ECMAScript property order.
    ///
    /// Integer-index keys are selected in ascending order, followed by an
    /// array's special `length` key and then string keys in insertion order.
    /// The method keeps temporary storage bounded by `limit`, even when the
    /// object itself has many more properties. The boolean is true when keys
    /// were omitted from the returned prefix.
    pub fn own_property_keys_bounded(
        &mut self,
        object: Value,
        limit: usize,
    ) -> Result<(Vec<PropertyKey>, bool), HeapError> {
        let index = self.object_index(object)?;
        let mut indices = BinaryHeap::<u32>::new();
        let mut strings = Vec::new();
        let (is_array, total_count) = {
            let cell = self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?;
            let (array, properties) = match &cell.kind {
                CellKind::Object(data) => (None, data.properties.as_slice()),
                CellKind::Array(data) => (Some(data.as_ref()), data.object.properties.as_slice()),
                CellKind::Function(data) => (None, data.object.properties.as_slice()),
                _ => return Err(HeapError::NotObject),
            };
            let array_element_count = array.map_or(0, |data| {
                data.elements
                    .iter()
                    .filter(|element| element.is_some())
                    .count()
                    + data.sparse_elements.len()
            });
            let total_count = properties
                .len()
                .checked_add(array_element_count)
                .and_then(|count| count.checked_add(usize::from(array.is_some())))
                .ok_or(HeapError::SizeOverflow)?;
            let capacity = limit.min(total_count);
            if capacity == 0 {
                return Ok((Vec::new(), total_count != 0));
            }

            indices
                .try_reserve(capacity.min(total_count))
                .map_err(|_| HeapError::AllocationFailed)?;
            strings
                .try_reserve_exact(capacity.min(properties.len()))
                .map_err(|_| HeapError::AllocationFailed)?;

            let mut retain_smallest = |array_index: u32| {
                if indices.len() < capacity {
                    indices.push(array_index);
                } else if indices.peek().is_some_and(|largest| array_index < *largest) {
                    indices.pop();
                    indices.push(array_index);
                }
            };
            if let Some(array) = array {
                for (position, descriptor) in array.elements.iter().enumerate() {
                    if descriptor.is_some() {
                        retain_smallest(u32::try_from(position).expect("dense index is bounded"));
                    }
                }
                for element in &array.sparse_elements {
                    retain_smallest(element.index);
                }
            }
            for property in properties {
                if let Some(array_index) = self.array_index_from_atom(property.key as usize) {
                    retain_smallest(array_index);
                } else if strings.len() < capacity {
                    strings.push(property.key);
                }
            }
            (array.is_some(), total_count)
        };

        let capacity = limit.min(total_count);
        let length_key = if is_array && capacity > indices.len() {
            Some(self.intern_property_key("length")?)
        } else {
            None
        };
        let mut result = Vec::new();
        result
            .try_reserve_exact(capacity)
            .map_err(|_| HeapError::AllocationFailed)?;
        for array_index in indices.into_sorted_vec() {
            let name = array_index.to_string();
            result.push(self.intern_property_key(&name)?);
        }
        if result.len() < capacity
            && let Some(key) = length_key
        {
            result.push(key);
        }
        for key in strings.into_iter().take(capacity - result.len()) {
            result.push(self.property_key_for_index(key));
        }
        let truncated = total_count > result.len();
        Ok((result, truncated))
    }

    /// Creates an environment with mutable bindings backed by shared GC cells.
    ///
    /// Parent and initial binding values are rooted before quota-retrying
    /// reservations for the newly allocated environment and mutable cells.
    pub fn create_environment(
        &mut self,
        parent: Option<LexicalEnvironment>,
        bindings: &[BindingDefinition],
    ) -> Result<LexicalEnvironment, HeapError> {
        for (index, binding) in bindings.iter().enumerate() {
            if bindings[..index]
                .iter()
                .any(|previous| previous.id == binding.id)
            {
                return Err(HeapError::InvalidFunctionDefinition);
            }
        }
        let additional_root_slots = bindings.iter().try_fold(1usize, |count, binding| {
            count
                .checked_add(usize::from(binding.mutable))
                .ok_or(HeapError::SizeOverflow)
        })?;
        let environment_edge_count =
            bindings
                .iter()
                .try_fold(usize::from(parent.is_some()), |count, binding| {
                    count
                        .checked_add(usize::from(
                            binding.mutable
                                || binding
                                    .initial_value
                                    .is_some_and(|value| value.gc_ref().is_some()),
                        ))
                        .ok_or(HeapError::SizeOverflow)
                })?;
        let scope = self.open_scope()?;
        let result = (|| {
            if let Some(parent) = parent {
                let index = self.validate_ref(parent.reference)?;
                if !matches!(
                    &self.slots[index]
                        .cell
                        .as_ref()
                        .ok_or(HeapError::StaleReference)?
                        .kind,
                    CellKind::Environment(_)
                ) {
                    return Err(HeapError::InvalidObjectKind);
                }
                self.scope_root_reference(scope, parent.reference)?;
            }
            for binding in bindings {
                if let Some(value) = binding.initial_value {
                    self.scope_root(scope, value)?;
                }
            }
            // All caller-owned managed inputs are now rooted in this scope, so
            // the quota retry can safely collect before allocating the environment.
            self.scope_reserve_roots(scope, additional_root_slots)?;
            let reference = self.allocate_cell_with_retry(|| {
                CellKind::Environment(Box::new(EnvironmentData {
                    parent: parent.map(|environment| environment.reference),
                    bindings: Vec::new(),
                }))
            })?;
            self.scope_root_reference(scope, reference)?;
            let index = self.validate_ref(reference)?;
            self.reserve_environment_bindings(index, bindings.len())?;
            self.reserve_edge_capacity(reference, environment_edge_count)?;
            if let Some(parent) = parent {
                self.add_edge_ref(reference, parent.reference)?;
            }
            for binding in bindings {
                let storage = if binding.mutable {
                    let value = binding.initial_value.unwrap_or_else(Value::undefined);
                    let cell = self.allocate_cell_with_retry(|| {
                        CellKind::BindingCell(Box::new(BindingCellData {
                            value,
                            mutable: true,
                            initialized: binding.initial_value.is_some(),
                        }))
                    })?;
                    self.scope_root_reference(scope, cell)?;
                    if value.gc_ref().is_some() {
                        self.reserve_edge_capacity(cell, 1)?;
                    }
                    let cell_index = self.validate_ref(cell)?;
                    self.add_value_edge(cell_index, value)?;
                    self.add_edge_ref(reference, cell)?;
                    BindingStorage::Cell(cell)
                } else {
                    let value = binding.initial_value.unwrap_or_else(Value::undefined);
                    self.add_value_edge(index, value)?;
                    BindingStorage::Value {
                        value,
                        initialized: binding.initial_value.is_some(),
                    }
                };
                self.environment_data_mut(index)?
                    .bindings
                    .push(EnvironmentBinding {
                        id: binding.id,
                        storage,
                    });
            }
            Ok(LexicalEnvironment {
                reference,
                _thread_affinity: PhantomData,
            })
        })();
        self.close_scope(scope)?;
        if result.is_err() {
            self.collect()?;
        }
        result
    }

    /// Loads a binding through parent environments, throwing on missing/TDZ state.
    pub fn load_binding(
        &self,
        environment: LexicalEnvironment,
        binding: BindingId,
    ) -> Result<Value, HeapError> {
        self.load_binding_recursive(environment.reference, binding, self.slots.len())
    }

    fn load_binding_recursive(
        &self,
        environment: GcRef,
        binding: BindingId,
        remaining_aliases: usize,
    ) -> Result<Value, HeapError> {
        match self.resolve_binding_storage(environment, binding)? {
            BindingStorage::Value { value, initialized } => {
                if initialized {
                    Ok(value)
                } else {
                    Err(HeapError::UninitializedBinding)
                }
            }
            BindingStorage::Cell(reference) => {
                let index = self.validate_ref(reference)?;
                match &self.slots[index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    CellKind::BindingCell(cell) if cell.initialized => Ok(cell.value),
                    CellKind::BindingCell(_) => Err(HeapError::UninitializedBinding),
                    _ => Err(HeapError::AccountingInvariant),
                }
            }
            BindingStorage::Alias {
                environment,
                binding,
            } => {
                if remaining_aliases == 0 {
                    return Err(HeapError::BindingAliasCycle);
                }
                self.load_binding_recursive(environment, binding, remaining_aliases - 1)
            }
        }
    }

    /// Links an uninitialized immutable binding to an exporter binding.
    ///
    /// The alias is read-only even when the target is mutable. Reads resolve
    /// the target on every access, preserving ECMAScript live import semantics.
    /// The importing environment owns a traced edge to the exporter environment.
    pub fn link_binding_alias(
        &mut self,
        environment: LexicalEnvironment,
        binding: BindingId,
        target_environment: LexicalEnvironment,
        target_binding: BindingId,
    ) -> Result<(), HeapError> {
        let (owner, position) = self.find_environment_binding(environment.reference, binding)?;
        let owner_reference = self.environment_reference_at(owner)?;
        let source_storage = match &self.slots[owner]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Environment(data) => data.bindings[position].storage,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        match source_storage {
            BindingStorage::Value {
                initialized: false, ..
            } => {}
            BindingStorage::Alias { .. } => return Err(HeapError::AlreadyInitialized),
            _ => return Err(HeapError::InvalidFunctionDefinition),
        }

        // Resolve the complete alias chain before publishing the new edge.
        // This catches both direct self-links and longer cycles.
        let mut current_environment = target_environment.reference;
        let mut current_binding = target_binding;
        let mut resolved_target = false;
        for _ in 0..=self.slots.len() {
            if current_environment == owner_reference && current_binding == binding {
                return Err(HeapError::BindingAliasCycle);
            }
            match self.resolve_binding_storage(current_environment, current_binding)? {
                BindingStorage::Alias {
                    environment,
                    binding,
                } => {
                    current_environment = environment;
                    current_binding = binding;
                }
                BindingStorage::Cell(_) | BindingStorage::Value { .. } => {
                    resolved_target = true;
                    break;
                }
            }
        }
        if !resolved_target {
            return Err(HeapError::BindingAliasCycle);
        }

        self.add_edge_ref(owner_reference, target_environment.reference)?;
        self.environment_data_mut(owner)?.bindings[position].storage = BindingStorage::Alias {
            environment: target_environment.reference,
            binding: target_binding,
        };
        Ok(())
    }

    fn environment_reference_at(&self, index: usize) -> Result<GcRef, HeapError> {
        let slot = self.slots.get(index).ok_or(HeapError::StaleReference)?;
        if !matches!(
            slot.cell.as_ref().ok_or(HeapError::StaleReference)?.kind,
            CellKind::Environment(_)
        ) {
            return Err(HeapError::InvalidObjectKind);
        }
        Ok(GcRef {
            heap_id: self.heap_id,
            index: u32::try_from(index).map_err(|_| HeapError::HeapCapacityExceeded)?,
            generation: slot.generation,
        })
    }

    /// Stores into an already initialized mutable binding; use initialize_binding for TDZ slots.
    pub fn store_binding(
        &mut self,
        environment: LexicalEnvironment,
        binding: BindingId,
        value: Value,
    ) -> Result<Value, HeapError> {
        self.validate_value(value)?;
        let BindingStorage::Cell(reference) =
            self.resolve_binding_storage(environment.reference, binding)?
        else {
            return Err(HeapError::ImmutableBinding);
        };
        let index = self.validate_ref(reference)?;
        let (old, mutable) = match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::BindingCell(cell) => (cell.value, cell.mutable),
            _ => return Err(HeapError::AccountingInvariant),
        };
        if !mutable {
            return Err(HeapError::ImmutableBinding);
        }
        let initialized = match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::BindingCell(cell) => cell.initialized,
            _ => return Err(HeapError::AccountingInvariant),
        };
        if !initialized {
            return Err(HeapError::UninitializedBinding);
        }
        self.replace_cell_value(reference, old, value)?;
        if let CellKind::BindingCell(cell) = &mut self.slots[index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            cell.value = value;
            cell.initialized = true;
        }
        Ok(value)
    }

    /// Initializes a lexical binding once; repeated initialization is rejected.
    pub fn initialize_binding(
        &mut self,
        environment: LexicalEnvironment,
        binding: BindingId,
        value: Value,
    ) -> Result<Value, HeapError> {
        self.validate_value(value)?;
        match self.resolve_binding_storage(environment.reference, binding)? {
            BindingStorage::Cell(reference) => {
                let index = self.validate_ref(reference)?;
                let (old, mutable, initialized) = match &self.slots[index]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    CellKind::BindingCell(cell) => (cell.value, cell.mutable, cell.initialized),
                    _ => return Err(HeapError::AccountingInvariant),
                };
                if initialized {
                    return Err(HeapError::AlreadyInitialized);
                }
                if !mutable {
                    return Err(HeapError::ImmutableBinding);
                }
                self.replace_cell_value(reference, old, value)?;
                if let CellKind::BindingCell(cell) = &mut self.slots[index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    cell.value = value;
                    cell.initialized = true;
                }
            }
            BindingStorage::Value {
                initialized: true, ..
            } => return Err(HeapError::AlreadyInitialized),
            BindingStorage::Value {
                initialized: false, ..
            } => {
                let (index, position) =
                    self.find_environment_binding(environment.reference, binding)?;
                self.add_value_edge(index, value)?;
                if let BindingStorage::Value {
                    value: stored,
                    initialized,
                } = &mut self.environment_data_mut(index)?.bindings[position].storage
                {
                    *stored = value;
                    *initialized = true;
                }
            }
            BindingStorage::Alias { .. } => return Err(HeapError::ImmutableBinding),
        }
        Ok(value)
    }

    /// Creates a module Program closure bound directly to its persistent module environment.
    ///
    /// Unlike ordinary closures, a module entry must retain the complete
    /// instantiated environment (including top-level lexical slots and live
    /// import aliases), not a copied environment containing only captures.
    pub fn create_module_closure(
        &mut self,
        definition: &FunctionDefinition,
        environment: LexicalEnvironment,
    ) -> Result<Value, HeapError> {
        if !definition.parameters.is_empty() || !definition.captures.is_empty() {
            return Err(HeapError::InvalidFunctionDefinition);
        }
        let environment_index = self.validate_ref(environment.reference)?;
        if !matches!(
            &self.slots[environment_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind,
            CellKind::Environment(_)
        ) {
            return Err(HeapError::InvalidObjectKind);
        }
        let scope = self.open_scope()?;
        let result = (|| {
            self.scope_root_environment(scope, environment)?;
            let function = self.allocate_cell_with_retry(|| {
                CellKind::Function(Box::new(FunctionData::module_program(
                    definition.id,
                    environment.reference,
                    definition.strict,
                )))
            })?;
            self.scope_root_reference(scope, function)?;
            self.add_edge_ref(function, environment.reference)?;
            Ok(Value::from_function(function))
        })();
        self.close_scope(scope)?;
        if result.is_err() {
            self.collect()?;
        }
        result
    }

    /// Creates a traced function object with explicit cell/value captures.
    ///
    /// `lexical_this` is captured only by arrow functions. Ordinary functions
    /// ignore this argument and derive their receiver from each call.
    pub fn create_closure(
        &mut self,
        definition: &FunctionDefinition,
        outer: LexicalEnvironment,
        lexical_this: Value,
    ) -> Result<Value, HeapError> {
        self.create_closure_with_constructability(
            definition,
            outer,
            lexical_this,
            definition.kind == FunctionKind::Ordinary,
        )
    }

    /// Creates an ephemeral entry closure for direct VM execution.
    ///
    /// This value is an internal call target, not a JavaScript-visible Function
    /// object. It can be activated by the interpreter but must never be used as
    /// a constructor and therefore does not allocate a default prototype object.
    pub fn create_execution_entry_closure(
        &mut self,
        definition: &FunctionDefinition,
        outer: LexicalEnvironment,
        lexical_this: Value,
    ) -> Result<Value, HeapError> {
        self.create_closure_with_constructability(definition, outer, lexical_this, false)
    }

    fn create_closure_with_constructability(
        &mut self,
        definition: &FunctionDefinition,
        outer: LexicalEnvironment,
        lexical_this: Value,
        constructable: bool,
    ) -> Result<Value, HeapError> {
        let stored_lexical_this = match definition.kind {
            FunctionKind::Arrow => {
                self.validate_value(lexical_this)?;
                lexical_this
            }
            FunctionKind::Ordinary => Value::undefined(),
        };
        let outer_index = self.validate_ref(outer.reference)?;
        if !matches!(
            &self.slots[outer_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind,
            CellKind::Environment(_)
        ) {
            return Err(HeapError::InvalidObjectKind);
        }
        let scope = self.open_scope()?;
        let result = (|| {
            self.scope_root_reference(scope, outer.reference)?;
            self.scope_root(scope, stored_lexical_this)?;
            let closure_ref = self.allocate_cell_with_retry(|| {
                CellKind::Environment(Box::new(EnvironmentData {
                    parent: None,
                    bindings: Vec::new(),
                }))
            })?;
            self.scope_root_reference(scope, closure_ref)?;
            let closure_index = self.validate_ref(closure_ref)?;
            self.reserve_environment_bindings(closure_index, definition.captures.len())?;

            for (position, capture) in definition.captures.iter().enumerate() {
                if definition.captures[..position].iter().any(|previous| {
                    previous.alias == capture.alias || previous.source == capture.source
                }) || definition
                    .parameters
                    .iter()
                    .any(|binding| binding.id == capture.alias)
                    || definition
                        .locals
                        .iter()
                        .any(|binding| binding.id == capture.alias)
                {
                    return Err(HeapError::InvalidFunctionDefinition);
                }
                let source = self.resolve_binding_storage(outer.reference, capture.source)?;
                let imported = match (capture.mode, source) {
                    (CaptureMode::Cell, BindingStorage::Cell(reference)) => {
                        let index = self.validate_ref(reference)?;
                        if !matches!(
                            &self.slots[index]
                                .cell
                                .as_ref()
                                .ok_or(HeapError::StaleReference)?
                                .kind,
                            CellKind::BindingCell(cell) if cell.mutable
                        ) {
                            return Err(HeapError::InvalidFunctionDefinition);
                        }
                        self.scope_root_reference(scope, reference)?;
                        self.add_edge_ref(closure_ref, reference)?;
                        BindingStorage::Cell(reference)
                    }
                    (
                        CaptureMode::Cell,
                        BindingStorage::Alias {
                            environment,
                            binding,
                        },
                    ) => {
                        self.scope_root_reference(scope, environment)?;
                        self.add_edge_ref(closure_ref, environment)?;
                        BindingStorage::Alias {
                            environment,
                            binding,
                        }
                    }
                    (
                        CaptureMode::Value,
                        BindingStorage::Value {
                            value,
                            initialized: true,
                        },
                    ) => {
                        self.scope_root(scope, value)?;
                        self.add_value_edge(closure_index, value)?;
                        BindingStorage::Value {
                            value,
                            initialized: true,
                        }
                    }
                    _ => return Err(HeapError::InvalidFunctionDefinition),
                };
                self.environment_data_mut(closure_index)?
                    .bindings
                    .push(EnvironmentBinding {
                        id: capture.alias,
                        storage: imported,
                    });
            }

            let function = self.allocate_cell_with_retry(|| {
                CellKind::Function(Box::new(FunctionData::closure(
                    definition.id,
                    closure_ref,
                    definition.kind,
                    constructable,
                    definition.strict,
                    stored_lexical_this,
                )))
            })?;
            self.scope_root_reference(scope, function)?;
            self.add_edge_ref(function, closure_ref)?;
            if let Some(reference) = stored_lexical_this.gc_ref() {
                self.add_edge_ref(function, reference)?;
            }
            let value = Value::from_function(function);
            if constructable {
                self.initialize_default_function_prototype(value)?;
            }
            Ok(value)
        })();
        self.close_scope(scope)?;
        if result.is_err() {
            self.collect()?;
        }
        result
    }

    /// Returns whether a JavaScript Function supports the ECMAScript constructor operation.
    ///
    /// Ordinary and registered host functions are constructable; arrow functions
    /// are not. Native/interpreter transition APIs use this check before creating
    /// an instance so they cannot bypass the VM FunctionKind contract.
    pub fn is_constructable_function(&self, function: Value) -> Result<bool, HeapError> {
        let index = self.function_index(function)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(data) => Ok(data.constructable),
            _ => Err(HeapError::NotCallable),
        }
    }

    /// Returns the backend-owned function-table identity stored in a closure.
    ///
    /// The interpreter uses this identity to select canonical function metadata
    /// before asking the Runtime to prepare an activation.
    pub fn function_id(&self, function: Value) -> Result<FunctionId, HeapError> {
        let index = self.function_index(function)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(data) => data.id.ok_or(HeapError::NotCallable),
            _ => Err(HeapError::NotCallable),
        }
    }

    /// Returns whether a closure is bound to the supplied lexical environment.
    pub fn closure_matches_environment(
        &self,
        callee: Value,
        expected_function: FunctionId,
        environment: LexicalEnvironment,
    ) -> Result<bool, HeapError> {
        let index = self.function_index(callee)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(function) => Ok(function.id == Some(expected_function)
                && function.closure_environment == Some(environment.reference)),
            _ => Err(HeapError::NotCallable),
        }
    }

    /// Prepares a call, binds arguments and roots the complete activation.
    ///
    /// Any managed input that must survive setup (callee, effective receiver,
    /// arguments and the callee's closure environment) must already be reachable
    /// through another root provider until this method publishes activation roots.
    /// Reserving activation capacity can trigger collection before those roots
    /// are published.
    ///
    /// Execution itself belongs to the interpreter/native dispatcher. For
    /// sloppy ordinary calls, nullish this is replaced with global_this;
    /// primitive boxing fails closed until wrappers are part of the profile.
    pub fn enter_function_call(
        &mut self,
        callee: Value,
        definition: &FunctionDefinition,
        this_argument: Value,
        arguments: &[Value],
        global_this: Value,
    ) -> Result<CallActivation, HeapError> {
        let function_index = self.function_index(callee)?;
        let function = match &self.slots[function_index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(function) => function,
            _ => return Err(HeapError::NotCallable),
        };
        let function_id = function.id.ok_or(HeapError::NotCallable)?;
        if function_id != definition.id {
            return Err(HeapError::InvalidFunctionDefinition);
        }
        let closure_environment = function
            .closure_environment
            .ok_or(HeapError::InvalidFunctionDefinition)?;
        let (kind, strict, lexical_this) = (function.kind, function.strict, function.lexical_this);
        let this_value = match kind {
            FunctionKind::Arrow => lexical_this,
            FunctionKind::Ordinary if strict => this_argument,
            FunctionKind::Ordinary if this_argument.is_null() || this_argument.is_undefined() => {
                global_this
            }
            FunctionKind::Ordinary
                if matches!(
                    this_argument.value_type(),
                    ValueType::Object | ValueType::Function
                ) =>
            {
                this_argument
            }
            FunctionKind::Ordinary => return Err(HeapError::UnsupportedCoercion),
        };
        self.validate_value(this_value)?;

        let frame = self.enter_frame()?;
        let result = (|| {
            let root_slots = 1usize
                .checked_add(usize::from(this_value.gc_ref().is_some()))
                .and_then(|count| {
                    count.checked_add(
                        arguments
                            .iter()
                            .filter(|argument| argument.gc_ref().is_some())
                            .count(),
                    )
                })
                .and_then(|count| count.checked_add(1))
                .ok_or(HeapError::SizeOverflow)?;
            self.frame_reserve_roots(frame, root_slots)?;
            self.frame_root(frame, callee)?;
            // Only the effective receiver is observable inside this activation.
            // A call-site receiver ignored by an arrow (or globalThis ignored
            // by a strict/non-nullish call) must not become an artificial root.
            self.frame_root(frame, this_value)?;
            for argument in arguments {
                self.frame_root(frame, *argument)?;
            }

            if definition
                .parameters
                .iter()
                .any(|parameter| !parameter.mutable)
            {
                return Err(HeapError::InvalidFunctionDefinition);
            }
            let binding_count = definition
                .parameters
                .len()
                .checked_add(definition.locals.len())
                .ok_or(HeapError::SizeOverflow)?;
            let mut activation_bindings = Vec::new();
            reserve_vec(&mut self.budget, &mut activation_bindings, binding_count)?;
            for (index, parameter) in definition.parameters.iter().enumerate() {
                activation_bindings.push(BindingDefinition {
                    id: parameter.id,
                    mutable: true,
                    initial_value: Some(
                        arguments
                            .get(index)
                            .copied()
                            .unwrap_or_else(Value::undefined),
                    ),
                });
            }
            activation_bindings.extend(definition.locals.iter().copied());
            let environment_result = self.create_environment(
                Some(LexicalEnvironment {
                    reference: closure_environment,
                    _thread_affinity: PhantomData,
                }),
                &activation_bindings,
            );
            release_vec_capacity(&mut self.budget, &activation_bindings)?;
            let environment = environment_result?;
            self.frame_root_reference(frame, environment.reference)?;
            Ok(CallActivation {
                frame,
                environment,
                function_id,
                this_value,
            })
        })();
        if result.is_err() {
            self.leave_frame(frame)?;
        }
        result
    }

    /// Enters a module Program using its pre-instantiated module lexical environment.
    ///
    /// Unlike an ordinary function call, module evaluation must not create a
    /// fresh child environment: imported bindings and top-level lexical slots
    /// are instantiated and linked before dependency evaluation begins.
    ///
    /// Managed input values that must survive setup (the callee, environment
    /// and effective receiver) must already be reachable through another root
    /// provider until this method publishes activation roots. Reserving
    /// activation capacity can trigger collection before publication.
    pub fn enter_function_call_in_environment(
        &mut self,
        callee: Value,
        definition: &FunctionDefinition,
        environment: LexicalEnvironment,
        this_argument: Value,
        global_this: Value,
    ) -> Result<CallActivation, HeapError> {
        if !definition.parameters.is_empty() {
            return Err(HeapError::InvalidFunctionDefinition);
        }
        let function_index = self.function_index(callee)?;
        let function = match &self.slots[function_index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(function) => function,
            _ => return Err(HeapError::NotCallable),
        };
        if function.id != Some(definition.id)
            || function.closure_environment != Some(environment.reference)
        {
            return Err(HeapError::InvalidFunctionDefinition);
        }
        let this_value = match function.kind {
            FunctionKind::Arrow => function.lexical_this,
            FunctionKind::Ordinary if function.strict => this_argument,
            FunctionKind::Ordinary if this_argument.is_null() || this_argument.is_undefined() => {
                global_this
            }
            FunctionKind::Ordinary
                if matches!(
                    this_argument.value_type(),
                    ValueType::Object | ValueType::Function
                ) =>
            {
                this_argument
            }
            FunctionKind::Ordinary => return Err(HeapError::UnsupportedCoercion),
        };
        self.validate_value(this_value)?;
        let frame = self.enter_frame()?;
        let result = (|| {
            let root_slots = 2usize + usize::from(this_value.gc_ref().is_some());
            self.frame_reserve_roots(frame, root_slots)?;
            self.frame_root(frame, callee)?;
            self.frame_root(frame, this_value)?;
            self.frame_root_environment(frame, environment)?;
            Ok(CallActivation {
                frame,
                environment,
                function_id: definition.id,
                this_value,
            })
        })();
        if result.is_err() {
            self.leave_frame(frame)?;
        }
        result
    }

    /// Ends a normal or abrupt function activation, releasing its roots.
    pub fn leave_function_call(&mut self, activation: CallActivation) -> Result<(), HeapError> {
        self.leave_frame(activation.frame)
    }

    /// Adds an environment to a temporary root scope.
    pub fn scope_root_environment(
        &mut self,
        scope: super::ScopeToken,
        environment: LexicalEnvironment,
    ) -> Result<(), HeapError> {
        self.scope_root_reference(scope, environment.reference)
    }

    /// Replaces one pre-reserved VM-frame root slot with a lexical environment.
    pub fn scope_set_root_environment(
        &mut self,
        scope: super::ScopeToken,
        slot: usize,
        environment: LexicalEnvironment,
    ) -> Result<(), HeapError> {
        self.scope_set_root_ref(scope, slot, Some(environment.reference))
    }

    /// Adds an environment to an interpreter frame.
    pub fn frame_root_environment(
        &mut self,
        frame: super::FrameToken,
        environment: LexicalEnvironment,
    ) -> Result<(), HeapError> {
        self.frame_root_reference(frame, environment.reference)
    }

    fn intern_string_property_key(&mut self, reference: GcRef) -> Result<PropertyKey, HeapError> {
        let index = self.validate_ref(reference)?;
        let Self {
            budget,
            slots,
            atoms,
            heap_id,
            ..
        } = self;
        let units = match &slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::String(units) => units,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        if let Some(index) = atoms.iter().position(|entry| entry.as_slice() == units) {
            return Ok(PropertyKey {
                heap_id: *heap_id,
                index: u32::try_from(index).map_err(|_| HeapError::HeapCapacityExceeded)?,
                _thread_affinity: PhantomData,
            });
        }
        if atoms.len() >= u32::MAX as usize {
            return Err(HeapError::HeapCapacityExceeded);
        }
        let mut atom = Vec::new();
        reserve_vec(budget, &mut atom, units.len())?;
        atom.extend_from_slice(units);
        if let Err(error) = reserve_vec(budget, atoms, 1) {
            release_vec_capacity(budget, &atom)?;
            return Err(error);
        }
        let atom_index = u32::try_from(atoms.len()).map_err(|_| HeapError::HeapCapacityExceeded)?;
        atoms.push(atom);
        Ok(PropertyKey {
            heap_id: *heap_id,
            index: atom_index,
            _thread_affinity: PhantomData,
        })
    }

    fn validate_property_key(&self, key: PropertyKey) -> Result<usize, HeapError> {
        if key.heap_id != self.heap_id {
            return Err(HeapError::WrongHeap);
        }
        let index = key.index as usize;
        if index >= self.atoms.len() {
            return Err(HeapError::InvalidPropertyKey);
        }
        Ok(index)
    }

    fn property_key_for_index(&self, index: u32) -> PropertyKey {
        PropertyKey {
            heap_id: self.heap_id,
            index,
            _thread_affinity: PhantomData,
        }
    }

    fn is_array_length_key(&self, index: usize) -> bool {
        self.atoms
            .get(index)
            .is_some_and(|units| units.as_slice() == [108, 101, 110, 103, 116, 104])
    }

    fn array_index_from_atom(&self, index: usize) -> Option<u32> {
        Self::array_index_from_utf16(self.atoms.get(index)?)
    }

    fn array_index_from_utf16(units: &[u16]) -> Option<u32> {
        if units.is_empty() || units.len() > 10 || (units.len() > 1 && units[0] == 48) {
            return None;
        }
        let mut value = 0_u64;
        for unit in units {
            if !(48..=57).contains(unit) {
                return None;
            }
            value = value.checked_mul(10)?.checked_add(u64::from(*unit - 48))?;
            if value > u64::from(u32::MAX - 1) {
                return None;
            }
        }
        Some(value as u32)
    }

    fn array_index_from_value(&self, value: Value) -> Result<Option<u32>, HeapError> {
        if let Some(number) = value.as_number() {
            if number.is_finite()
                && number >= 0.0
                && number.fract() == 0.0
                && number <= f64::from(u32::MAX - 1)
            {
                return Ok(Some(number as u32));
            }
            return Ok(None);
        }
        if value.value_type() == ValueType::String {
            return Ok(Self::array_index_from_utf16(self.string_utf16(value)?));
        }
        Ok(None)
    }

    fn object_reference(&self, value: Value) -> Result<GcRef, HeapError> {
        let reference = match value.repr() {
            ValueRepr::Object(reference) | ValueRepr::Function(reference) => reference,
            _ => return Err(HeapError::NotObject),
        };
        self.object_index(value)?;
        Ok(reference)
    }

    fn object_index(&self, value: Value) -> Result<usize, HeapError> {
        let reference = match value.repr() {
            ValueRepr::Object(reference) | ValueRepr::Function(reference) => reference,
            _ => return Err(HeapError::NotObject),
        };
        let index = self.validate_ref(reference)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Object(_) | CellKind::Array(_) | CellKind::Function(_) => Ok(index),
            _ => Err(HeapError::NotObject),
        }
    }

    fn array_index(&self, value: Value) -> Result<usize, HeapError> {
        let index = self.object_index(value)?;
        if matches!(
            &self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind,
            CellKind::Array(_)
        ) {
            Ok(index)
        } else {
            Err(HeapError::InvalidObjectKind)
        }
    }

    fn function_index(&self, value: Value) -> Result<usize, HeapError> {
        let reference = match value.repr() {
            ValueRepr::Function(reference) => reference,
            _ => return Err(HeapError::NotCallable),
        };
        let index = self.validate_ref(reference)?;
        if matches!(
            &self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind,
            CellKind::Function(_)
        ) {
            Ok(index)
        } else {
            Err(HeapError::NotCallable)
        }
    }

    fn object_data(&self, index: usize) -> Result<&ObjectData, HeapError> {
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Object(data) => Ok(data),
            CellKind::Array(data) => Ok(&data.object),
            CellKind::Function(data) => Ok(&data.object),
            _ => Err(HeapError::NotObject),
        }
    }

    fn object_data_mut(&mut self, index: usize) -> Result<&mut ObjectData, HeapError> {
        match &mut self.slots[index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Object(data) => Ok(data),
            CellKind::Array(data) => Ok(&mut data.object),
            CellKind::Function(data) => Ok(&mut data.object),
            _ => Err(HeapError::NotObject),
        }
    }

    fn reserve_object_properties(
        &mut self,
        index: usize,
        additional: usize,
    ) -> Result<(), HeapError> {
        let Self { budget, slots, .. } = self;
        let cell = slots
            .get_mut(index)
            .and_then(|slot| slot.cell.as_mut())
            .ok_or(HeapError::StaleReference)?;
        let object = match &mut cell.kind {
            CellKind::Object(data) => data,
            CellKind::Array(data) => &mut data.object,
            CellKind::Function(data) => &mut data.object,
            _ => return Err(HeapError::NotObject),
        };
        reserve_vec(budget, &mut object.properties, additional)
    }

    fn reserve_environment_bindings(
        &mut self,
        index: usize,
        additional: usize,
    ) -> Result<(), HeapError> {
        let Self { budget, slots, .. } = self;
        let cell = slots
            .get_mut(index)
            .and_then(|slot| slot.cell.as_mut())
            .ok_or(HeapError::StaleReference)?;
        let environment = match &mut cell.kind {
            CellKind::Environment(data) => data,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        reserve_vec(budget, &mut environment.bindings, additional)
    }

    fn environment_data_mut(&mut self, index: usize) -> Result<&mut EnvironmentData, HeapError> {
        match &mut self.slots[index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Environment(data) => Ok(data),
            _ => Err(HeapError::InvalidObjectKind),
        }
    }

    fn array_element_descriptor(
        array: &ArrayData,
        array_index: u32,
    ) -> Option<PropertyDescriptorData> {
        if array_index < DENSE_ARRAY_LIMIT {
            return array.elements.get(array_index as usize).copied().flatten();
        }
        array
            .sparse_elements
            .binary_search_by_key(&array_index, |element| element.index)
            .ok()
            .and_then(|position| array.sparse_elements.get(position))
            .map(|element| element.descriptor)
    }

    fn array_element_descriptor_at(
        &self,
        object_index: usize,
        array_index: u32,
    ) -> Result<Option<PropertyDescriptorData>, HeapError> {
        let cell = self.slots[object_index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?;
        match &cell.kind {
            CellKind::Array(array) => Ok(Self::array_element_descriptor(array, array_index)),
            _ => Err(HeapError::InvalidObjectKind),
        }
    }

    /// Resolves an existing own Array element without repeating object-kind and
    /// slot lookups in the indexed get/set hot path. Missing elements retain the
    /// generic property fallback, including ToPropertyKey and prototype semantics.
    fn own_array_element(
        &self,
        object: Value,
        key: Value,
    ) -> Result<Option<(usize, u32, PropertyDescriptorData)>, HeapError> {
        let reference = match object.repr() {
            ValueRepr::Object(reference) | ValueRepr::Function(reference) => reference,
            _ => return Ok(None),
        };
        let Ok(object_index) = self.validate_ref(reference) else {
            return Ok(None);
        };
        let Some(cell) = self.slots[object_index].cell.as_ref() else {
            return Ok(None);
        };
        let CellKind::Array(array) = &cell.kind else {
            return Ok(None);
        };
        let Some(array_index) = self.array_index_from_value(key)? else {
            return Ok(None);
        };
        Ok(Self::array_element_descriptor(array, array_index)
            .map(|descriptor| (object_index, array_index, descriptor)))
    }
    fn set_array_element_descriptor(
        &mut self,
        object_index: usize,
        array_index: u32,
        descriptor: PropertyDescriptorData,
    ) -> Result<(), HeapError> {
        let array = match &mut self.slots[object_index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => array,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        if array_index < DENSE_ARRAY_LIMIT {
            let slot = array
                .elements
                .get_mut(array_index as usize)
                .ok_or(HeapError::AccountingInvariant)?;
            if slot.is_none() {
                return Err(HeapError::AccountingInvariant);
            }
            *slot = Some(descriptor);
            return Ok(());
        }
        let position = array
            .sparse_elements
            .binary_search_by_key(&array_index, |element| element.index)
            .map_err(|_| HeapError::AccountingInvariant)?;
        array.sparse_elements[position].descriptor = descriptor;
        Ok(())
    }

    fn find_array_element_location(
        &self,
        object_index: usize,
        array_index: u32,
    ) -> Result<Option<OwnPropertyLocation>, HeapError> {
        let array = match &self.slots[object_index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => array,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        if array_index < DENSE_ARRAY_LIMIT {
            let position = array_index as usize;
            return Ok(array
                .elements
                .get(position)
                .is_some_and(Option::is_some)
                .then_some(OwnPropertyLocation::DenseArrayElement(position)));
        }
        Ok(array
            .sparse_elements
            .binary_search_by_key(&array_index, |element| element.index)
            .ok()
            .map(OwnPropertyLocation::SparseArrayElement))
    }

    fn find_own_property(
        &self,
        index: usize,
        key: usize,
    ) -> Result<Option<OwnPropertyLocation>, HeapError> {
        if matches!(
            &self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind,
            CellKind::Array(_)
        ) && let Some(array_index) = self.array_index_from_atom(key)
        {
            return self.find_array_element_location(index, array_index);
        }

        Ok(self
            .object_data(index)?
            .properties
            .iter()
            .position(|property| property.key as usize == key)
            .map(OwnPropertyLocation::ObjectProperty))
    }

    fn own_property_descriptor(
        &self,
        object_index: usize,
        location: OwnPropertyLocation,
    ) -> Result<PropertyDescriptorData, HeapError> {
        match location {
            OwnPropertyLocation::ObjectProperty(position) => self
                .object_data(object_index)?
                .properties
                .get(position)
                .map(|property| property.descriptor)
                .ok_or(HeapError::AccountingInvariant),
            OwnPropertyLocation::DenseArrayElement(position) => match &self.slots[object_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array
                    .elements
                    .get(position)
                    .copied()
                    .flatten()
                    .ok_or(HeapError::AccountingInvariant),
                _ => Err(HeapError::InvalidObjectKind),
            },
            OwnPropertyLocation::SparseArrayElement(position) => match &self.slots[object_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array
                    .sparse_elements
                    .get(position)
                    .map(|element| element.descriptor)
                    .ok_or(HeapError::AccountingInvariant),
                _ => Err(HeapError::InvalidObjectKind),
            },
        }
    }

    fn set_own_property_descriptor(
        &mut self,
        object_index: usize,
        location: OwnPropertyLocation,
        descriptor: PropertyDescriptorData,
    ) -> Result<(), HeapError> {
        match location {
            OwnPropertyLocation::ObjectProperty(position) => {
                let property = self
                    .object_data_mut(object_index)?
                    .properties
                    .get_mut(position)
                    .ok_or(HeapError::AccountingInvariant)?;
                property.descriptor = descriptor;
                Ok(())
            }
            OwnPropertyLocation::DenseArrayElement(position) => {
                let array = match &mut self.slots[object_index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    CellKind::Array(array) => array,
                    _ => return Err(HeapError::InvalidObjectKind),
                };
                let slot = array
                    .elements
                    .get_mut(position)
                    .ok_or(HeapError::AccountingInvariant)?;
                *slot = Some(descriptor);
                Ok(())
            }
            OwnPropertyLocation::SparseArrayElement(position) => {
                let array = match &mut self.slots[object_index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    CellKind::Array(array) => array,
                    _ => return Err(HeapError::InvalidObjectKind),
                };
                let element = array
                    .sparse_elements
                    .get_mut(position)
                    .ok_or(HeapError::AccountingInvariant)?;
                element.descriptor = descriptor;
                Ok(())
            }
        }
    }

    fn remove_own_property(
        &mut self,
        object_index: usize,
        location: OwnPropertyLocation,
    ) -> Result<PropertyDescriptorData, HeapError> {
        match location {
            OwnPropertyLocation::ObjectProperty(position) => {
                let property = self
                    .object_data_mut(object_index)?
                    .properties
                    .remove(position);
                Ok(property.descriptor)
            }
            OwnPropertyLocation::DenseArrayElement(position) => {
                let array = match &mut self.slots[object_index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    CellKind::Array(array) => array,
                    _ => return Err(HeapError::InvalidObjectKind),
                };
                array
                    .elements
                    .get_mut(position)
                    .and_then(Option::take)
                    .ok_or(HeapError::AccountingInvariant)
            }
            OwnPropertyLocation::SparseArrayElement(position) => {
                let array = match &mut self.slots[object_index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    CellKind::Array(array) => array,
                    _ => return Err(HeapError::InvalidObjectKind),
                };
                Ok(array.sparse_elements.remove(position).descriptor)
            }
        }
    }

    fn insert_array_element(
        &mut self,
        object_index: usize,
        array_index: u32,
        descriptor: PropertyDescriptorData,
    ) -> Result<(), HeapError> {
        if array_index < DENSE_ARRAY_LIMIT {
            let required = array_index as usize + 1;
            let Self { budget, slots, .. } = self;
            let array = match &mut slots[object_index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array,
                _ => return Err(HeapError::InvalidObjectKind),
            };
            let current_length = array.elements.len();
            if required > current_length {
                reserve_vec(budget, &mut array.elements, required - current_length)?;
            }
            self.add_value_edge(object_index, descriptor.value)?;
            let array = match &mut self.slots[object_index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array,
                _ => return Err(HeapError::InvalidObjectKind),
            };
            if array.elements.len() < required {
                array.elements.resize(required, None);
            }
            array.elements[array_index as usize] = Some(descriptor);
            return Ok(());
        }

        let position = match &self.slots[object_index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => array
                .sparse_elements
                .binary_search_by_key(&array_index, |element| element.index)
                .unwrap_or_else(|position| position),
            _ => return Err(HeapError::InvalidObjectKind),
        };
        let Self { budget, slots, .. } = self;
        let array = match &mut slots[object_index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => array,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        reserve_vec(budget, &mut array.sparse_elements, 1)?;
        self.add_value_edge(object_index, descriptor.value)?;
        let array = match &mut self.slots[object_index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => array,
            _ => return Err(HeapError::InvalidObjectKind),
        };
        array.sparse_elements.insert(
            position,
            SparseArrayElement {
                index: array_index,
                descriptor,
            },
        );
        Ok(())
    }

    fn allocate_promise_record(&mut self, state: super::PromiseState) -> Result<Value, HeapError> {
        self.promises
            .try_reserve(1)
            .map_err(|_| HeapError::AllocationFailed)?;
        let value = self.allocate_object()?;
        let reference = value.gc_ref().ok_or(HeapError::AccountingInvariant)?;
        let accounting = self.charge_external_memory(std::mem::size_of::<super::PromiseRecord>())?;
        if self
            .promises
            .insert(
                reference,
                super::PromiseRecord {
                    state,
                    reactions: Vec::new(),
                    accounting,
                },
            )
            .is_some()
        {
            let _ = self.release_external_memory(accounting);
            return Err(HeapError::AccountingInvariant);
        }
        Ok(value)
    }

    /// Allocates a pending ECMAScript Promise.
    ///
    /// Settlement remains an explicit host/runtime operation; this method does
    /// not schedule work or introduce an executor.
    pub fn promise_pending(&mut self) -> Result<Value, HeapError> {
        self.allocate_promise_record(super::PromiseState::Pending)
    }

    /// Allocates an already fulfilled Promise for an ordinary JavaScript value.
    pub fn promise_resolve(&mut self, value: Value) -> Result<Value, HeapError> {
        if let Some(reference) = value.gc_ref()
            && self.promises.contains_key(&reference)
        {
            return Ok(value);
        }
        let promise = self.allocate_promise_record(super::PromiseState::Fulfilled(value))?;
        let index = self.object_index(promise)?;
        self.add_value_edge(index, value)?;
        Ok(promise)
    }

    /// Allocates an already rejected Promise.
    pub fn promise_reject(&mut self, reason: Value) -> Result<Value, HeapError> {
        let promise = self.allocate_promise_record(super::PromiseState::Rejected(reason))?;
        let index = self.object_index(promise)?;
        self.add_value_edge(index, reason)?;
        Ok(promise)
    }

    /// Returns true when a value is a Runtime-managed Promise object.
    #[must_use]
    pub fn is_promise(&self, value: Value) -> bool {
        value
            .gc_ref()
            .is_some_and(|reference| self.promises.contains_key(&reference))
    }

    /// Returns the current state of a Promise.
    pub fn promise_state(&self, promise: Value) -> Result<super::PromiseState, HeapError> {
        let reference = promise.gc_ref().ok_or(HeapError::NotObject)?;
        self.promises
            .get(&reference)
            .map(|record| record.state)
            .ok_or(HeapError::NotObject)
    }

    /// Creates a child Promise and attaches fulfillment/rejection reactions.
    ///
    /// If the source is already settled, the returned reaction must be queued
    /// by the embedding Host. Pending sources retain the reaction until settlement.
    pub fn promise_then(
        &mut self,
        promise: Value,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
    ) -> Result<(Value, Option<super::PromiseReaction>), HeapError> {
        let source = promise.gc_ref().ok_or(HeapError::NotObject)?;
        let state = self
            .promises
            .get(&source)
            .map(|record| record.state)
            .ok_or(HeapError::NotObject)?;
        let child = self.allocate_promise_record(super::PromiseState::Pending)?;

        match state {
            super::PromiseState::Pending => {
                let child_index = self.object_index(child)?;
                self.add_value_edge(child_index, promise)?;
                let source_index = self.validate_ref(source)?;
                if let Some(callback) = on_fulfilled {
                    self.add_value_edge(source_index, callback)?;
                }
                if let Some(callback) = on_rejected {
                    self.add_value_edge(source_index, callback)?;
                }
                self.add_value_edge(source_index, child)?;

                let accounting =
                    self.charge_external_memory(std::mem::size_of::<super::PromiseReaction>())?;
                let reserve_failed = self
                    .promises
                    .get_mut(&source)
                    .ok_or(HeapError::NotObject)?
                    .reactions
                    .try_reserve(1)
                    .is_err();
                if reserve_failed {
                    self.release_external_memory(accounting)?;
                    return Err(HeapError::AllocationFailed);
                }
                self.promises
                    .get_mut(&source)
                    .ok_or(HeapError::NotObject)?
                    .reactions
                    .push(super::ChargedPromiseReaction {
                        reaction: super::PromiseReaction {
                            on_fulfilled,
                            on_rejected,
                            argument: Value::undefined(),
                            child,
                            rejected: false,
                        },
                        accounting,
                    });
                Ok((child, None))
            }
            super::PromiseState::Fulfilled(argument) => Ok((
                child,
                Some(super::PromiseReaction {
                    on_fulfilled,
                    on_rejected,
                    argument,
                    child,
                    rejected: false,
                }),
            )),
            super::PromiseState::Rejected(argument) => Ok((
                child,
                Some(super::PromiseReaction {
                    on_fulfilled,
                    on_rejected,
                    argument,
                    child,
                    rejected: true,
                }),
            )),
        }
    }

    /// Adopts another Promise's eventual state into a pending target Promise.
    ///
    /// The source retains the target through a reaction record, so the target
    /// remains reachable until settlement. If the source is already settled,
    /// a reaction is returned for the host to enqueue as a microtask.
    pub fn promise_forward_to(
        &mut self,
        source: Value,
        target: Value,
    ) -> Result<Vec<super::PromiseReaction>, HeapError> {
        let source_ref = source.gc_ref().ok_or(HeapError::NotObject)?;
        let target_ref = target.gc_ref().ok_or(HeapError::NotObject)?;
        if source_ref == target_ref {
            return Err(HeapError::InvalidObjectKind);
        }
        let source_state = self
            .promises
            .get(&source_ref)
            .map(|record| record.state)
            .ok_or(HeapError::NotObject)?;
        let target_state = self
            .promises
            .get(&target_ref)
            .map(|record| record.state)
            .ok_or(HeapError::NotObject)?;
        if !matches!(target_state, super::PromiseState::Pending) {
            return Ok(Vec::new());
        }
        match source_state {
            super::PromiseState::Pending => {
                let source_index = self.validate_ref(source_ref)?;
                self.add_value_edge(source_index, target)?;
                let target_index = self.validate_ref(target_ref)?;
                self.add_value_edge(target_index, source)?;

                let accounting =
                    self.charge_external_memory(std::mem::size_of::<super::PromiseReaction>())?;
                let reserve_failed = self
                    .promises
                    .get_mut(&source_ref)
                    .ok_or(HeapError::NotObject)?
                    .reactions
                    .try_reserve(1)
                    .is_err();
                if reserve_failed {
                    self.release_external_memory(accounting)?;
                    return Err(HeapError::AllocationFailed);
                }
                self.promises
                    .get_mut(&source_ref)
                    .ok_or(HeapError::NotObject)?
                    .reactions
                    .push(super::ChargedPromiseReaction {
                        reaction: super::PromiseReaction {
                            on_fulfilled: None,
                            on_rejected: None,
                            argument: Value::undefined(),
                            child: target,
                            rejected: false,
                        },
                        accounting,
                    });
                Ok(Vec::new())
            }
            super::PromiseState::Fulfilled(argument) => Ok(vec![super::PromiseReaction {
                on_fulfilled: None,
                on_rejected: None,
                argument,
                child: target,
                rejected: false,
            }]),
            super::PromiseState::Rejected(argument) => Ok(vec![super::PromiseReaction {
                on_fulfilled: None,
                on_rejected: None,
                argument,
                child: target,
                rejected: true,
            }]),
        }
    }

    /// Settles a pending Promise and returns reactions in registration order.
    ///
    /// Repeated settlement attempts are ignored. The caller must enqueue each
    /// returned reaction as a PromiseJob before another GC safepoint.
    pub fn settle_promise(
        &mut self,
        promise: Value,
        state: super::PromiseState,
    ) -> Result<Vec<super::PromiseReaction>, HeapError> {
        if matches!(state, super::PromiseState::Pending) {
            return Err(HeapError::InvalidObjectKind);
        }
        let reference = promise.gc_ref().ok_or(HeapError::NotObject)?;
        let current = self
            .promises
            .get(&reference)
            .map(|record| record.state)
            .ok_or(HeapError::NotObject)?;
        if !matches!(current, super::PromiseState::Pending) {
            return Ok(Vec::new());
        }
        let value = match state {
            super::PromiseState::Fulfilled(value) | super::PromiseState::Rejected(value) => value,
            super::PromiseState::Pending => unreachable!("checked above"),
        };
        let index = self.validate_ref(reference)?;
        self.add_value_edge(index, value)?;
        let (reactions, retired, charges) = {
            let record = self
                .promises
                .get_mut(&reference)
                .ok_or(HeapError::NotObject)?;
            record.state = state;
            let charged = std::mem::take(&mut record.reactions);
            let mut reactions = Vec::with_capacity(charged.len());
            let mut retired = Vec::with_capacity(charged.len());
            let mut charges = Vec::with_capacity(charged.len());
            for item in charged {
                reactions.push(super::PromiseReaction {
                    argument: value,
                    rejected: matches!(state, super::PromiseState::Rejected(_)),
                    ..item.reaction
                });
                retired.push(item.reaction);
                charges.push(item.accounting);
            }
            (reactions, retired, charges)
        };
        for reaction in retired {
            self.remove_value_edge(index, reaction.child)?;
            let child_index = self.object_index(reaction.child)?;
            self.remove_value_edge(child_index, promise)?;
            if let Some(callback) = reaction.on_fulfilled {
                self.remove_value_edge(index, callback)?;
            }
            if let Some(callback) = reaction.on_rejected {
                self.remove_value_edge(index, callback)?;
            }
        }
        for charge in charges {
            self.release_external_memory(charge)?;
        }
        Ok(reactions)
    }

    fn add_value_edge(&mut self, parent_index: usize, value: Value) -> Result<(), HeapError> {
        if let Some(reference) = value.gc_ref() {
            let parent = GcRef {
                heap_id: self.heap_id,
                index: u32::try_from(parent_index).map_err(|_| HeapError::HeapCapacityExceeded)?,
                generation: self.slots[parent_index].generation,
            };
            self.add_edge_ref(parent, reference)?;
        }
        Ok(())
    }

    fn remove_value_edge(&mut self, parent_index: usize, value: Value) -> Result<(), HeapError> {
        if let Some(reference) = value.gc_ref() {
            let parent = GcRef {
                heap_id: self.heap_id,
                index: u32::try_from(parent_index).map_err(|_| HeapError::HeapCapacityExceeded)?,
                generation: self.slots[parent_index].generation,
            };
            self.remove_edge_ref(parent, reference)?;
        }
        Ok(())
    }

    fn replace_property_value(
        &mut self,
        index: usize,
        old: Value,
        new: Value,
    ) -> Result<(), HeapError> {
        if old.gc_ref() == new.gc_ref() {
            return Ok(());
        }
        self.add_value_edge(index, new)?;
        self.remove_value_edge(index, old)
    }

    fn define_assignment_property(
        &mut self,
        receiver: usize,
        key: usize,
        value: Value,
    ) -> Result<bool, HeapError> {
        if self.is_array_length_key(key)
            && matches!(
                &self.slots[receiver]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind,
                CellKind::Array(_)
            )
        {
            return self.define_array_length(receiver, PropertyDescriptor::value(value));
        }
        if let Some(location) = self.find_own_property(receiver, key)? {
            let current = self.own_property_descriptor(receiver, location)?;
            if !current.writable {
                return Ok(false);
            }
            self.replace_property_value(receiver, current.value, value)?;
            self.set_own_property_descriptor(
                receiver,
                location,
                PropertyDescriptorData { value, ..current },
            )?;
            return Ok(true);
        }
        if !self.object_data(receiver)?.extensible {
            return Ok(false);
        }
        if let Some(array_index) = self.array_index_from_atom(key)
            && let CellKind::Array(array) = &self.slots[receiver]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            && array_index >= array.length
            && !array.length_writable
        {
            return Ok(false);
        }
        if let Some(array_index) = self.array_index_from_atom(key)
            && matches!(
                &self.slots[receiver]
                    .cell
                    .as_ref()
                    .ok_or(HeapError::StaleReference)?
                    .kind,
                CellKind::Array(_)
            )
        {
            self.insert_array_element(
                receiver,
                array_index,
                PropertyDescriptorData {
                    value,
                    writable: true,
                    enumerable: true,
                    configurable: true,
                },
            )?;
            if let CellKind::Array(array) = &mut self.slots[receiver]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                array.length = array.length.max(array_index + 1);
            }
            return Ok(true);
        }

        self.reserve_object_properties(receiver, 1)?;
        self.add_value_edge(receiver, value)?;
        self.object_data_mut(receiver)?
            .properties
            .push(OwnProperty {
                key: key as u32,
                descriptor: PropertyDescriptorData {
                    value,
                    writable: true,
                    enumerable: true,
                    configurable: true,
                },
            });
        Ok(true)
    }

    fn shrink_array_elements(
        &mut self,
        object_index: usize,
        new_length: u32,
        make_read_only: bool,
    ) -> Result<bool, HeapError> {
        loop {
            let last_sparse = match &self.slots[object_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array.sparse_elements.last().copied(),
                _ => return Err(HeapError::InvalidObjectKind),
            };
            let Some(element) = last_sparse.filter(|element| element.index >= new_length) else {
                break;
            };
            if !element.descriptor.configurable {
                if let CellKind::Array(array) = &mut self.slots[object_index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    array.length = element.index + 1;
                    if make_read_only {
                        array.length_writable = false;
                    }
                }
                return Ok(false);
            }
            let removed = match &mut self.slots[object_index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array
                    .sparse_elements
                    .pop()
                    .ok_or(HeapError::AccountingInvariant)?,
                _ => return Err(HeapError::InvalidObjectKind),
            };
            self.remove_value_edge(object_index, removed.descriptor.value)?;
        }

        let dense_length = match &self.slots[object_index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => array.elements.len(),
            _ => return Err(HeapError::InvalidObjectKind),
        };
        let dense_shrink_to = (new_length as usize).min(dense_length);
        for position in (dense_shrink_to..dense_length).rev() {
            let descriptor = match &self.slots[object_index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Array(array) => array.elements[position],
                _ => return Err(HeapError::InvalidObjectKind),
            };
            let Some(descriptor) = descriptor else {
                continue;
            };
            let array_index = u32::try_from(position).map_err(|_| HeapError::SizeOverflow)?;
            if !descriptor.configurable {
                if let CellKind::Array(array) = &mut self.slots[object_index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?
                    .kind
                {
                    array.length = array_index + 1;
                    array.elements.truncate(position + 1);
                    if make_read_only {
                        array.length_writable = false;
                    }
                }
                return Ok(false);
            }
            if let CellKind::Array(array) = &mut self.slots[object_index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                array.elements[position] = None;
            }
            self.remove_value_edge(object_index, descriptor.value)?;
        }
        if let CellKind::Array(array) = &mut self.slots[object_index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            array.elements.truncate(dense_shrink_to);
        }
        Ok(true)
    }

    fn define_array_length(
        &mut self,
        index: usize,
        descriptor: PropertyDescriptor,
    ) -> Result<bool, HeapError> {
        let (old_length, old_writable) = match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Array(array) => (array.length, array.length_writable),
            _ => return Err(HeapError::InvalidObjectKind),
        };
        if descriptor.configurable == Some(true)
            || descriptor.enumerable == Some(true)
            || (!old_writable && descriptor.writable == Some(true))
        {
            return Ok(false);
        }
        let new_length = if let Some(value) = descriptor.value {
            let number = self.to_number(value)?;
            if !number.is_finite()
                || number < 0.0
                || number.fract() != 0.0
                || number > f64::from(u32::MAX)
            {
                return Err(HeapError::InvalidArrayLength);
            }
            Some(number as u32)
        } else {
            None
        };
        if let Some(new_length) = new_length {
            if !old_writable && new_length != old_length {
                return Ok(false);
            }
            if new_length < old_length
                && !self.shrink_array_elements(
                    index,
                    new_length,
                    descriptor.writable == Some(false),
                )?
            {
                return Ok(false);
            }
            if let CellKind::Array(array) = &mut self.slots[index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                array.length = new_length;
            }
        }
        if descriptor.writable == Some(false)
            && let CellKind::Array(array) = &mut self.slots[index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?
                .kind
        {
            array.length_writable = false;
        }
        Ok(true)
    }

    fn resolve_binding_storage(
        &self,
        mut environment: GcRef,
        binding: BindingId,
    ) -> Result<BindingStorage, HeapError> {
        for _ in 0..=self.slots.len() {
            let index = self.validate_ref(environment)?;
            let data = match &self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Environment(data) => data,
                _ => return Err(HeapError::InvalidObjectKind),
            };
            if let Some(found) = data.bindings.iter().find(|entry| entry.id == binding) {
                return Ok(found.storage);
            }
            let Some(parent) = data.parent else {
                return Err(HeapError::MissingBinding);
            };
            environment = parent;
        }
        Err(HeapError::PrototypeCycle)
    }

    fn find_environment_binding(
        &self,
        mut environment: GcRef,
        binding: BindingId,
    ) -> Result<(usize, usize), HeapError> {
        for _ in 0..=self.slots.len() {
            let index = self.validate_ref(environment)?;
            let data = match &self.slots[index]
                .cell
                .as_ref()
                .ok_or(HeapError::StaleReference)?
                .kind
            {
                CellKind::Environment(data) => data,
                _ => return Err(HeapError::InvalidObjectKind),
            };
            if let Some(position) = data.bindings.iter().position(|entry| entry.id == binding) {
                return Ok((index, position));
            }
            let Some(parent) = data.parent else {
                return Err(HeapError::MissingBinding);
            };
            environment = parent;
        }
        Err(HeapError::PrototypeCycle)
    }

    /// Allocates a cell and retries after collection when heap pressure blocks it.
    ///
    /// Every managed value captured by the cell factory must already be reachable
    /// through another root provider: the retry may collect for aggregate quota
    /// pressure and when the slot table reaches its single-allocation limit.
    fn allocate_cell_with_retry<F>(&mut self, make: F) -> Result<GcRef, HeapError>
    where
        F: Fn() -> CellKind,
    {
        match self.try_allocate_cell(make()) {
            Err(HeapError::QuotaExceeded { .. }) => {
                self.collect()?;
                self.try_allocate_cell(make())
            }
            Err(HeapError::AllocationTooLarge { .. }) if self.slot_table_needs_growth() => {
                // A full slot table may have no reusable slots until dead cells
                // are collected. Do not reject the allocation solely because
                // growing the backing Vec would exceed max_allocation_bytes.
                self.collect()?;
                self.try_allocate_cell(make())
            }
            result => result,
        }
    }

    fn scope_root_reference(
        &mut self,
        scope: super::ScopeToken,
        reference: GcRef,
    ) -> Result<(), HeapError> {
        self.check_scope(scope)?;
        self.validate_ref(reference)?;
        let index = self
            .scopes
            .len()
            .checked_sub(1)
            .ok_or(HeapError::InvalidScope)?;
        reserve_vec(&mut self.budget, &mut self.scopes[index].roots, 1)?;
        self.scopes[index]
            .roots
            .push(super::ScopeRoot::from_gc_ref(reference));
        Ok(())
    }

    fn frame_root_reference(
        &mut self,
        frame: super::FrameToken,
        reference: GcRef,
    ) -> Result<(), HeapError> {
        self.check_frame(frame)?;
        self.validate_ref(reference)?;
        let index = self
            .frames
            .len()
            .checked_sub(1)
            .ok_or(HeapError::InvalidFrame)?;
        reserve_vec(&mut self.budget, &mut self.frames[index].roots, 1)?;
        self.frames[index].roots.push(reference);
        Ok(())
    }

    /// Reserves object-edge capacity, collecting once when quota pressure requires it.
    ///
    /// The parent and any child values that will be linked must already be
    /// reachable through another root provider while this method may collect.
    fn reserve_edge_capacity(&mut self, parent: GcRef, additional: usize) -> Result<(), HeapError> {
        let index = self.validate_ref(parent)?;
        let reserve = {
            let Self { budget, slots, .. } = self;
            let cell = slots[index]
                .cell
                .as_mut()
                .ok_or(HeapError::StaleReference)?;
            reserve_vec(budget, &mut cell.edges, additional)
        };
        match reserve {
            Ok(()) => Ok(()),
            Err(HeapError::QuotaExceeded { .. }) => {
                self.collect()?;
                let index = self.validate_ref(parent)?;
                let Self { budget, slots, .. } = self;
                let cell = slots[index]
                    .cell
                    .as_mut()
                    .ok_or(HeapError::StaleReference)?;
                reserve_vec(budget, &mut cell.edges, additional)
            }
            Err(error) => Err(error),
        }
    }

    fn add_edge_ref(&mut self, parent: GcRef, child: GcRef) -> Result<(), HeapError> {
        let parent_index = self.validate_ref(parent)?;
        self.validate_ref(child)?;
        let cell = self.slots[parent_index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?;
        reserve_vec(&mut self.budget, &mut cell.edges, 1)?;
        cell.edges.push(child);
        Ok(())
    }

    fn remove_edge_ref(&mut self, parent: GcRef, child: GcRef) -> Result<(), HeapError> {
        let index = self.validate_ref(parent)?;
        let cell = self.slots[index]
            .cell
            .as_mut()
            .ok_or(HeapError::StaleReference)?;
        let position = cell
            .edges
            .iter()
            .position(|candidate| *candidate == child)
            .ok_or(HeapError::AccountingInvariant)?;
        cell.edges.remove(position);
        Ok(())
    }

    fn replace_cell_value(&mut self, cell: GcRef, old: Value, new: Value) -> Result<(), HeapError> {
        if old.gc_ref() == new.gc_ref() {
            return Ok(());
        }
        if let Some(reference) = new.gc_ref() {
            self.add_edge_ref(cell, reference)?;
        }
        if let Some(reference) = old.gc_ref() {
            self.remove_edge_ref(cell, reference)?;
        }
        Ok(())
    }

    fn value_for_object_ref(&self, reference: GcRef) -> Result<Value, HeapError> {
        let index = self.validate_ref(reference)?;
        match &self.slots[index]
            .cell
            .as_ref()
            .ok_or(HeapError::StaleReference)?
            .kind
        {
            CellKind::Function(_) => Ok(Value::from_function(reference)),
            CellKind::Object(_) | CellKind::Array(_) => Ok(Value::from_object(reference)),
            _ => Err(HeapError::NotObject),
        }
    }
}

fn number_to_property_string(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number == f64::INFINITY {
        return "Infinity".to_owned();
    }
    if number == f64::NEG_INFINITY {
        return "-Infinity".to_owned();
    }
    if number == 0.0 {
        return "0".to_owned();
    }
    let absolute = number.abs();
    if !(1e-6..1e21).contains(&absolute) {
        let scientific = format!("{number:e}");
        if let Some((mantissa, exponent)) = scientific.split_once('e') {
            let exp = exponent.parse::<i32>().unwrap_or(0);
            return format!("{mantissa}e{}{}", if exp >= 0 { "+" } else { "" }, exp);
        }
        scientific
    } else {
        number.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heap() -> Heap {
        Heap::new(super::super::HeapConfig::new(1024 * 1024, 256 * 1024)).unwrap()
    }

    fn key(heap: &mut Heap, text: &str) -> PropertyKey {
        heap.intern_property_key(text).unwrap()
    }

    #[test]
    fn managed_array_dense_and_sparse_paths_preserve_index_semantics() {
        let mut heap = heap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, array).unwrap();

        heap.write_array_element(array, 3, Value::number(30.0))
            .unwrap();
        heap.write_array_element(array, 1, Value::number(10.0))
            .unwrap();
        heap.write_array_element(array, 1024, Value::number(10240.0))
            .unwrap();
        assert_eq!(heap.array_length(array).unwrap(), 1025);
        assert_eq!(
            heap.read_array_element(array, 3).unwrap().as_number(),
            Some(30.0)
        );
        assert_eq!(
            heap.read_array_element(array, 1).unwrap().as_number(),
            Some(10.0)
        );
        assert_eq!(
            heap.read_array_element(array, 1024).unwrap().as_number(),
            Some(10240.0)
        );
        assert_eq!(
            heap.read_array_element(array, 2).unwrap().value_type(),
            ValueType::Undefined
        );
        let hole = key(&mut heap, "2");
        assert!(!heap.has_own_property(array, hole).unwrap());

        heap.set_element(array, Value::number(-0.0), Value::number(5.0))
            .unwrap();
        assert_eq!(
            heap.get_element(array, Value::number(0.0))
                .unwrap()
                .as_number(),
            Some(5.0)
        );
        heap.set_element(array, Value::number(3.0), Value::number(31.0))
            .unwrap();
        assert_eq!(
            heap.get_element(array, Value::number(3.0))
                .unwrap()
                .as_number(),
            Some(31.0)
        );

        let leading_zero = key(&mut heap, "01");
        let maximum_index = key(&mut heap, "4294967295");
        assert!(
            heap.define_own_property(
                array,
                leading_zero,
                PropertyDescriptor::value(Value::number(1.0)),
            )
            .unwrap()
        );
        assert!(
            heap.define_own_property(
                array,
                maximum_index,
                PropertyDescriptor::value(Value::number(2.0)),
            )
            .unwrap()
        );
        heap.write_array_element(array, u32::MAX - 1, Value::number(4_294_967_294.0))
            .unwrap();
        assert_eq!(heap.array_length(array).unwrap(), u32::MAX);
        assert_eq!(
            heap.get_element(array, Value::number(f64::from(u32::MAX - 1)))
                .unwrap()
                .as_number(),
            Some(4_294_967_294.0)
        );
        assert_eq!(
            heap.get_element(array, Value::number(f64::from(u32::MAX)))
                .unwrap()
                .as_number(),
            Some(2.0)
        );

        let names = |heap: &Heap, keys: &[PropertyKey]| {
            keys.iter()
                .map(|key| String::from_utf16(heap.property_key_utf16(*key).unwrap()).unwrap())
                .collect::<Vec<_>>()
        };
        let keys = heap.own_property_keys(array).unwrap();
        assert_eq!(
            names(&heap, &keys),
            vec![
                "0",
                "1",
                "3",
                "1024",
                "4294967294",
                "length",
                "01",
                "4294967295"
            ]
        );
        let (bounded, truncated) = heap.own_property_keys_bounded(array, 3).unwrap();
        assert_eq!(names(&heap, &bounded), vec!["0", "1", "3"]);
        assert!(truncated);
        let (bounded, truncated) = heap.own_property_keys_bounded(array, 5).unwrap();
        assert_eq!(
            names(&heap, &bounded),
            vec!["0", "1", "3", "1024", "4294967294"]
        );
        assert!(truncated);
        let (bounded, truncated) = heap.own_property_keys_bounded(array, 6).unwrap();
        assert_eq!(
            names(&heap, &bounded),
            vec!["0", "1", "3", "1024", "4294967294", "length"]
        );
        assert!(truncated);
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn managed_array_holes_fall_back_to_prototype_and_obey_descriptors() {
        let mut heap = heap();
        let prototype = heap.allocate_object().unwrap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, prototype).unwrap();
        heap.scope_root(roots, array).unwrap();

        let inherited = key(&mut heap, "2");
        assert!(
            heap.define_own_property(
                prototype,
                inherited,
                PropertyDescriptor::data(Value::number(20.0), true, true, true),
            )
            .unwrap()
        );
        let blocked = key(&mut heap, "5");
        assert!(
            heap.define_own_property(
                prototype,
                blocked,
                PropertyDescriptor::data(Value::number(50.0), false, true, true),
            )
            .unwrap()
        );
        assert!(heap.set_prototype_of(array, Some(prototype)).unwrap());

        assert_eq!(
            heap.get_element(array, Value::number(2.0))
                .unwrap()
                .as_number(),
            Some(20.0)
        );
        heap.set_element(array, Value::number(2.0), Value::number(22.0))
            .unwrap();
        assert_eq!(heap.array_length(array).unwrap(), 3);
        assert!(heap.has_own_property(array, inherited).unwrap());
        assert_eq!(
            heap.get_element(array, Value::number(2.0))
                .unwrap()
                .as_number(),
            Some(22.0)
        );
        assert_eq!(
            heap.get_property(prototype, inherited).unwrap().as_number(),
            Some(20.0)
        );

        assert_eq!(
            heap.set_element(array, Value::number(5.0), Value::number(55.0)),
            Err(HeapError::ReadOnlyProperty)
        );
        assert_eq!(heap.array_length(array).unwrap(), 3);
        assert!(!heap.has_own_property(array, blocked).unwrap());
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn element_operations_fall_back_to_ordinary_property_semantics_for_objects() {
        let mut heap = heap();
        let prototype = heap.allocate_object().unwrap();
        let object = heap.allocate_object().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, prototype).unwrap();
        heap.scope_root(roots, object).unwrap();

        let element = key(&mut heap, "1");
        assert!(
            heap.define_own_property(
                prototype,
                element,
                PropertyDescriptor::data(Value::number(20.0), true, true, true),
            )
            .unwrap()
        );
        assert!(heap.set_prototype_of(object, Some(prototype)).unwrap());

        assert_eq!(
            heap.get_element(object, Value::number(1.0))
                .unwrap()
                .as_number(),
            Some(20.0),
            "non-Array element reads must use ordinary inherited-property lookup"
        );
        heap.set_element(object, Value::number(1.0), Value::number(42.0))
            .unwrap();
        assert!(heap.has_own_property(object, element).unwrap());
        assert_eq!(
            heap.get_element(object, Value::number(1.0))
                .unwrap()
                .as_number(),
            Some(42.0)
        );
        assert_eq!(
            heap.get_property(prototype, element).unwrap().as_number(),
            Some(20.0),
            "ordinary object assignment must not mutate its prototype"
        );
        heap.close_scope(roots).unwrap();
    }
    #[test]
    fn managed_array_sparse_shrink_deletes_descending_and_stops_at_blocker() {
        let mut heap = heap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, array).unwrap();
        let dense = key(&mut heap, "3");
        let sparse_blocker = key(&mut heap, "1024");
        let sparse_above = key(&mut heap, "2048");
        let length = key(&mut heap, "length");

        assert!(
            heap.define_own_property(array, dense, PropertyDescriptor::value(Value::number(3.0)),)
                .unwrap()
        );
        assert!(
            heap.define_own_property(
                array,
                sparse_blocker,
                PropertyDescriptor::data(Value::number(1024.0), true, true, false),
            )
            .unwrap()
        );
        assert!(
            heap.define_own_property(
                array,
                sparse_above,
                PropertyDescriptor::data(Value::number(2048.0), true, true, true),
            )
            .unwrap()
        );
        assert_eq!(heap.array_length(array).unwrap(), 2049);

        assert!(
            !heap
                .define_own_property(
                    array,
                    length,
                    PropertyDescriptor {
                        value: Some(Value::number(0.0)),
                        writable: Some(false),
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert_eq!(heap.array_length(array).unwrap(), 1025);
        assert!(heap.has_own_property(array, dense).unwrap());
        assert!(heap.has_own_property(array, sparse_blocker).unwrap());
        assert!(!heap.has_own_property(array, sparse_above).unwrap());
        assert!(
            !heap
                .get_own_property_descriptor(array, length)
                .unwrap()
                .unwrap()
                .writable
        );
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn managed_array_elements_keep_gc_edges_and_release_them_on_delete_and_shrink() {
        let mut heap = heap();
        let array = heap.allocate_array().unwrap();
        let dense_child = heap.allocate_object().unwrap();
        let sparse_child = heap.allocate_object().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, array).unwrap();

        heap.write_array_element(array, 0, dense_child).unwrap();
        let sparse = key(&mut heap, "1024");
        assert!(
            heap.define_own_property(
                array,
                sparse,
                PropertyDescriptor::data(sparse_child, true, true, true),
            )
            .unwrap()
        );

        let live = heap.collect().unwrap();
        assert!(live.marked_objects >= 3);
        let retained_dense_child = heap.read_array_element(array, 0).unwrap();
        let retained_sparse_child = heap.read_array_element(array, 1024).unwrap();
        assert!(
            heap.strict_equal(retained_dense_child, dense_child)
                .unwrap()
        );
        assert!(
            heap.strict_equal(retained_sparse_child, sparse_child)
                .unwrap()
        );

        let dense = key(&mut heap, "0");
        assert!(heap.delete_property(array, dense).unwrap());
        let after_delete = heap.collect().unwrap();
        assert!(after_delete.reclaimed_objects >= 1);
        assert_eq!(
            heap.read_array_element(array, 0).unwrap().value_type(),
            ValueType::Undefined
        );
        let retained_sparse_child = heap.read_array_element(array, 1024).unwrap();
        assert!(
            heap.strict_equal(retained_sparse_child, sparse_child)
                .unwrap()
        );

        let length = key(&mut heap, "length");
        assert!(
            heap.define_own_property(array, length, PropertyDescriptor::value(Value::number(0.0)))
                .unwrap()
        );
        let after_shrink = heap.collect().unwrap();
        assert!(after_shrink.reclaimed_objects >= 1);
        assert_eq!(heap.array_length(array).unwrap(), 0);
        assert_eq!(
            heap.read_array_element(array, 1024).unwrap().value_type(),
            ValueType::Undefined
        );
        let retained_array_bytes = heap.stats().used_bytes;
        heap.close_scope(roots).unwrap();
        let reclaimed_array = heap.collect().unwrap();
        assert_eq!(reclaimed_array.reclaimed_objects, 1);
        assert!(heap.stats().used_bytes < retained_array_bytes);
    }

    #[test]
    fn allocations_collect_unreachable_cells_before_slot_table_single_allocation_limit() {
        #[derive(Clone, Copy)]
        enum AllocationKind {
            Object,
            Array,
            Function,
            Utf16String,
            String,
        }

        for kind in [
            AllocationKind::Object,
            AllocationKind::Array,
            AllocationKind::Function,
            AllocationKind::Utf16String,
            AllocationKind::String,
        ] {
            // Allow every tested cell payload, but reject growing four slots to five.
            let slot_limit = std::mem::size_of::<super::super::HeapSlot>() * 5 - 1;
            let mut heap = Heap::new(super::super::HeapConfig::new(16 * 1024, slot_limit)).unwrap();
            let roots = heap.open_scope().unwrap();

            let live = heap.allocate_object().unwrap();
            heap.scope_root(roots, live).unwrap();
            for _ in 0..3 {
                heap.allocate_object().unwrap();
            }
            assert_eq!(heap.slots.len(), 4);
            assert_eq!(heap.slots.capacity(), 4);
            assert_eq!(heap.stats().live_objects, 4);

            let next = match kind {
                AllocationKind::Object => heap.allocate_object().unwrap(),
                AllocationKind::Array => heap.allocate_array().unwrap(),
                AllocationKind::Function => heap.allocate_function().unwrap(),
                AllocationKind::Utf16String => heap.allocate_string_utf16(&[0x0061]).unwrap(),
                AllocationKind::String => heap.allocate_string("a").unwrap(),
            };

            assert_eq!(heap.stats().collections, 1);
            assert_eq!(heap.stats().reclaimed_objects, 3);
            assert_eq!(heap.stats().live_objects, 2);
            assert!(heap.validate_value(live).is_ok());
            assert!(heap.validate_value(next).is_ok());
            assert_eq!(heap.slots.len(), 4, "a reclaimed slot is reused");

            heap.close_scope(roots).unwrap();
        }
    }

    #[test]
    fn managed_array_dense_growth_fails_atomically_under_allocation_limit() {
        let mut heap = Heap::new(super::super::HeapConfig::new(64 * 1024, 512)).unwrap();
        let array = heap.allocate_array().unwrap();
        let index = key(&mut heap, "1023");
        let before = heap.stats().used_bytes;

        assert!(matches!(
            heap.define_own_property(array, index, PropertyDescriptor::value(Value::number(1.0)),),
            Err(HeapError::AllocationTooLarge { .. })
        ));
        assert_eq!(heap.stats().used_bytes, before);
        assert_eq!(heap.array_length(array).unwrap(), 0);
        assert!(!heap.has_own_property(array, index).unwrap());
    }

    #[test]
    fn ordinary_properties_prototypes_descriptors_and_receiver_are_shared() {
        let mut heap = heap();
        let prototype = heap.allocate_object().unwrap();
        let object = heap.allocate_object().unwrap();
        let receiver = heap.allocate_object().unwrap();
        let roots = heap.open_scope().unwrap();
        for value in [prototype, object, receiver] {
            heap.scope_root(roots, value).unwrap();
        }
        let x = key(&mut heap, "x");
        assert!(
            heap.define_own_property(
                prototype,
                x,
                PropertyDescriptor::data(Value::number(1.0), true, true, false)
            )
            .unwrap()
        );
        assert!(heap.set_prototype_of(object, Some(prototype)).unwrap());
        assert_eq!(heap.get_property(object, x).unwrap().as_number(), Some(1.0));
        assert!(
            heap.set_property_with_receiver(object, x, Value::number(2.0), receiver)
                .unwrap()
        );
        assert_eq!(
            heap.get_property(prototype, x).unwrap().as_number(),
            Some(1.0)
        );
        assert_eq!(
            heap.get_property(receiver, x).unwrap().as_number(),
            Some(2.0)
        );
        assert!(!heap.delete_property(prototype, x).unwrap());
        assert!(!heap.set_prototype_of(prototype, Some(object)).unwrap());
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn non_configurable_and_non_extensible_properties_reject_mutation() {
        let mut heap = heap();
        let object = heap.allocate_object().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, object).unwrap();
        let fixed = key(&mut heap, "fixed");
        assert!(
            heap.define_own_property(
                object,
                fixed,
                PropertyDescriptor::data(Value::number(3.0), false, false, false)
            )
            .unwrap()
        );
        assert!(
            !heap
                .define_own_property(object, fixed, PropertyDescriptor::value(Value::number(4.0)))
                .unwrap()
        );
        assert!(
            !heap
                .set_property(object, fixed, Value::number(4.0))
                .unwrap()
        );
        assert!(!heap.delete_property(object, fixed).unwrap());
        heap.prevent_extensions(object).unwrap();
        let other = key(&mut heap, "other");
        assert!(
            !heap
                .define_own_property(object, other, PropertyDescriptor::value(Value::number(1.0)))
                .unwrap()
        );
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn property_key_conversion_uses_ecmascript_number_format_boundaries() {
        let mut heap = heap();
        let cases = [
            (Value::number(-0.0), "0"),
            (Value::number(f64::NAN), "NaN"),
            (Value::number(f64::INFINITY), "Infinity"),
            (Value::number(f64::NEG_INFINITY), "-Infinity"),
            (Value::number(1e-6), "0.000001"),
            (Value::number(1e-7), "1e-7"),
            (Value::number(1e20), "100000000000000000000"),
            (Value::number(1e21), "1e+21"),
        ];
        for (value, expected) in cases {
            let key = heap.to_property_key(value).unwrap();
            let actual = String::from_utf16(heap.property_key_utf16(key).unwrap()).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn string_property_key_conversion_preserves_unpaired_surrogates() {
        let mut heap = heap();
        let string = heap.allocate_string_utf16(&[0x0061, 0xD800]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, string).unwrap();

        let key = heap.to_property_key(string).unwrap();
        assert_eq!(heap.property_key_utf16(key).unwrap(), &[0x0061, 0xD800]);
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn own_property_keys_order_indices_then_strings_and_array_length() {
        let mut heap = heap();
        let object = heap.allocate_object().unwrap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, object).unwrap();
        heap.scope_root(roots, array).unwrap();

        for name in ["tail", "10", "2", "01", "4294967295", "0"] {
            let key = heap.intern_property_key(name).unwrap();
            assert!(heap.set_property(object, key, Value::undefined()).unwrap());
        }
        let names = heap
            .own_property_keys(object)
            .unwrap()
            .iter()
            .map(|key| String::from_utf16(heap.property_key_utf16(*key).unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["0", "2", "10", "tail", "01", "4294967295"]);

        let one = heap.intern_property_key("1").unwrap();
        let three = heap.intern_property_key("3").unwrap();
        let extra = heap.intern_property_key("extra").unwrap();
        assert!(heap.set_property(array, three, Value::undefined()).unwrap());
        assert!(heap.set_property(array, extra, Value::undefined()).unwrap());
        assert!(heap.set_property(array, one, Value::undefined()).unwrap());
        let names = heap
            .own_property_keys(array)
            .unwrap()
            .iter()
            .map(|key| String::from_utf16(heap.property_key_utf16(*key).unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["1", "3", "length", "extra"]);
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn bounded_own_property_keys_preserve_order_and_limit_results() {
        let mut heap = heap();
        let object = heap.allocate_object().unwrap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, object).unwrap();
        heap.scope_root(roots, array).unwrap();

        for name in ["tail", "10", "2", "01", "4294967295", "0", "later"] {
            let key = heap.intern_property_key(name).unwrap();
            assert!(heap.set_property(object, key, Value::undefined()).unwrap());
        }
        let names = |heap: &Heap, keys: &[PropertyKey]| {
            keys.iter()
                .map(|key| String::from_utf16(heap.property_key_utf16(*key).unwrap()).unwrap())
                .collect::<Vec<_>>()
        };

        let (keys, truncated) = heap.own_property_keys_bounded(object, 3).unwrap();
        assert_eq!(names(&heap, &keys), vec!["0", "2", "10"]);
        assert!(truncated);

        let (keys, truncated) = heap.own_property_keys_bounded(object, 5).unwrap();
        assert_eq!(names(&heap, &keys), vec!["0", "2", "10", "tail", "01"]);
        assert!(truncated);

        let (keys, truncated) = heap.own_property_keys_bounded(object, 8).unwrap();
        assert_eq!(
            names(&heap, &keys),
            vec!["0", "2", "10", "tail", "01", "4294967295", "later"]
        );
        assert!(!truncated);

        let (keys, truncated) = heap.own_property_keys_bounded(object, 0).unwrap();
        assert!(keys.is_empty());
        assert!(truncated);

        for name in ["3", "extra", "1", "tail"] {
            let key = heap.intern_property_key(name).unwrap();
            assert!(heap.set_property(array, key, Value::undefined()).unwrap());
        }
        let (keys, truncated) = heap.own_property_keys_bounded(array, 3).unwrap();
        assert_eq!(names(&heap, &keys), vec!["1", "3", "length"]);
        assert!(truncated);

        let (keys, truncated) = heap.own_property_keys_bounded(array, 5).unwrap();
        assert_eq!(
            names(&heap, &keys),
            vec!["1", "3", "length", "extra", "tail"]
        );
        assert!(!truncated);
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn inherited_length_assignment_uses_array_receiver_semantics() {
        let mut heap = heap();
        let prototype = heap.allocate_object().unwrap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, prototype).unwrap();
        heap.scope_root(roots, array).unwrap();
        let length = key(&mut heap, "length");
        assert!(
            heap.define_own_property(
                prototype,
                length,
                PropertyDescriptor::data(Value::number(8.0), true, true, true),
            )
            .unwrap()
        );

        assert!(
            heap.set_property_with_receiver(prototype, length, Value::number(2.0), array)
                .unwrap()
        );
        assert_eq!(heap.array_length(array).unwrap(), 2);
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn sparse_arrays_preserve_holes_and_length_semantics() {
        let mut heap = heap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, array).unwrap();
        let zero = key(&mut heap, "0");
        let two = key(&mut heap, "2");
        let length = key(&mut heap, "length");
        assert!(heap.set_property(array, zero, Value::number(10.0)).unwrap());
        assert!(heap.set_property(array, two, Value::number(30.0)).unwrap());
        assert_eq!(heap.array_length(array).unwrap(), 3);
        assert!(heap.delete_property(array, zero).unwrap());
        assert_eq!(heap.array_length(array).unwrap(), 3);
        assert!(!heap.has_own_property(array, zero).unwrap());
        assert_eq!(
            heap.get_property(array, zero).unwrap().value_type(),
            ValueType::Undefined
        );
        assert_eq!(
            heap.get_property(array, length).unwrap().as_number(),
            Some(3.0)
        );
        assert!(
            heap.define_own_property(array, length, PropertyDescriptor::value(Value::number(1.0)))
                .unwrap()
        );
        assert_eq!(heap.array_length(array).unwrap(), 1);
        assert!(!heap.has_own_property(array, two).unwrap());
        assert_eq!(
            heap.define_own_property(
                array,
                length,
                PropertyDescriptor::value(Value::number(-1.0))
            ),
            Err(HeapError::InvalidArrayLength)
        );
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn array_length_failed_shrink_keeps_blocking_index_and_applies_read_only_flag() {
        let mut heap = heap();
        let array = heap.allocate_array().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, array).unwrap();
        let index = key(&mut heap, "3");
        let length = key(&mut heap, "length");
        assert!(
            heap.define_own_property(
                array,
                index,
                PropertyDescriptor::data(Value::number(3.0), true, true, false),
            )
            .unwrap()
        );
        assert_eq!(heap.array_length(array).unwrap(), 4);

        assert!(
            !heap
                .define_own_property(
                    array,
                    length,
                    PropertyDescriptor {
                        value: Some(Value::number(1.0)),
                        writable: Some(false),
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert_eq!(heap.array_length(array).unwrap(), 4);
        let descriptor = heap
            .get_own_property_descriptor(array, length)
            .unwrap()
            .unwrap();
        assert!(!descriptor.writable);
        assert!(
            !heap
                .set_property(array, length, Value::number(2.0))
                .unwrap()
        );
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn property_edges_keep_children_alive_and_release_them_after_delete() {
        let mut heap = heap();
        let owner = heap.allocate_object().unwrap();
        let child = heap.allocate_object().unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, owner).unwrap();
        let child_key = key(&mut heap, "child");
        assert!(heap.set_property(owner, child_key, child).unwrap());

        // The owner is the only explicit root; the graph edge retains the child.
        let report = heap.collect().unwrap();
        assert!(report.marked_objects >= 2);
        let found = heap.get_property(owner, child_key).unwrap();
        assert!(heap.strict_equal(found, child).unwrap());

        assert!(heap.delete_property(owner, child_key).unwrap());
        let report = heap.collect().unwrap();
        assert!(report.reclaimed_objects >= 1);
        assert!(matches!(heap.get_property(owner, child_key), Ok(value) if value.is_undefined()));
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn property_atoms_preserve_utf16_and_reject_foreign_heap_keys() {
        let mut first = heap();
        let mut second = heap();
        let key = first.intern_property_key_utf16(&[0x0061, 0xD800]).unwrap();
        let duplicate = first.intern_property_key_utf16(&[0x0061, 0xD800]).unwrap();
        assert_eq!(key, duplicate);
        assert_eq!(first.property_key_utf16(key).unwrap(), &[0x0061, 0xD800]);
        let object = second.allocate_object().unwrap();
        assert!(matches!(
            second.get_property(object, key),
            Err(HeapError::WrongHeap)
        ));
    }

    #[test]
    fn closure_cell_captures_share_mutations_and_value_captures_copy() {
        let mut heap = heap();
        let outer = heap
            .create_environment(
                None,
                &[
                    BindingDefinition::mutable(BindingId(1), Value::number(1.0)),
                    BindingDefinition::immutable(BindingId(2), Value::number(5.0)),
                ],
            )
            .unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root_environment(roots, outer).unwrap();
        let definition = FunctionDefinition {
            id: FunctionId(7),
            parameters: vec![BindingDefinition::mutable(BindingId(3), Value::undefined())],
            locals: Vec::new(),
            captures: vec![
                CaptureDefinition {
                    source: BindingId(1),
                    alias: BindingId(11),
                    mode: CaptureMode::Cell,
                },
                CaptureDefinition {
                    source: BindingId(2),
                    alias: BindingId(12),
                    mode: CaptureMode::Value,
                },
            ],
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let closure = heap
            .create_closure(&definition, outer, Value::undefined())
            .unwrap();
        heap.scope_root(roots, closure).unwrap();
        let activation = heap
            .enter_function_call(
                closure,
                &definition,
                Value::undefined(),
                &[Value::number(9.0)],
                Value::undefined(),
            )
            .unwrap();
        assert_eq!(
            heap.load_binding(activation.environment(), BindingId(3))
                .unwrap()
                .as_number(),
            Some(9.0)
        );
        heap.store_binding(activation.environment(), BindingId(11), Value::number(2.0))
            .unwrap();
        assert_eq!(
            heap.load_binding(outer, BindingId(1)).unwrap().as_number(),
            Some(2.0)
        );
        assert_eq!(
            heap.load_binding(activation.environment(), BindingId(12))
                .unwrap()
                .as_number(),
            Some(5.0)
        );
        assert!(heap.collect().unwrap().marked_objects >= 4);
        heap.leave_function_call(activation).unwrap();
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn returned_closure_keeps_captures_alive_after_outer_environment_collection() {
        let mut heap = heap();
        let outer = heap
            .create_environment(
                None,
                &[
                    BindingDefinition::mutable(BindingId(1), Value::number(1.0)),
                    BindingDefinition::immutable(BindingId(2), Value::number(5.0)),
                ],
            )
            .unwrap();
        let outer_roots = heap.open_scope().unwrap();
        heap.scope_root_environment(outer_roots, outer).unwrap();
        let definition = FunctionDefinition {
            id: FunctionId(10),
            parameters: vec![BindingDefinition::mutable(BindingId(3), Value::undefined())],
            locals: Vec::new(),
            captures: vec![
                CaptureDefinition {
                    source: BindingId(1),
                    alias: BindingId(11),
                    mode: CaptureMode::Cell,
                },
                CaptureDefinition {
                    source: BindingId(2),
                    alias: BindingId(12),
                    mode: CaptureMode::Value,
                },
            ],
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let closure = heap
            .create_closure(&definition, outer, Value::undefined())
            .unwrap();

        // Model returning the closure: the enclosing function's environment
        // ceases to be rooted, while the returned function remains reachable.
        heap.close_scope(outer_roots).unwrap();
        let closure_roots = heap.open_scope().unwrap();
        heap.scope_root(closure_roots, closure).unwrap();
        let collection = heap.collect().unwrap();
        assert!(collection.reclaimed_objects >= 1);

        let first_call = heap
            .enter_function_call(
                closure,
                &definition,
                Value::undefined(),
                &[Value::number(9.0)],
                Value::undefined(),
            )
            .unwrap();
        assert_eq!(
            heap.load_binding(first_call.environment(), BindingId(3))
                .unwrap()
                .as_number(),
            Some(9.0)
        );
        assert_eq!(
            heap.load_binding(first_call.environment(), BindingId(11))
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        heap.store_binding(first_call.environment(), BindingId(11), Value::number(2.0))
            .unwrap();
        heap.leave_function_call(first_call).unwrap();
        heap.collect().unwrap();

        // A later invocation observes the same captured mutable cell even
        // after the previous activation and original environment were swept.
        let second_call = heap
            .enter_function_call(
                closure,
                &definition,
                Value::undefined(),
                &[Value::number(10.0)],
                Value::undefined(),
            )
            .unwrap();
        assert_eq!(
            heap.load_binding(second_call.environment(), BindingId(3))
                .unwrap()
                .as_number(),
            Some(10.0)
        );
        assert_eq!(
            heap.load_binding(second_call.environment(), BindingId(11))
                .unwrap()
                .as_number(),
            Some(2.0)
        );
        assert_eq!(
            heap.load_binding(second_call.environment(), BindingId(12))
                .unwrap()
                .as_number(),
            Some(5.0)
        );
        heap.leave_function_call(second_call).unwrap();
        heap.close_scope(closure_roots).unwrap();
    }

    #[test]
    fn nested_function_activations_keep_parent_frames_rooted_during_collection() {
        let mut heap = heap();
        let outer_environment = heap.create_environment(None, &[]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root_environment(roots, outer_environment)
            .unwrap();

        let outer_definition = FunctionDefinition {
            id: FunctionId(20),
            parameters: vec![BindingDefinition::mutable(BindingId(1), Value::undefined())],
            locals: Vec::new(),
            captures: Vec::new(),
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let outer_function = heap
            .create_closure(&outer_definition, outer_environment, Value::undefined())
            .unwrap();
        heap.scope_root(roots, outer_function).unwrap();
        let outer_call = heap
            .enter_function_call(
                outer_function,
                &outer_definition,
                Value::undefined(),
                &[Value::number(42.0)],
                Value::undefined(),
            )
            .unwrap();

        let inner_definition = FunctionDefinition {
            id: FunctionId(21),
            parameters: vec![BindingDefinition::mutable(BindingId(2), Value::undefined())],
            locals: Vec::new(),
            captures: vec![CaptureDefinition {
                source: BindingId(1),
                alias: BindingId(11),
                mode: CaptureMode::Cell,
            }],
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let inner_function = heap
            .create_closure(
                &inner_definition,
                outer_call.environment(),
                Value::undefined(),
            )
            .unwrap();
        heap.scope_root(roots, inner_function).unwrap();
        let inner_call = heap
            .enter_function_call(
                inner_function,
                &inner_definition,
                Value::undefined(),
                &[Value::number(7.0)],
                Value::undefined(),
            )
            .unwrap();

        let report = heap.collect().unwrap();
        assert!(report.marked_objects >= 6);
        assert_eq!(
            heap.load_binding(outer_call.environment(), BindingId(1))
                .unwrap()
                .as_number(),
            Some(42.0)
        );
        assert_eq!(
            heap.load_binding(inner_call.environment(), BindingId(2))
                .unwrap()
                .as_number(),
            Some(7.0)
        );
        assert_eq!(
            heap.load_binding(inner_call.environment(), BindingId(11))
                .unwrap()
                .as_number(),
            Some(42.0)
        );
        heap.store_binding(inner_call.environment(), BindingId(11), Value::number(99.0))
            .unwrap();
        assert_eq!(
            heap.load_binding(outer_call.environment(), BindingId(1))
                .unwrap()
                .as_number(),
            Some(99.0)
        );

        heap.leave_function_call(inner_call).unwrap();
        heap.collect().unwrap();
        assert_eq!(
            heap.load_binding(outer_call.environment(), BindingId(1))
                .unwrap()
                .as_number(),
            Some(99.0)
        );
        heap.leave_function_call(outer_call).unwrap();
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn closure_exposes_function_table_identity_and_unbound_function_is_not_callable() {
        let mut heap = heap();
        let outer = heap.create_environment(None, &[]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root_environment(roots, outer).unwrap();

        let unbound = heap.allocate_function().unwrap();
        heap.scope_root(roots, unbound).unwrap();
        assert!(matches!(
            heap.function_id(unbound),
            Err(HeapError::NotCallable)
        ));
        assert!(!heap.is_constructable_function(unbound).unwrap());

        let definition = FunctionDefinition {
            id: FunctionId(33),
            parameters: Vec::new(),
            locals: Vec::new(),
            captures: Vec::new(),
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let closure = heap
            .create_closure(&definition, outer, Value::undefined())
            .unwrap();
        heap.scope_root(roots, closure).unwrap();
        assert_eq!(heap.function_id(closure).unwrap(), definition.id);
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn arrow_uses_lexical_receiver_and_does_not_root_ignored_call_receiver() {
        let mut heap = heap();
        let lexical_this = heap.allocate_object().unwrap();
        let ignored_call_this = heap.allocate_object().unwrap();
        let outer = heap.create_environment(None, &[]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, lexical_this).unwrap();
        heap.scope_root_environment(roots, outer).unwrap();

        let definition = FunctionDefinition {
            id: FunctionId(34),
            parameters: Vec::new(),
            locals: Vec::new(),
            captures: Vec::new(),
            kind: FunctionKind::Arrow,
            strict: false,
        };
        let arrow = heap
            .create_closure(&definition, outer, lexical_this)
            .unwrap();
        heap.scope_root(roots, arrow).unwrap();
        assert!(!heap.is_constructable_function(arrow).unwrap());
        let prototype_key = heap.intern_property_key("prototype").unwrap();
        assert!(!heap.has_own_property(arrow, prototype_key).unwrap());
        assert!(
            heap.get_property(arrow, prototype_key)
                .unwrap()
                .is_undefined()
        );
        let activation = heap
            .enter_function_call(
                arrow,
                &definition,
                ignored_call_this,
                &[],
                Value::undefined(),
            )
            .unwrap();

        let report = heap.collect().unwrap();
        assert!(report.reclaimed_objects >= 1);
        assert!(
            heap.strict_equal(activation.this_value(), lexical_this)
                .unwrap()
        );
        heap.leave_function_call(activation).unwrap();
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn ordinary_function_does_not_capture_or_retain_lexical_this() {
        let mut heap = heap();
        let outer = heap.create_environment(None, &[]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root_environment(roots, outer).unwrap();

        let unused_lexical_this = heap.allocate_object().unwrap();
        let definition = FunctionDefinition {
            id: FunctionId(35),
            parameters: Vec::new(),
            locals: Vec::new(),
            captures: Vec::new(),
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let function = heap
            .create_closure(&definition, outer, unused_lexical_this)
            .unwrap();
        heap.scope_root(roots, function).unwrap();
        assert!(heap.is_constructable_function(function).unwrap());

        let entry = heap
            .create_execution_entry_closure(&definition, outer, Value::undefined())
            .unwrap();
        heap.scope_root(roots, entry).unwrap();
        assert!(
            !heap.is_constructable_function(entry).unwrap(),
            "internal execution entry closures are callable but are not JavaScript constructors"
        );

        let prototype_key = heap.intern_property_key("prototype").unwrap();
        assert!(!heap.has_own_property(entry, prototype_key).unwrap());
        let constructor_key = heap.intern_property_key("constructor").unwrap();
        let prototype = heap.get_property(function, prototype_key).unwrap();
        assert_eq!(prototype.value_type(), ValueType::Object);
        let prototype_descriptor = heap
            .get_own_property_descriptor(function, prototype_key)
            .unwrap()
            .expect("ordinary functions own their default prototype");
        assert!(prototype_descriptor.writable);
        assert!(!prototype_descriptor.enumerable);
        assert!(!prototype_descriptor.configurable);
        let constructor = heap.get_property(prototype, constructor_key).unwrap();
        assert!(heap.strict_equal(function, constructor).unwrap());
        let constructor_descriptor = heap
            .get_own_property_descriptor(prototype, constructor_key)
            .unwrap()
            .expect("default prototype points back to its constructor");
        assert!(constructor_descriptor.writable);
        assert!(!constructor_descriptor.enumerable);
        assert!(constructor_descriptor.configurable);

        let report = heap.collect().unwrap();
        assert!(report.reclaimed_objects >= 1);
        let retained_prototype = heap.get_property(function, prototype_key).unwrap();
        assert!(heap.strict_equal(prototype, retained_prototype).unwrap());
        let retained_constructor = heap
            .get_property(retained_prototype, constructor_key)
            .unwrap();
        assert!(heap.strict_equal(function, retained_constructor).unwrap());
        let activation = heap
            .enter_function_call(
                function,
                &definition,
                Value::null(),
                &[],
                Value::undefined(),
            )
            .unwrap();
        assert!(activation.this_value().is_null());
        heap.leave_function_call(activation).unwrap();
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn sloppy_ordinary_call_substitutes_global_receiver_for_nullish_this() {
        let mut heap = heap();
        let global_this = heap.allocate_object().unwrap();
        let outer = heap.create_environment(None, &[]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, global_this).unwrap();
        heap.scope_root_environment(roots, outer).unwrap();
        let definition = FunctionDefinition {
            id: FunctionId(36),
            parameters: Vec::new(),
            locals: Vec::new(),
            captures: Vec::new(),
            kind: FunctionKind::Ordinary,
            strict: false,
        };
        let function = heap
            .create_closure(&definition, outer, Value::undefined())
            .unwrap();
        heap.scope_root(roots, function).unwrap();

        let activation = heap
            .enter_function_call(function, &definition, Value::undefined(), &[], global_this)
            .unwrap();
        assert!(
            heap.strict_equal(activation.this_value(), global_this)
                .unwrap()
        );
        heap.leave_function_call(activation).unwrap();
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn lexical_store_rejects_tdz_and_initialization_is_one_shot() {
        let mut heap = heap();
        let environment = heap
            .create_environment(
                None,
                &[BindingDefinition::uninitialized(BindingId(1), true)],
            )
            .unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root_environment(roots, environment).unwrap();

        assert!(matches!(
            heap.store_binding(environment, BindingId(1), Value::number(1.0)),
            Err(HeapError::UninitializedBinding)
        ));
        assert_eq!(
            heap.initialize_binding(environment, BindingId(1), Value::number(1.0))
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        assert!(matches!(
            heap.initialize_binding(environment, BindingId(1), Value::number(2.0)),
            Err(HeapError::AlreadyInitialized)
        ));
        assert_eq!(
            heap.store_binding(environment, BindingId(1), Value::number(3.0))
                .unwrap()
                .as_number(),
            Some(3.0)
        );
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn imported_binding_alias_is_live_and_read_only() {
        let mut heap = heap();
        let roots = heap.open_scope().unwrap();
        let exporter = heap
            .create_environment(
                None,
                &[BindingDefinition::mutable(
                    BindingId(1),
                    Value::number(10.0),
                )],
            )
            .unwrap();
        heap.scope_root_environment(roots, exporter).unwrap();
        let importer = heap
            .create_environment(
                None,
                &[BindingDefinition::uninitialized(BindingId(2), false)],
            )
            .unwrap();
        heap.scope_root_environment(roots, importer).unwrap();

        heap.link_binding_alias(importer, BindingId(2), exporter, BindingId(1))
            .unwrap();
        assert_eq!(
            heap.load_binding(importer, BindingId(2))
                .unwrap()
                .as_number(),
            Some(10.0)
        );
        heap.store_binding(exporter, BindingId(1), Value::number(11.0))
            .unwrap();
        assert_eq!(
            heap.load_binding(importer, BindingId(2))
                .unwrap()
                .as_number(),
            Some(11.0)
        );
        assert!(matches!(
            heap.store_binding(importer, BindingId(2), Value::number(12.0)),
            Err(HeapError::ImmutableBinding)
        ));
        assert!(matches!(
            heap.initialize_binding(importer, BindingId(2), Value::number(12.0)),
            Err(HeapError::ImmutableBinding)
        ));
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn imported_binding_alias_survives_gc_and_remains_live_through_closure_capture() {
        let mut heap = heap();

        // The importer is rooted by the outer scope. The exporter is rooted
        // only by a nested scope that is closed after the alias is installed.
        let importer_roots = heap.open_scope().unwrap();
        let importer = heap
            .create_environment(
                None,
                &[BindingDefinition::uninitialized(BindingId(2), false)],
            )
            .unwrap();
        heap.scope_root_environment(importer_roots, importer)
            .unwrap();

        let exporter_roots = heap.open_scope().unwrap();
        let exporter = heap
            .create_environment(
                None,
                &[BindingDefinition::mutable(
                    BindingId(1),
                    Value::number(20.0),
                )],
            )
            .unwrap();
        heap.scope_root_environment(exporter_roots, exporter)
            .unwrap();
        heap.link_binding_alias(importer, BindingId(2), exporter, BindingId(1))
            .unwrap();
        heap.close_scope(exporter_roots).unwrap();
        heap.collect().unwrap();

        let definition = FunctionDefinition {
            id: FunctionId(90),
            parameters: Vec::new(),
            locals: Vec::new(),
            captures: vec![CaptureDefinition {
                source: BindingId(2),
                alias: BindingId(10),
                mode: CaptureMode::Cell,
            }],
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let closure = heap
            .create_closure(&definition, importer, Value::undefined())
            .unwrap();
        heap.scope_root(importer_roots, closure).unwrap();
        heap.collect().unwrap();

        let activation = heap
            .enter_function_call(
                closure,
                &definition,
                Value::undefined(),
                &[],
                Value::undefined(),
            )
            .unwrap();
        assert_eq!(
            heap.load_binding(activation.environment(), BindingId(10))
                .unwrap()
                .as_number(),
            Some(20.0)
        );
        heap.store_binding(exporter, BindingId(1), Value::number(21.0))
            .unwrap();
        assert_eq!(
            heap.load_binding(activation.environment(), BindingId(10))
                .unwrap()
                .as_number(),
            Some(21.0)
        );
        heap.leave_function_call(activation).unwrap();
        heap.close_scope(importer_roots).unwrap();
    }

    #[test]
    fn promise_settlement_releases_pending_reaction_edges() {
        let mut heap = heap();
        let source = heap
            .allocate_promise_record(super::super::PromiseState::Pending)
            .unwrap();
        let (child, reaction) = heap.promise_then(source, None, None).unwrap();
        assert!(reaction.is_none());

        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, child).unwrap();
        let pending_accounting = heap.stats().external_memory_bytes;
        assert!(pending_accounting > 0);
        heap.collect().unwrap();
        assert!(
            heap.is_promise(source),
            "the pending child retains its source"
        );

        let reactions = heap
            .settle_promise(
                source,
                super::super::PromiseState::Fulfilled(Value::number(7.0)),
            )
            .unwrap();
        assert_eq!(reactions.len(), 1);
        assert_eq!(
            heap.stats().external_memory_bytes,
            pending_accounting - std::mem::size_of::<super::super::PromiseReaction>()
        );

        heap.collect().unwrap();
        assert!(
            !heap.is_promise(source),
            "a settled child must not retain its source"
        );
        assert!(heap.is_promise(child));
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn promise_adoption_releases_bidirectional_edges_after_source_settles() {
        let mut heap = heap();
        let source = heap
            .allocate_promise_record(super::super::PromiseState::Pending)
            .unwrap();
        let target = heap
            .allocate_promise_record(super::super::PromiseState::Pending)
            .unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, target).unwrap();

        assert!(heap.promise_forward_to(source, target).unwrap().is_empty());
        let pending_accounting = heap.stats().external_memory_bytes;
        assert!(pending_accounting > 0);
        heap.collect().unwrap();
        assert!(
            heap.is_promise(source),
            "the adopting promise retains the source"
        );

        let reactions = heap
            .settle_promise(
                source,
                super::super::PromiseState::Fulfilled(Value::number(9.0)),
            )
            .unwrap();
        assert_eq!(reactions.len(), 1);
        assert_eq!(
            heap.stats().external_memory_bytes,
            pending_accounting - std::mem::size_of::<super::super::PromiseReaction>()
        );

        heap.collect().unwrap();
        assert!(
            !heap.is_promise(source),
            "settlement removes the adoption links"
        );
        assert!(heap.is_promise(target));
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn imported_binding_alias_cycles_are_rejected_before_publication() {
        let mut heap = heap();
        let environment = heap
            .create_environment(
                None,
                &[
                    BindingDefinition::uninitialized(BindingId(1), false),
                    BindingDefinition::uninitialized(BindingId(2), false),
                ],
            )
            .unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root_environment(roots, environment).unwrap();

        heap.link_binding_alias(environment, BindingId(1), environment, BindingId(2))
            .unwrap();
        assert_eq!(
            heap.link_binding_alias(environment, BindingId(2), environment, BindingId(1)),
            Err(HeapError::BindingAliasCycle)
        );
        assert!(matches!(
            heap.load_binding(environment, BindingId(1)),
            Err(HeapError::UninitializedBinding)
        ));
        assert!(matches!(
            heap.load_binding(environment, BindingId(2)),
            Err(HeapError::UninitializedBinding)
        ));
        heap.close_scope(roots).unwrap();
    }

    #[test]
    fn call_activation_roots_receiver_parameters_and_tdz_until_exit() {
        let mut heap = heap();
        let global = heap.allocate_object().unwrap();
        let outer = heap.create_environment(None, &[]).unwrap();
        let roots = heap.open_scope().unwrap();
        heap.scope_root(roots, global).unwrap();
        heap.scope_root_environment(roots, outer).unwrap();
        let definition = FunctionDefinition {
            id: FunctionId(9),
            parameters: vec![BindingDefinition::mutable(BindingId(1), Value::undefined())],
            locals: vec![BindingDefinition::uninitialized(BindingId(2), true)],
            captures: Vec::new(),
            kind: FunctionKind::Ordinary,
            strict: true,
        };
        let function = heap
            .create_closure(&definition, outer, Value::undefined())
            .unwrap();
        heap.scope_root(roots, function).unwrap();
        let call = heap
            .enter_function_call(function, &definition, global, &[Value::number(4.0)], global)
            .unwrap();
        assert!(heap.strict_equal(call.this_value(), global).unwrap());
        assert_eq!(
            heap.load_binding(call.environment(), BindingId(1))
                .unwrap()
                .as_number(),
            Some(4.0)
        );
        assert!(matches!(
            heap.load_binding(call.environment(), BindingId(2)),
            Err(HeapError::UninitializedBinding)
        ));
        heap.initialize_binding(call.environment(), BindingId(2), Value::number(6.0))
            .unwrap();
        heap.leave_function_call(call).unwrap();
        heap.close_scope(roots).unwrap();
        assert!(heap.collect().unwrap().reclaimed_objects > 0);
    }
}
