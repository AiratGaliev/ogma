//! Consumer-facing tests for generated Ogma export metadata and registration.

use ogma_embedding::{
    Engine, EngineConfig, ExportReceiver, ExportValueKind, HostCallCompletion, OgmaExport, Value,
    ogma_export, stable_export_id,
};

/// Public vector fixture used to verify struct export metadata.
#[derive(OgmaExport)]
#[ogma(name = "game.Vec2", id = 512)]
pub struct Vec2 {
    /// Horizontal coordinate.
    pub x: f64,
    /// Vertical coordinate.
    pub y: f64,
}

/// Vector fixture that intentionally conflicts with `Vec2`'s export identifier.
#[derive(OgmaExport)]
#[ogma(name = "game.OtherVec", id = 512)]
pub struct ConflictingVec {
    /// Stored scalar used by the fixture.
    pub value: f64,
}

/// Enum fixture used to verify variant and field metadata.
#[derive(OgmaExport)]
pub enum Direction {
    /// Points north.
    North,
    /// Points south.
    South,
    /// Represents a two-dimensional direction.
    Diagonal {
        /// Horizontal component.
        x: f32,
        /// Vertical component.
        y: f32,
    },
}

/// Adds two floating-point values; metadata carries a required host capability.
#[ogma_export(name = "math.add", id = 42, required_capabilities = 0x2, effects = 4)]
pub fn add(left: f64, right: f64) -> f64 {
    left + right
}

/// Inherent-method fixture for receiver metadata.
#[ogma_export]
impl Vec2 {
    /// Returns the Euclidean length of the vector.
    pub fn length(&self) -> f64 {
        (self.x * self.x + self.y * self.y).sqrt()
    }

    /// Replaces both vector coordinates.
    pub fn set(&mut self, x: f64, y: f64) {
        self.x = x;
        self.y = y;
    }
}

#[test]
fn derive_emits_deterministic_versioned_struct_and_enum_descriptors() {
    let vector = Vec2::export_descriptor();
    assert_eq!(vector.type_id, 512);
    assert_eq!(vector.name, "game.Vec2");
    assert_eq!(vector.rust_path, concat!(module_path!(), "::Vec2"));
    assert_eq!(vector.metadata_abi_major, 1);
    assert_eq!(vector.metadata_abi_minor, 0);
    assert_eq!(vector.runtime_abi_major, 1);
    assert_eq!(vector.runtime_abi_minor, 0);
    assert_eq!(vector.fields.len(), 2);
    assert_eq!(vector.fields[0].name, "x");
    assert_eq!(vector.fields[0].value_type.kind, ExportValueKind::F64);

    let direction = Direction::export_descriptor();
    assert_eq!(direction.kind, ogma_embedding::ExportedTypeKind::Enum);
    assert_eq!(direction.variants.len(), 3);
    assert_eq!(direction.variants[2].name, "Diagonal");
    assert_eq!(
        direction.variants[2].fields[0].value_type.kind,
        ExportValueKind::F32
    );
}

#[test]
fn attribute_emits_signature_capability_and_receiver_metadata() {
    assert_eq!(add(2.0, 3.0), 5.0);
    assert_eq!(__OGMA_EXPORT_add.function_id, 42);
    assert_eq!(__OGMA_EXPORT_add.name, "math.add");
    assert_eq!(__OGMA_EXPORT_add.signature, "fn(f64, f64) -> f64");
    assert_eq!(
        __OGMA_EXPORT_add.signature_id,
        stable_export_id("fn(f64, f64) -> f64")
    );
    assert_eq!(__OGMA_EXPORT_add.required_capabilities, 0x2);
    assert_eq!(__OGMA_EXPORT_add.effects, 4);

    assert_eq!(Vec2::__OGMA_EXPORT_length.receiver, ExportReceiver::Shared);
    assert_eq!(Vec2::__OGMA_EXPORT_set.receiver, ExportReceiver::Mutable);
    assert_eq!(Vec2::__OGMA_EXPORT_length.name, "Vec2.length");
    assert_eq!(Vec2::__OGMA_EXPORT_length.signature, "fn(&Self) -> f64");
}

#[test]
fn generated_function_and_type_metadata_register_through_public_context_api() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");

    let slot = context
        .register_export(&__OGMA_EXPORT_add, |_call, _arguments| {
            Ok(HostCallCompletion::Throw(Value::number(9.0)))
        })
        .expect("generated function descriptor registers through the production host registry");
    assert_eq!(slot.abi_major, ogma_embedding::ABI_VERSION);

    let vector = context
        .register_exported_type::<Vec2>()
        .expect("generated type descriptor registers in the Context metadata catalogue");
    assert_eq!(vector.type_id, 512);
    assert_eq!(context.exported_types().len(), 1);

    let repeated = context
        .register_exported_type::<Vec2>()
        .expect("re-registering the same static descriptor is idempotent");
    assert!(std::ptr::eq(vector, repeated));
    context
        .unregister_host_function(slot)
        .expect("function registration is released through the host registry");
}

#[test]
fn type_catalog_rejects_conflicting_stable_ids() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .register_exported_type::<Vec2>()
        .expect("first type descriptor");
    let error = context
        .register_exported_type::<ConflictingVec>()
        .expect_err("conflicting stable type ids must be rejected");
    assert_eq!(
        error,
        ogma_embedding::ExportRegistrationError::DuplicateTypeId
    );
}

#[test]
fn registration_rejects_signature_that_disagrees_with_parameter_metadata() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let context = runtime.create_context().expect("Context");

    let mut inconsistent = __OGMA_EXPORT_add;
    inconsistent.signature = "fn(bool, f64) -> f64";
    inconsistent.signature_id = stable_export_id(inconsistent.signature);
    let error = context
        .register_export(&inconsistent, |_call, _arguments| {
            Ok(HostCallCompletion::Throw(Value::number(0.0)))
        })
        .expect_err("a valid fingerprint must not hide a signature/type metadata mismatch");
    assert_eq!(
        error,
        ogma_embedding::ExportRegistrationError::InvalidFunctionDescriptor
    );
}

#[test]
fn registration_rejects_incompatible_runtime_and_metadata_versions() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let context = runtime.create_context().expect("Context");

    let mut wrong_runtime = __OGMA_EXPORT_add;
    wrong_runtime.runtime_abi_major = 2;
    let error = context
        .register_export(&wrong_runtime, |_call, _arguments| {
            Ok(HostCallCompletion::Throw(Value::number(0.0)))
        })
        .expect_err("a descriptor for a different Runtime ABI must be rejected");
    assert_eq!(
        error,
        ogma_embedding::ExportRegistrationError::RuntimeAbiMismatch
    );

    let mut wrong_metadata = __OGMA_EXPORT_add;
    wrong_metadata.metadata_abi_major = 2;
    let error = context
        .register_export(&wrong_metadata, |_call, _arguments| {
            Ok(HostCallCompletion::Throw(Value::number(0.0)))
        })
        .expect_err("an unsupported metadata schema must be rejected");
    assert_eq!(
        error,
        ogma_embedding::ExportRegistrationError::MetadataVersionMismatch
    );
}
