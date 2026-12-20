//! Consumer-facing tests for generated Ogma export metadata and registration.

use ogma_embedding::{
    Engine, EngineConfig, ExecutionRequest, ExportFunctionBinding, ExportFunctionDescriptor,
    ExportModuleDescriptor, ExportReceiver, ExportRegistrationError, ExportTypeDescriptor,
    ExportValueKind, HostCallCompletion, HostError, ModuleResolver, ModuleResolverError,
    NativeProviderDescriptorV1, NativeProviderRegistry, OgmaExport, ResolvedModule, Value,
    export_module_binding_global_name, ogma_export, stable_export_id,
};
use ogma_frontend::{
    ParseGoal, ParseMode, ParseRequestOptions, SourceFile, parse as parse_js_module,
};
use oxc_allocator::Allocator;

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

/// Empty Rust enums map to the empty TypeScript union `never`.
#[derive(OgmaExport)]
#[ogma(name = "game.Empty", id = 514)]
pub enum Empty {}

/// Exported type containing an optional field and an exact 64-bit integer.
#[derive(OgmaExport)]
#[ogma(name = "game.Stats", id = 513)]
pub struct Stats {
    /// Optional health value.
    pub health: Option<i32>,
    /// Exact integer score in the current JavaScript Number range.
    pub score: i32,
}

/// Returns an optional numeric value.
#[ogma_export(name = "maybe", id = 43)]
pub fn maybe(value: Option<i32>) -> Option<i32> {
    value
}

/// Returns a discriminated success/error value.
#[ogma_export(name = "parse", id = 44)]
pub fn parse(value: String) -> Result<i32, String> {
    value.parse().map_err(|_| "invalid integer".to_owned())
}

/// Returns a unit success value while preserving the Result discriminant.
#[ogma_export(name = "complete", id = 45)]
pub fn complete() -> Result<(), String> {
    Ok(())
}

/// Adds two floating-point values; metadata carries a required host capability.
#[ogma_export(name = "math.add", id = 42, required_capabilities = 0x2, effects = 4)]
pub fn add(left: f64, right: f64) -> f64 {
    left + right
}

/// Rust field and method names share Rust namespaces but collide in a TS interface.
#[derive(OgmaExport)]
#[ogma(name = "game.Collision", id = 516)]
pub struct Collision {
    /// Property intentionally collides with an exported method.
    pub length: i32,
}

#[ogma_export]
impl Collision {
    /// Method intentionally collides with the exported property.
    pub fn length(&self) -> i32 {
        self.length
    }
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

static GAME_FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_maybe,
    &__OGMA_EXPORT_add,
    &__OGMA_EXPORT_parse,
    &__OGMA_EXPORT_complete,
];

static GAME_TYPES: &[&ExportTypeDescriptor] = &[
    &__OGMA_EXPORT_TYPE_Direction,
    &__OGMA_EXPORT_TYPE_Empty,
    &__OGMA_EXPORT_TYPE_Stats,
    &__OGMA_EXPORT_TYPE_Vec2,
];

static GAME_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:game",
    version: "1.0.0",
    required_capabilities: 0x1,
    functions: GAME_FUNCTIONS,
    types: GAME_TYPES,
};

/// Adds two values for the Host Module ESM bridge regression test.
#[ogma_export(name = "add", id = 4_000_001)]
pub fn host_add(left: f64, right: f64) -> f64 {
    left + right
}

static TEST_HOST_FUNCTIONS: &[&ExportFunctionDescriptor] = &[&__OGMA_EXPORT_host_add];
static TEST_HOST_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:test-host",
    version: "1.0.0",
    required_capabilities: 0,
    functions: TEST_HOST_FUNCTIONS,
    types: &[],
};

static COLLISION_FUNCTIONS: &[&ExportFunctionDescriptor] = &[&Collision::__OGMA_EXPORT_length];
static COLLISION_TYPES: &[&ExportTypeDescriptor] = &[&__OGMA_EXPORT_TYPE_Collision];
static COLLISION_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:collision",
    version: "1.0.0",
    required_capabilities: 0,
    functions: COLLISION_FUNCTIONS,
    types: COLLISION_TYPES,
};

static MISSING_RECEIVER_TYPES: &[&ExportTypeDescriptor] = &[];

/// 64-bit Rust integers remain metadata-only until the Runtime has BigInt support.
#[derive(OgmaExport)]
#[ogma(name = "game.Wide", id = 515)]
pub struct Wide {
    /// Values outside the JavaScript safe-integer range fail checked conversion.
    pub value: u64,
}

static UNSUPPORTED_WIDE_TYPES: &[&ExportTypeDescriptor] = &[&__OGMA_EXPORT_TYPE_Wide];
static UNSUPPORTED_WIDE_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:wide",
    version: "1.0.0",
    required_capabilities: 0,
    functions: &[],
    types: UNSUPPORTED_WIDE_TYPES,
};
static MISSING_RECEIVER_FUNCTIONS: &[&ExportFunctionDescriptor] = &[&Vec2::__OGMA_EXPORT_length];
static MISSING_RECEIVER_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:missing-receiver",
    version: "1.0.0",
    required_capabilities: 0,
    functions: MISSING_RECEIVER_FUNCTIONS,
    types: MISSING_RECEIVER_TYPES,
};

fn compile_test_module(id: &str, source_text: &str) -> ResolvedModule {
    let source = SourceFile::new(
        id.to_owned(),
        format!("memory:///test/{id}"),
        None,
        source_text.to_owned(),
    )
    .expect("create in-memory ESM source");
    let allocator = Allocator::default();
    let parsed = parse_js_module(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
    )
    .expect("parse in-memory ESM source");
    let compiled =
        ogma_compiler::compile_to_bytecode(&parsed).expect("compile in-memory ESM module to OGMB");
    ResolvedModule {
        descriptor: compiled.module.expect("Module-goal descriptor"),
        artifacts: compiled
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect(),
    }
}

struct TestHostModuleResolver {
    entry: ResolvedModule,
    host: ResolvedModule,
}

impl ModuleResolver for TestHostModuleResolver {
    fn resolve(
        &mut self,
        referrer_module_id: &str,
        specifier: &str,
    ) -> Result<String, ModuleResolverError> {
        if referrer_module_id == self.entry.descriptor.id && specifier == "ogma:test-host" {
            Ok(self.host.descriptor.id.clone())
        } else {
            Err(ModuleResolverError::new(format!(
                "unexpected test module request {specifier:?} from {referrer_module_id:?}"
            )))
        }
    }

    fn load(&mut self, module_id: &str) -> Result<ResolvedModule, ModuleResolverError> {
        if module_id == self.entry.descriptor.id {
            return Ok(self.entry.clone());
        }
        if module_id == self.host.descriptor.id {
            return Ok(self.host.clone());
        }
        Err(ModuleResolverError::new(format!(
            "unexpected test module identity {module_id:?}"
        )))
    }
}

#[test]
fn static_host_module_callback_captures_the_registered_native_provider_service() {
    use std::collections::BTreeSet;
    use std::rc::Rc;

    struct AddProvider {
        bias: f64,
    }

    impl AddProvider {
        fn add(&self, left: f64, right: f64) -> f64 {
            left + right + self.bias
        }
    }

    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    let service = Rc::new(AddProvider { bias: 0.0 });

    let mut providers = NativeProviderRegistry::default();
    providers
        .register(NativeProviderDescriptorV1::new(
            "ogma.math.rust",
            "1.0.0",
            ogma_embedding::ABI_VERSION,
            ogma_embedding::ABI_MINOR,
            ogma_embedding::ABI_MINOR,
            BTreeSet::from([
                "x86_64-unknown-linux-gnu".to_owned(),
                "x86_64-pc-windows-msvc".to_owned(),
            ]),
            BTreeSet::from(["native.math.add".to_owned()]),
            BTreeSet::new(),
            "ogma-embedding@0.1.0",
            "ogma_embedding",
            BTreeSet::new(),
        ))
        .expect("register Native Provider descriptor");
    providers
        .register_provider_implementation("ogma.math.rust", Rc::clone(&service))
        .expect("register the shared Rust service object");

    let callback_service = Rc::clone(&service);
    let slots = context
        .register_export_module(
            &TEST_HOST_MODULE,
            vec![ExportFunctionBinding::with_host_callback(
                &__OGMA_EXPORT_host_add,
                move |_call, arguments| {
                    if arguments.len() != 2 {
                        return Err(HostError::CallbackFailed);
                    }
                    let left = arguments[0].as_number().ok_or(HostError::CallbackFailed)?;
                    let right = arguments[1].as_number().ok_or(HostError::CallbackFailed)?;
                    Ok(HostCallCompletion::Normal(Value::number(
                        callback_service.add(left, right),
                    )))
                },
            )],
        )
        .expect("register Host Module with a callback capturing Provider state");

    let host_registry = context.host_function_registry();
    providers
        .bind_service(&host_registry, "ogma.math.rust", "native.math.add", slots)
        .expect("bind the existing Host Function slot to the Provider service");
    let registered_service = providers
        .provider_implementation::<AddProvider>("ogma.math.rust")
        .expect("retrieve the registered Provider implementation");
    assert!(Rc::ptr_eq(&service, &registered_service));
    assert_eq!(
        providers
            .service_slots(&host_registry, "ogma.math.rust", "native.math.add")
            .expect("validate the bound service slots")
            .len(),
        1
    );

    context
        .install_export_module_bindings("ogma:test-host")
        .expect("install the Host Module ESM shim binding");

    let entry_id = "source_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let host_id = "source_dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    let entry = compile_test_module(
        entry_id,
        r#"
            import { add } from "ogma:test-host";
            export const answer = add(40, 2);
        "#,
    );
    let binding_name = export_module_binding_global_name("ogma:test-host", "add");
    let host_source = format!(
        "const __ogma_host_export_0 = globalThis.{binding_name}; export {{ __ogma_host_export_0 as add }};"
    );
    let host = compile_test_module(host_id, &host_source);
    let mut resolver = TestHostModuleResolver { entry, host };
    let report = context
        .evaluate_module_graph(entry_id, &mut resolver, ExecutionRequest::default())
        .expect("evaluate ESM through the registered Provider-backed callback");
    assert_eq!(report.entry_module_id, entry_id);
    assert_eq!(report.modules_instantiated.len(), 2);

    let answer = context
        .read_module_export(entry_id, "answer")
        .expect("read ESM result");
    let value = context.resolve(answer).expect("resolve ESM result");
    assert_eq!(value.as_number(), Some(42.0));
    context.release(answer).expect("release ESM result handle");
}

#[test]
fn static_host_module_registration_is_callable_through_a_real_esm_import() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");

    context
        .register_export_module(&TEST_HOST_MODULE, vec![__OGMA_BINDING_host_add()])
        .expect("register the statically linked Host Module");
    context
        .install_export_module_bindings("ogma:test-host")
        .expect("install generated Host Module global bindings");

    let binding_name = export_module_binding_global_name("ogma:test-host", "add");
    let global = context.global_this().expect("globalThis");
    assert_eq!(
        context
            .get_property(global, &binding_name)
            .expect("read installed Host Module binding")
            .value_type(),
        ogma_embedding::ValueType::Function
    );

    let entry_id = "source_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let host_id = "source_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let entry = compile_test_module(
        entry_id,
        r#"
            import { add } from "ogma:test-host";
            export const answer = add(40, 2);
        "#,
    );
    let host_source = format!(
        "const __ogma_host_export_0 = globalThis.{binding_name}; export {{ __ogma_host_export_0 as add }};"
    );
    let host = compile_test_module(host_id, &host_source);
    let mut resolver = TestHostModuleResolver { entry, host };

    let report = context
        .evaluate_module_graph(entry_id, &mut resolver, ExecutionRequest::default())
        .expect("evaluate ESM importing the statically registered Host Module");
    assert_eq!(report.entry_module_id, entry_id);
    assert_eq!(report.modules_instantiated.len(), 2);

    let answer = context
        .read_module_export(entry_id, "answer")
        .expect("read ESM consumer result");
    let value = context.resolve(answer).expect("resolve result handle");
    assert_eq!(value.as_number(), Some(42.0));
    context.release(answer).expect("release result handle");
}

#[test]
fn derive_emits_deterministic_versioned_struct_and_enum_descriptors() {
    let vector = Vec2::export_descriptor();
    assert_eq!(vector.type_id, 512);
    assert_eq!(vector.name, "game.Vec2");
    assert_eq!(vector.rust_path, concat!(module_path!(), "::Vec2"));
    assert_eq!(vector.metadata_abi_major, 1);
    assert_eq!(
        vector.metadata_abi_minor,
        ogma_embedding::EXPORT_METADATA_ABI_MINOR
    );
    assert_eq!(vector.runtime_abi_major, 1);
    assert_eq!(vector.runtime_abi_minor, ogma_embedding::ABI_MINOR);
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
fn option_and_result_metadata_preserve_nested_type_arguments() {
    assert_eq!(
        __OGMA_EXPORT_maybe.parameters[0].value_type.kind,
        ExportValueKind::Option
    );
    assert_eq!(
        __OGMA_EXPORT_maybe.parameters[0].value_type.arguments.len(),
        1
    );
    assert_eq!(
        __OGMA_EXPORT_maybe.parameters[0].value_type.arguments[0].kind,
        ExportValueKind::I32
    );
    assert_eq!(__OGMA_EXPORT_parse.result.kind, ExportValueKind::Result);
    assert_eq!(__OGMA_EXPORT_parse.result.arguments.len(), 2);
    assert_eq!(
        __OGMA_EXPORT_parse.result.arguments[1].kind,
        ExportValueKind::String
    );
    assert_eq!(__OGMA_EXPORT_complete.result.kind, ExportValueKind::Result);
    assert_eq!(
        __OGMA_EXPORT_complete.result.arguments[0].kind,
        ExportValueKind::Unit
    );
}

#[test]
fn static_module_registration_and_declarations_share_one_descriptor_table() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");

    let slots = context
        .register_export_module(
            &GAME_MODULE,
            vec![
                __OGMA_BINDING_parse(),
                __OGMA_BINDING_complete(),
                __OGMA_BINDING_add(),
                __OGMA_BINDING_maybe(),
            ],
        )
        .expect("the generated typed adapters register through the production host registry");

    assert_eq!(slots.len(), GAME_FUNCTIONS.len());
    assert_eq!(context.exported_modules().len(), 1);
    assert_eq!(context.exported_functions().len(), 4);
    assert_eq!(
        context
            .lookup_exported_function("ogma:game", "math.add")
            .expect("registered function is discoverable")
            .required_capabilities,
        0x2
    );
    assert!(
        context
            .lookup_exported_function("ogma:game", "Vec2.length")
            .is_none(),
        "receiver methods are not advertised before object adapters are implemented"
    );
    assert!(
        context
            .lookup_exported_function("ogma:game", "missing")
            .is_none()
    );

    let declarations = context
        .generate_typescript_declarations()
        .expect("validated metadata generates TypeScript declarations");
    // include_str! observes the checkout's native line endings on Windows
    // (core.autocrlf=true), while the generator deliberately emits LF.
    let expected_declarations = include_str!("fixtures/ogma-game.d.ts").replace("\r\n", "\n");
    assert_eq!(declarations, expected_declarations);
    assert_eq!(
        declarations,
        context
            .generate_typescript_declarations()
            .expect("generation is deterministic")
    );
    assert!(declarations.contains("health: number | undefined;"));
    assert!(declarations.contains("score: number;"));
    assert!(declarations.contains("export type Empty = never;"));
    assert!(declarations.contains("export function parse(value: string): number;"));
    assert!(declarations.contains("@throws {string}"));
    assert!(declarations.contains("export function complete(): void;"));
    assert!(!declarations.contains("OgmaResult"));
    assert!(!declarations.contains("length(): number;"));
    assert!(!declarations.contains(": any"));
}

#[test]
fn static_module_registration_rejects_missing_or_duplicate_bindings() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");

    let missing = context
        .register_export_module(&GAME_MODULE, Vec::new())
        .expect_err("every descriptor must have exactly one typed adapter");
    assert_eq!(missing, ExportRegistrationError::FunctionBindingMismatch);
    assert!(context.exported_modules().is_empty());

    let duplicate = context
        .register_export_module(
            &GAME_MODULE,
            vec![
                __OGMA_BINDING_maybe(),
                __OGMA_BINDING_maybe(),
                __OGMA_BINDING_parse(),
                __OGMA_BINDING_complete(),
            ],
        )
        .expect_err("duplicate and missing typed adapters must fail before publishing the module");
    assert_eq!(duplicate, ExportRegistrationError::FunctionBindingMismatch);
    assert!(context.exported_modules().is_empty());
    assert!(context.exported_functions().is_empty());
}

#[test]
fn static_module_registration_rolls_back_after_host_registry_conflict() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");
    let existing_slot = context
        .register_export(&__OGMA_EXPORT_add, |_call, _arguments| {
            Ok(HostCallCompletion::Normal(Value::undefined()))
        })
        .expect("pre-existing function occupies the same stable id");

    let error = context
        .register_export_module(
            &GAME_MODULE,
            vec![
                __OGMA_BINDING_maybe(),
                __OGMA_BINDING_add(),
                __OGMA_BINDING_parse(),
                __OGMA_BINDING_complete(),
            ],
        )
        .expect_err("duplicate host function ids abort the module registration");
    assert_eq!(
        error,
        ExportRegistrationError::HostRegistration(
            ogma_embedding::HostRegistrationError::DuplicateFunctionId
        )
    );
    assert!(context.exported_modules().is_empty());
    assert!(context.exported_functions().is_empty());
    let retried_slot = context
        .register_export(&__OGMA_EXPORT_maybe, |_call, _arguments| {
            Ok(HostCallCompletion::Normal(Value::undefined()))
        })
        .expect("the partially registered id was released by rollback");
    context
        .unregister_host_function(retried_slot)
        .expect("the retried registration can be removed");
    context
        .unregister_host_function(existing_slot)
        .expect("the pre-existing host function remains untouched");
}

#[test]
fn unregistering_a_module_slot_removes_it_from_generated_declarations() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");
    let slots = context
        .register_export_module(
            &GAME_MODULE,
            vec![
                __OGMA_BINDING_maybe(),
                __OGMA_BINDING_add(),
                __OGMA_BINDING_parse(),
                __OGMA_BINDING_complete(),
            ],
        )
        .expect("module registers");
    context
        .unregister_host_function(slots[1])
        .expect("slot unregisters");
    assert!(
        context
            .lookup_exported_function("ogma:game", "math.add")
            .is_none()
    );
    let declarations = context
        .generate_typescript_declarations()
        .expect("declarations regenerate");
    assert!(!declarations.contains("export function add("));
    assert!(declarations.contains("export function maybe("));
    assert!(!declarations.contains("length(): number;"));
}

#[test]
fn module_registration_rejects_field_and_method_name_collisions_before_side_effects() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");
    let table_version = context.host_function_registry().table_version();

    let error = context
        .register_export_module(&COLLISION_MODULE, Vec::new())
        .expect_err("a TypeScript interface cannot expose a property and method with one name");

    assert_eq!(error, ExportRegistrationError::InvalidTypeScriptName);
    assert_eq!(
        context.host_function_registry().table_version(),
        table_version
    );
    assert!(context.exported_modules().is_empty());
    assert!(context.exported_functions().is_empty());
}

#[test]
fn module_registration_preflights_receiver_and_declaration_errors_before_side_effects() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");
    let table_version = context.host_function_registry().table_version();

    let error = context
        .register_export_module(&MISSING_RECEIVER_MODULE, Vec::new())
        .expect_err("receiver method without its exported owner type must fail preflight");

    assert_eq!(error, ExportRegistrationError::InvalidTypeScriptName);
    assert_eq!(
        context.host_function_registry().table_version(),
        table_version
    );
    assert!(context.exported_modules().is_empty());
    assert!(context.exported_functions().is_empty());
}

#[test]
fn module_registration_maps_u64_to_checked_javascript_safe_integer_number() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");

    context
        .register_export_module(&UNSUPPORTED_WIDE_MODULE, Vec::new())
        .expect("u64 has a checked JavaScript safe-integer Number mapping");
    let declarations = context
        .generate_typescript_declarations()
        .expect("u64 declaration is a TypeScript number");
    assert!(declarations.contains("readonly value: number;"));
    assert_eq!(context.exported_types().len(), 1);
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
