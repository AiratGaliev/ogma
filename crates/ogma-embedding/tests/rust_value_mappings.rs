//! End-to-end checked Rust ↔ JavaScript mapping and handle-lifetime tests.

// These public types are compile-time export fixtures in a private integration-test crate.
#![allow(missing_docs)]

use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    Engine, EngineConfig, ExecutionCompletion, ExecutionRequest, ExportFunctionDescriptor,
    ExportModuleDescriptor, ExportTypeDescriptor, ExportValueKind, HostFunctionDescriptor, Value,
    ogma_export,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use oxc_allocator::Allocator;

fn compile_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "ogma-rust-value-mappings",
        "memory:///ogma-rust-value-mappings.js",
        None,
        source_text,
    )
    .expect("valid source");
    let parsed = parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
    compile_to_bytecode(&parsed)
        .expect("source compiles to verified OGMB")
        .functions
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect()
}

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.Meta", id = 60_001)]
pub struct Meta {
    pub label: String,
    pub finished: Result<(), String>,
}

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.Point", id = 60_002)]
pub struct Point {
    pub x: f64,
    pub y: f64,
    pub health: Option<i32>,
    pub meta: Meta,
    pub result: Result<i32, String>,
}

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.Direction", id = 60_003)]
pub enum Direction {
    North,
    Diagonal { x: f32, y: f32 },
    Pair(i16, String),
    Unit,
}

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.Empty", id = 60_004)]
pub enum Empty {}

#[ogma_export(id = 60_101)]
pub fn echo_point(value: Point) -> Point {
    value
}

#[ogma_export(id = 60_102)]
pub fn maybe_point(value: Option<Point>) -> Option<Point> {
    value
}

#[ogma_export(id = 60_103)]
pub fn echo_direction(value: Direction) -> Direction {
    value
}

#[ogma_export(id = 60_104)]
pub fn consume_result(value: Result<i32, String>) -> i32 {
    value.unwrap_or(-1)
}

#[ogma_export(id = 60_105)]
pub fn echo_i64(value: i64) -> i64 {
    value
}

#[ogma_export(id = 60_106)]
pub fn echo_u64(value: u64) -> u64 {
    value
}

#[ogma_export(id = 60_109)]
pub fn echo_i8(value: i8) -> i8 {
    value
}

#[ogma_export(id = 60_110)]
pub fn echo_i16(value: i16) -> i16 {
    value
}

#[ogma_export(id = 60_111)]
pub fn echo_i32(value: i32) -> i32 {
    value
}

#[ogma_export(id = 60_112)]
pub fn echo_u8(value: u8) -> u8 {
    value
}

#[ogma_export(id = 60_113)]
pub fn echo_u16(value: u16) -> u16 {
    value
}

#[ogma_export(id = 60_114)]
pub fn echo_u32(value: u32) -> u32 {
    value
}

#[ogma_export(id = 60_107)]
pub fn make_result(value: bool) -> Result<Point, String> {
    if value {
        Ok(Point {
            x: 3.0,
            y: 4.0,
            health: None,
            meta: Meta {
                label: "generated".to_owned(),
                finished: Ok(()),
            },
            result: Ok(5),
        })
    } else {
        Err("point unavailable".to_owned())
    }
}

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.TupleRecord", id = 60_006)]
pub struct TupleRecord(pub i32, pub String);

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.UnitRecord", id = 60_007)]
pub struct UnitRecord;

#[derive(ogma_embedding::OgmaExport)]
#[ogma(name = "mapping.DropRecord", id = 60_005)]
pub struct DropRecord {
    pub value: i32,
}

impl Drop for DropRecord {
    fn drop(&mut self) {}
}

#[ogma_export(id = 60_108)]
pub fn echo_drop_record(value: DropRecord) -> DropRecord {
    value
}

#[ogma_export(id = 60_115)]
pub fn echo_tuple_record(value: TupleRecord) -> TupleRecord {
    value
}

#[ogma_export(id = 60_116)]
pub fn echo_unit_record(value: UnitRecord) -> UnitRecord {
    value
}

#[ogma_export(id = 60_117)]
pub fn echo_bool(value: bool) -> bool {
    value
}

#[ogma_export(id = 60_118)]
pub fn overflow_i64() -> i64 {
    i64::MAX
}

#[ogma_export(id = 60_119)]
pub fn overflow_u64() -> u64 {
    u64::MAX
}

static FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_echo_point,
    &__OGMA_EXPORT_maybe_point,
    &__OGMA_EXPORT_echo_direction,
    &__OGMA_EXPORT_consume_result,
    &__OGMA_EXPORT_echo_i64,
    &__OGMA_EXPORT_echo_u64,
    &__OGMA_EXPORT_make_result,
    &__OGMA_EXPORT_echo_drop_record,
    &__OGMA_EXPORT_echo_i8,
    &__OGMA_EXPORT_echo_i16,
    &__OGMA_EXPORT_echo_i32,
    &__OGMA_EXPORT_echo_u8,
    &__OGMA_EXPORT_echo_u16,
    &__OGMA_EXPORT_echo_u32,
    &__OGMA_EXPORT_echo_tuple_record,
    &__OGMA_EXPORT_echo_unit_record,
    &__OGMA_EXPORT_echo_bool,
    &__OGMA_EXPORT_overflow_i64,
    &__OGMA_EXPORT_overflow_u64,
];

static TYPES: &[&ExportTypeDescriptor] = &[
    &__OGMA_EXPORT_TYPE_Meta,
    &__OGMA_EXPORT_TYPE_Point,
    &__OGMA_EXPORT_TYPE_Direction,
    &__OGMA_EXPORT_TYPE_Empty,
    &__OGMA_EXPORT_TYPE_DropRecord,
    &__OGMA_EXPORT_TYPE_TupleRecord,
    &__OGMA_EXPORT_TYPE_UnitRecord,
];

static MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:mappings",
    version: "1.0.0",
    required_capabilities: 0,
    functions: FUNCTIONS,
    types: TYPES,
};

fn function_id(context: &ogma_embedding::Context<'_>, name: &str) -> String {
    context
        .functions()
        .expect("consumer function metadata")
        .into_iter()
        .find(|function| function.name == name)
        .unwrap_or_else(|| panic!("JavaScript function {name} exists"))
        .id
}

fn returned_number(
    context: &mut ogma_embedding::Context<'_>,
    function: &str,
    arguments: &[Value],
) -> f64 {
    match context
        .execute(function, arguments, ExecutionRequest::default())
        .expect("JavaScript consumer executes")
        .completion
    {
        ExecutionCompletion::Return(value) => value.as_number().expect("Number completion"),
        completion => panic!("expected Number return, got {completion:?}"),
    }
}

fn thrown_message(
    context: &mut ogma_embedding::Context<'_>,
    function: &str,
    arguments: &[Value],
) -> String {
    let completion = context
        .execute(function, arguments, ExecutionRequest::default())
        .expect("JavaScript consumer completes")
        .completion;
    let ExecutionCompletion::Throw(value) = completion else {
        panic!("expected JavaScript throw, got {completion:?}");
    };
    String::from_utf16(
        &context
            .read_string_utf16(value)
            .expect("host conversion errors use string throw payloads"),
    )
    .expect("error payload is valid UTF-16")
}

#[test]
fn generated_struct_enum_option_result_and_integer_mappings_round_trip() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");

    context
        .load_module(compile_module(
            r#"
function invokePoint(callback) {
    const point = callback({
        x: 19.5,
        y: 22.5,
        health: 1,
        meta: {
            label: "nested",
            finished: { __ogma_result: "ok", value: undefined }
        },
        result: { __ogma_result: "ok", value: 4 }
    });
    return point.x + point.y + point.health + point.result.value
        + (point.meta.label === "nested" ? 1 : 0)
        + (point.meta.finished.__ogma_result === "ok" ? 1 : 0);
}
function invokePointNone(callback) {
    const point = callback({
        x: 1, y: 2, health: undefined,
        meta: {
            label: "none",
            finished: { __ogma_result: "err", error: "not finished" }
        },
        result: { __ogma_result: "err", error: "preserved" }
    });
    return point.health === undefined
        && point.result.__ogma_result === "err"
        && point.meta.finished.__ogma_result === "err";
}
function invokeMaybePointNone(callback) {
    return callback(undefined) === undefined;
}
function invokeMaybePointSome(callback) {
    const point = callback({
        x: 2, y: 3, health: undefined,
        meta: {
            label: "some",
            finished: { __ogma_result: "ok", value: undefined }
        },
        result: { __ogma_result: "ok", value: 5 }
    });
    return point.x + point.y;
}
function invokePointInvalidSurrogate(callback) {
    return callback({
        x: 1, y: 2, health: undefined,
        meta: {
            label: "\uD800",
            finished: { __ogma_result: "ok", value: undefined }
        },
        result: { __ogma_result: "ok", value: 1 }
    });
}
function invokePointNull(callback) {
    return callback({
        x: 1, y: 2, health: null, meta: { label: "bad" },
        result: { __ogma_result: "ok", value: 1 }
    });
}
function invokePointNullRecord(callback) { return callback(null); }
function invokeResultInvalidTag(callback) {
    return callback({ __ogma_result: "unknown", value: 1 });
}
function invokeDirection(callback) {
    const direction = callback({ __ogma_variant: "Diagonal", x: 3, y: 4 });
    return direction.x + direction.y;
}
function invokeDirectionOverflow(callback) {
    return callback({ __ogma_variant: "Diagonal", x: 3.5e38, y: 1 });
}
function invokeUnitDirection(callback) {
    const north = callback({ __ogma_variant: "North" });
    const unit = callback({ __ogma_variant: "Unit" });
    return north.__ogma_variant === "North" && unit.__ogma_variant === "Unit";
}
function invokeTupleRecord(callback) {
    const record = callback({ "0": 12, "1": "tuple" });
    return record["0"] + (record["1"] === "tuple" ? 1 : 0);
}
function invokeUnitRecord(callback) {
    const record = callback({});
    return record !== null && typeof record === "object";
}
function invokeBoolean(callback, value) { return callback(value); }
function invokeLargeIntegerOutput(callback) { return callback(); }
function invokePair(callback) {
    const direction = callback({ __ogma_variant: "Pair", "0": 7, "1": "east" });
    return direction["0"] + (direction["1"] === "east" ? 1 : 0);
}
function invokeUnknownDirection(callback) {
    return callback({ __ogma_variant: "Unknown" });
}
function invokeResultInput(callback) {
    return callback({ __ogma_result: "err", error: "expected" });
}
function invokeI64(callback, value) { return callback(value); }
function invokeU64(callback, value) { return callback(value); }
function catchResultError(callback) {
    try { callback(false); } catch (error) { return error === "point unavailable"; }
    return false;
}
function invokeResultSuccess(callback) {
    const point = callback(true);
    return point.x + point.y + point.result.value;
}
function invokeDrop(callback) { return callback({ value: 29 }).value; }
function invokeInteger(callback, value) { return callback(value); }
"#,
        ))
        .expect("consumer module loads");

    let slots = context
        .register_export_module(
            &MODULE,
            vec![
                __OGMA_BINDING_echo_point(),
                __OGMA_BINDING_maybe_point(),
                __OGMA_BINDING_echo_direction(),
                __OGMA_BINDING_consume_result(),
                __OGMA_BINDING_echo_i64(),
                __OGMA_BINDING_echo_u64(),
                __OGMA_BINDING_make_result(),
                __OGMA_BINDING_echo_drop_record(),
                __OGMA_BINDING_echo_i8(),
                __OGMA_BINDING_echo_i16(),
                __OGMA_BINDING_echo_i32(),
                __OGMA_BINDING_echo_u8(),
                __OGMA_BINDING_echo_u16(),
                __OGMA_BINDING_echo_u32(),
                __OGMA_BINDING_echo_tuple_record(),
                __OGMA_BINDING_echo_unit_record(),
                __OGMA_BINDING_echo_bool(),
                __OGMA_BINDING_overflow_i64(),
                __OGMA_BINDING_overflow_u64(),
            ],
        )
        .expect("all descriptors have checked generated adapters");
    let callbacks = slots
        .iter()
        .map(|slot| context.create_host_function(*slot).expect("host function"))
        .collect::<Vec<_>>();
    let values = callbacks
        .iter()
        .map(|handle| context.resolve(*handle).expect("host callback value"))
        .collect::<Vec<_>>();

    let invoke_point = function_id(&context, "invokePoint");
    let invoke_point_none = function_id(&context, "invokePointNone");
    let invoke_maybe_point_none = function_id(&context, "invokeMaybePointNone");
    let invoke_maybe_point_some = function_id(&context, "invokeMaybePointSome");
    let invoke_point_null = function_id(&context, "invokePointNull");
    let invoke_point_null_record = function_id(&context, "invokePointNullRecord");
    let invoke_result_invalid_tag = function_id(&context, "invokeResultInvalidTag");
    let invoke_point_invalid_surrogate = function_id(&context, "invokePointInvalidSurrogate");
    let invoke_direction = function_id(&context, "invokeDirection");
    let invoke_direction_overflow = function_id(&context, "invokeDirectionOverflow");
    let invoke_unit_direction = function_id(&context, "invokeUnitDirection");
    let invoke_tuple_record = function_id(&context, "invokeTupleRecord");
    let invoke_unit_record = function_id(&context, "invokeUnitRecord");
    let invoke_boolean = function_id(&context, "invokeBoolean");
    let invoke_large_integer_output = function_id(&context, "invokeLargeIntegerOutput");
    let invoke_pair = function_id(&context, "invokePair");
    let invoke_unknown = function_id(&context, "invokeUnknownDirection");
    let invoke_result_input = function_id(&context, "invokeResultInput");
    let invoke_i64 = function_id(&context, "invokeI64");
    let invoke_u64 = function_id(&context, "invokeU64");
    let catch_result_error = function_id(&context, "catchResultError");
    let invoke_result_success = function_id(&context, "invokeResultSuccess");
    let invoke_drop = function_id(&context, "invokeDrop");
    let invoke_integer = function_id(&context, "invokeInteger");

    assert_eq!(
        returned_number(&mut context, &invoke_point, &[values[0]]),
        49.0
    );
    assert!(matches!(
        context
            .execute(&invoke_point_none, &[values[0]], ExecutionRequest::default())
            .expect("optional fields")
            .completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_maybe_point_none,
                &[values[1]],
                ExecutionRequest::default()
            )
            .expect("top-level Option::None")
            .completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ));
    assert_eq!(
        returned_number(&mut context, &invoke_maybe_point_some, &[values[1]]),
        5.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_point_null,
                &[values[0]],
                ExecutionRequest::default()
            )
            .expect("null field conversion is a JS throw")
            .completion,
        ExecutionCompletion::Throw(_)
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_point_null_record,
                &[values[0]],
                ExecutionRequest::default()
            )
            .expect("null cannot be converted into an exported record")
            .completion,
        ExecutionCompletion::Throw(_)
    ));
    assert!(
        thrown_message(&mut context, &invoke_point_invalid_surrogate, &[values[0]])
            .starts_with("TypeError: ")
    );
    assert_eq!(
        returned_number(&mut context, &invoke_direction, &[values[2]]),
        7.0
    );
    assert_eq!(
        returned_number(&mut context, &invoke_pair, &[values[2]]),
        8.0
    );
    assert!(
        thrown_message(&mut context, &invoke_direction_overflow, &[values[2]])
            .starts_with("RangeError: ")
    );
    assert!(matches!(
        context
            .execute(&invoke_unknown, &[values[2]], ExecutionRequest::default())
            .expect("unknown enum discriminator")
            .completion,
        ExecutionCompletion::Throw(_)
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_unit_direction,
                &[values[2]],
                ExecutionRequest::default()
            )
            .expect("unit enum variants round-trip")
            .completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ));
    assert_eq!(
        returned_number(&mut context, &invoke_tuple_record, &[values[14]]),
        13.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_unit_record,
                &[values[15]],
                ExecutionRequest::default()
            )
            .expect("unit struct round-trip")
            .completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_boolean,
                &[values[16], Value::boolean(true)],
                ExecutionRequest::default()
            )
            .expect("bool round-trip")
            .completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ));
    assert!(
        thrown_message(&mut context, &invoke_large_integer_output, &[values[17]])
            .starts_with("RangeError: ")
    );
    assert!(
        thrown_message(&mut context, &invoke_large_integer_output, &[values[18]])
            .starts_with("RangeError: ")
    );
    assert_eq!(
        returned_number(&mut context, &invoke_result_input, &[values[3]]),
        -1.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_result_invalid_tag,
                &[values[3]],
                ExecutionRequest::default()
            )
            .expect("unknown Result discriminator is rejected")
            .completion,
        ExecutionCompletion::Throw(_)
    ));

    let max_safe = Value::number(9_007_199_254_740_991.0);
    assert_eq!(
        returned_number(&mut context, &invoke_i64, &[values[4], max_safe]),
        9_007_199_254_740_991.0
    );
    assert_eq!(
        returned_number(
            &mut context,
            &invoke_i64,
            &[values[4], Value::number(-9_007_199_254_740_991.0)]
        ),
        -9_007_199_254_740_991.0
    );
    assert!(
        thrown_message(
            &mut context,
            &invoke_i64,
            &[values[4], Value::number(9_007_199_254_740_992.0)]
        )
        .starts_with("RangeError: ")
    );
    assert!(matches!(
        context
            .execute(
                &invoke_i64,
                &[values[4], Value::number(-9_007_199_254_740_992.0)],
                ExecutionRequest::default()
            )
            .expect("negative unsafe integer is rejected")
            .completion,
        ExecutionCompletion::Throw(_)
    ));
    assert_eq!(
        returned_number(&mut context, &invoke_u64, &[values[5], max_safe]),
        9_007_199_254_740_991.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_u64,
                &[values[5], Value::number(-1.0)],
                ExecutionRequest::default()
            )
            .expect("negative unsigned input is rejected")
            .completion,
        ExecutionCompletion::Throw(_)
    ));

    assert!(matches!(
        context
            .execute(&catch_result_error, &[values[6]], ExecutionRequest::default())
            .expect("Result::Err propagates as a JS throw")
            .completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ));
    assert_eq!(
        returned_number(&mut context, &invoke_result_success, &[values[6]]),
        12.0
    );
    assert_eq!(
        returned_number(&mut context, &invoke_drop, &[values[7]]),
        29.0
    );

    let integer_bounds = [
        (8, -128.0, 127.0, -129.0, 128.0),
        (9, -32768.0, 32767.0, -32769.0, 32768.0),
        (10, -2147483648.0, 2147483647.0, -2147483649.0, 2147483648.0),
        (11, 0.0, 255.0, -1.0, 256.0),
        (12, 0.0, 65535.0, -1.0, 65536.0),
        (13, 0.0, 4294967295.0, -1.0, 4294967296.0),
    ];
    for (callback_index, minimum, maximum, below, above) in integer_bounds {
        assert_eq!(
            returned_number(
                &mut context,
                &invoke_integer,
                &[values[callback_index], Value::number(minimum)]
            ),
            minimum
        );
        assert_eq!(
            returned_number(
                &mut context,
                &invoke_integer,
                &[values[callback_index], Value::number(maximum)]
            ),
            maximum
        );
        for invalid in [below, above] {
            assert!(matches!(
                context
                    .execute(
                        &invoke_integer,
                        &[values[callback_index], Value::number(invalid)],
                        ExecutionRequest::default()
                    )
                    .expect("out-of-range integer completes as Throw")
                    .completion,
                ExecutionCompletion::Throw(_)
            ));
        }
    }
    assert!(
        thrown_message(
            &mut context,
            &invoke_integer,
            &[values[10], Value::boolean(true)]
        )
        .starts_with("TypeError: ")
    );

    for handle in callbacks {
        context.release(handle).expect("release callback root");
    }
    for slot in slots {
        context
            .unregister_host_function(slot)
            .expect("unregister generated adapter");
    }
}

#[test]
fn persistent_typed_handles_are_rooted_runtime_affine_and_generation_checked() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    let object = context.create_object().expect("ordinary object");
    let object_handle = context.persist_object(object).expect("typed object root");

    let slot = context
        .register_host_function(
            HostFunctionDescriptor::new(61_001, "mapping.identity"),
            |_call, arguments| Ok(ogma_embedding::HostCallCompletion::Normal(arguments[0])),
        )
        .expect("register identity callback");
    let callback = context
        .create_host_function(slot)
        .expect("persistent JavaScript function");
    let callback_value = context.resolve(callback).expect("resolve callback");
    let function_handle = context
        .persist_function(callback_value)
        .expect("typed function root");

    context.collect().expect("GC preserves both typed roots");
    assert_eq!(
        context
            .resolve_object(object_handle)
            .expect("object survives GC")
            .value_type(),
        ogma_embedding::ValueType::Object
    );
    assert_eq!(
        context
            .resolve_function(function_handle)
            .expect("function survives GC")
            .value_type(),
        ogma_embedding::ValueType::Function
    );
    assert!(context.persist_object(Value::number(1.0)).is_err());
    assert!(context.persist_function(object).is_err());

    let mut other_runtime = engine.create_runtime().expect("second Runtime");
    let other_context = other_runtime.create_context().expect("second Context");
    assert_eq!(
        other_context.resolve_object(object_handle).unwrap_err(),
        ogma_embedding::HeapError::WrongHeap
    );
    assert_eq!(
        other_context.resolve_function(function_handle).unwrap_err(),
        ogma_embedding::HeapError::WrongHeap
    );

    context
        .release_object(object_handle)
        .expect("object root releases");
    let replacement = context.create_object().expect("replacement object");
    let replacement_handle = context
        .persist_object(replacement)
        .expect("recycled root slot has a new generation");
    assert_eq!(
        context.resolve_object(object_handle).unwrap_err(),
        ogma_embedding::HeapError::StaleHostHandle
    );
    assert_eq!(
        context
            .resolve_object(replacement_handle)
            .expect("new generation resolves")
            .value_type(),
        ogma_embedding::ValueType::Object
    );

    context
        .release_function(function_handle)
        .expect("function root releases");
    assert_eq!(
        context.resolve_function(function_handle).unwrap_err(),
        ogma_embedding::HeapError::StaleHostHandle
    );
    assert_eq!(
        context.release_object(object_handle).unwrap_err(),
        ogma_embedding::HeapError::StaleHostHandle
    );
    context
        .release_object(replacement_handle)
        .expect("release replacement root");

    context
        .release(callback)
        .expect("release original callback root");
    context
        .unregister_host_function(slot)
        .expect("unregister callback");
}

#[test]
fn callback_scoped_value_borrow_exposes_no_reentrant_execution_and_releases_its_root() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function invoke(callback, value) { return callback(value); }",
        ))
        .expect("consumer module");
    let invoke = function_id(&context, "invoke");
    let slot = context
        .register_host_function(
            HostFunctionDescriptor::new(61_002, "mapping.scoped"),
            |call, arguments| {
                let number = call.with_scoped_value(arguments[0], |value| {
                    value
                        .as_number()
                        .map_err(ogma_interpreter::HostError::Runtime)?
                        .ok_or(ogma_interpreter::HostError::Denied)
                })?;
                Ok(ogma_embedding::HostCallCompletion::Normal(Value::number(
                    number + 1.0,
                )))
            },
        )
        .expect("register scoped callback");
    let callback = context
        .create_host_function(slot)
        .expect("persistent callback");
    let callback_value = context.resolve(callback).expect("callback value");
    let report = context
        .execute(
            &invoke,
            &[callback_value, Value::number(41.0)],
            ExecutionRequest::default(),
        )
        .expect("scoped callback execution");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
    ));
    context
        .collect()
        .expect("scoped value root released after callback");
    context.release(callback).expect("release callback root");
    context
        .unregister_host_function(slot)
        .expect("unregister callback");
}

#[test]
fn export_metadata_marks_owned_records_and_documents_the_safe_integer_profile() {
    assert_eq!(
        __OGMA_EXPORT_echo_point.parameters[0].value_type.kind,
        ExportValueKind::Object
    );
    assert_eq!(
        __OGMA_EXPORT_echo_point.result.kind,
        ExportValueKind::Object
    );
    assert_eq!(
        __OGMA_EXPORT_echo_i64.parameters[0].value_type.kind,
        ExportValueKind::I64
    );

    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .register_export_module(
            &MODULE,
            vec![
                __OGMA_BINDING_echo_point(),
                __OGMA_BINDING_maybe_point(),
                __OGMA_BINDING_echo_direction(),
                __OGMA_BINDING_consume_result(),
                __OGMA_BINDING_echo_i64(),
                __OGMA_BINDING_echo_u64(),
                __OGMA_BINDING_make_result(),
            ],
        )
        .expect("module declaration surface resolves every exported object type");
    let declarations = context
        .generate_typescript_declarations()
        .expect("declarations render all mappings");
    assert!(declarations.contains("readonly health: number | undefined;"));
    assert!(declarations.contains(r#"readonly result: { readonly __ogma_result: "ok";"#));
    assert!(declarations.contains("readonly meta: mapping.Meta;"));
    assert!(declarations.contains(r#"readonly __ogma_variant: "Diagonal";"#));
    assert!(declarations.contains("echo_point(value: mapping.Point): mapping.Point;"));
    assert!(declarations.contains("@throws {string}"));
    assert!(!declarations.contains(": any"));
}
