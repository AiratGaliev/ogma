//! End-to-end checked Rust ↔ JavaScript mapping and handle-lifetime tests.

// These public types are compile-time export fixtures in a private integration-test crate.
#![allow(missing_docs)]

use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    Engine, EngineConfig, ExecutionCompletion, ExecutionRequest, ExportFunctionDescriptor,
    ExportModuleDescriptor, ExportTypeDescriptor, ExportValueKind, HostCallCompletion,
    HostCallContext, HostError, HostFunctionDescriptor, Value, ogma_export,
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

#[derive(Clone, Copy)]
enum FixturePayload {
    Value(Value),
    String(&'static str),
}

fn define_fixture_property(
    context: &mut HostCallContext<'_>,
    object: Value,
    name: &str,
    value: Value,
) -> Result<(), HostError> {
    context
        .define_own_data_property(object, name, value)
        .map_err(HostError::Runtime)
}

fn add_fixture_result(
    context: &mut HostCallContext<'_>,
    parent: Value,
    property: &str,
    tag: &str,
    payload_key: &str,
    payload: FixturePayload,
) -> Result<(), HostError> {
    context.with_rooted_object(|context, result| {
        let tag = context.create_string(tag).map_err(HostError::Runtime)?;
        define_fixture_property(context, result, "__ogma_result", tag)?;
        let payload = match payload {
            FixturePayload::Value(value) => value,
            FixturePayload::String(text) => {
                context.create_string(text).map_err(HostError::Runtime)?
            }
        };
        define_fixture_property(context, result, payload_key, payload)?;
        define_fixture_property(context, parent, property, result)?;
        Ok(())
    })
}

fn add_fixture_meta(
    context: &mut HostCallContext<'_>,
    parent: Value,
    label: Option<Value>,
    label_fallback: &str,
    finished_tag: &str,
    finished_payload: FixturePayload,
) -> Result<(), HostError> {
    context.with_rooted_object(|context, meta| {
        let label = match label {
            Some(value) => value,
            None => context
                .create_string(label_fallback)
                .map_err(HostError::Runtime)?,
        };
        define_fixture_property(context, meta, "label", label)?;
        let payload_key = if finished_tag == "err" {
            "error"
        } else {
            "value"
        };
        add_fixture_result(
            context,
            meta,
            "finished",
            finished_tag,
            payload_key,
            finished_payload,
        )?;
        define_fixture_property(context, parent, "meta", meta)?;
        Ok(())
    })
}

fn make_mapping_fixture(
    context: &mut HostCallContext<'_>,
    kind: u32,
    label: Option<Value>,
) -> Result<Value, HostError> {
    match kind {
        0..=5 => context.with_rooted_object(|context, point| {
            let (
                x,
                y,
                health,
                label_text,
                finished_tag,
                finished_payload,
                result_tag,
                result_payload,
            ) = match kind {
                0 => (
                    19.5,
                    22.5,
                    Value::number(1.0),
                    "nested",
                    "ok",
                    FixturePayload::Value(Value::undefined()),
                    "ok",
                    FixturePayload::Value(Value::number(4.0)),
                ),
                1 => (
                    1.0,
                    2.0,
                    Value::undefined(),
                    "none",
                    "err",
                    FixturePayload::String("not finished"),
                    "err",
                    FixturePayload::String("preserved"),
                ),
                2 => (
                    2.0,
                    3.0,
                    Value::undefined(),
                    "some",
                    "ok",
                    FixturePayload::Value(Value::undefined()),
                    "ok",
                    FixturePayload::Value(Value::number(5.0)),
                ),
                3 => (
                    1.0,
                    2.0,
                    Value::undefined(),
                    "invalid",
                    "ok",
                    FixturePayload::Value(Value::undefined()),
                    "ok",
                    FixturePayload::Value(Value::number(1.0)),
                ),
                4 => (
                    1.0,
                    2.0,
                    Value::null(),
                    "null",
                    "ok",
                    FixturePayload::Value(Value::undefined()),
                    "ok",
                    FixturePayload::Value(Value::number(1.0)),
                ),
                _ => (
                    1.0,
                    2.0,
                    Value::undefined(),
                    "bad-tag",
                    "ok",
                    FixturePayload::Value(Value::undefined()),
                    "unknown",
                    FixturePayload::Value(Value::number(1.0)),
                ),
            };
            define_fixture_property(context, point, "x", Value::number(x))?;
            define_fixture_property(context, point, "y", Value::number(y))?;
            define_fixture_property(context, point, "health", health)?;
            let label = if kind == 3 {
                Some(
                    context
                        .create_string_utf16(&[0xD800])
                        .map_err(HostError::Runtime)?,
                )
            } else {
                label
            };
            add_fixture_meta(
                context,
                point,
                label,
                label_text,
                finished_tag,
                finished_payload,
            )?;
            add_fixture_result(
                context,
                point,
                "result",
                result_tag,
                if result_tag == "err" {
                    "error"
                } else {
                    "value"
                },
                result_payload,
            )?;
            Ok(point)
        }),
        10..=15 => context.with_rooted_object(|context, direction| {
            let (tag, x, y) = match kind {
                10 => ("Diagonal", Some(3.0), Some(4.0)),
                11 => ("Diagonal", Some(3.5e38), Some(1.0)),
                12 => ("North", None, None),
                13 => ("Unknown", None, None),
                14 => ("Pair", None, None),
                _ => ("Unit", None, None),
            };
            let tag = context.create_string(tag).map_err(HostError::Runtime)?;
            define_fixture_property(context, direction, "__ogma_variant", tag)?;
            if let (Some(x), Some(y)) = (x, y) {
                define_fixture_property(context, direction, "x", Value::number(x))?;
                define_fixture_property(context, direction, "y", Value::number(y))?;
            }
            if kind == 14 {
                define_fixture_property(context, direction, "0", Value::number(7.0))?;
                let east = context.create_string("east").map_err(HostError::Runtime)?;
                define_fixture_property(context, direction, "1", east)?;
            }
            Ok(direction)
        }),
        20 => context.with_rooted_object(|context, record| {
            define_fixture_property(context, record, "0", Value::number(12.0))?;
            let text = context.create_string("tuple").map_err(HostError::Runtime)?;
            define_fixture_property(context, record, "1", text)?;
            Ok(record)
        }),
        21 => context.with_rooted_object(|_context, record| Ok(record)),
        30 => context.with_rooted_object(|context, record| {
            define_fixture_property(context, record, "value", Value::number(29.0))?;
            Ok(record)
        }),
        40 => context.with_rooted_object(|context, result| {
            let tag = context.create_string("err").map_err(HostError::Runtime)?;
            define_fixture_property(context, result, "__ogma_result", tag)?;
            let error = context
                .create_string("expected")
                .map_err(HostError::Runtime)?;
            define_fixture_property(context, result, "error", error)?;
            Ok(result)
        }),
        _ => Err(HostError::Denied),
    }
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
    let factory_slot = context
        .register_host_function(
            HostFunctionDescriptor::new(60_201, "mapping.makeFixture"),
            |call, arguments| {
                let kind = arguments
                    .first()
                    .copied()
                    .and_then(Value::as_number)
                    .ok_or(HostError::Denied)? as u32;
                let label = arguments.get(1).copied();
                let value = make_mapping_fixture(call, kind, label)?;
                Ok(HostCallCompletion::Normal(value))
            },
        )
        .expect("register typed mapping fixture factory");
    let factory_handle = context
        .create_host_function(factory_slot)
        .expect("create mapping fixture factory");
    let factory_value = context
        .resolve(factory_handle)
        .expect("resolve fixture factory");

    context
        .load_module(compile_module(
            r#"
function invokePoint(callback, factory) {
    const point = callback(factory(0));
    return point.x + point.y + point.health + point.result.value;
}
function invokePointNone(callback, factory) {
    return callback(factory(1)).health;
}
function invokeMaybePointNone(callback) {
    return callback(undefined);
}
function invokeMaybePointSome(callback, factory) {
    const point = callback(factory(2));
    return point.x + point.y;
}
function invokePointInvalidSurrogate(callback, factory) {
    return callback(factory(3));
}
function invokePointNull(callback, factory) {
    return callback(factory(4));
}
function invokePointNullRecord(callback) {
    return callback(null);
}
function invokeResultInvalidTag(callback, factory) {
    return callback(factory(5));
}
function invokeDirection(callback, factory) {
    const direction = callback(factory(10));
    return direction.x + direction.y;
}
function invokeDirectionOverflow(callback, factory) {
    return callback(factory(11));
}
function invokeUnitDirection(callback, factory) {
    const north = callback(factory(12));
    callback(north);
    const unit = callback(factory(15));
    return callback(unit);
}
function invokeTupleRecord(callback, factory) {
    return callback(factory(20));
}
function invokeUnitRecord(callback, factory) {
    return callback(factory(21));
}
function invokeBoolean(callback, value) {
    return callback(value);
}
function invokeLargeIntegerOutput(callback) {
    return callback();
}
function invokePair(callback, factory) {
    const direction = callback(factory(14));
    return callback(direction);
}
function invokeUnknownDirection(callback, factory) {
    return callback(factory(13));
}
function invokeResultInput(callback, factory) {
    return callback(factory(40));
}
function invokeI64(callback, value) {
    return callback(value);
}
function invokeU64(callback, value) {
    return callback(value);
}
function invokeResultSuccess(callback) {
    const point = callback(true);
    return point.x + point.y + point.result.value;
}
function invokeResultError(callback) {
    return callback(false);
}
function invokeDrop(callback, factory) {
    return callback(factory(30)).value;
}
function invokeInteger(callback, value) {
    return callback(value);
}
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
    let invoke_result_error = function_id(&context, "invokeResultError");
    let invoke_result_success = function_id(&context, "invokeResultSuccess");
    let invoke_drop = function_id(&context, "invokeDrop");
    let invoke_integer = function_id(&context, "invokeInteger");

    assert_eq!(
        returned_number(&mut context, &invoke_point, &[values[0], factory_value]),
        49.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_point_none,
                &[values[0], factory_value],
                ExecutionRequest::default()
            )
            .expect("optional and nested Result fields")
            .completion,
        ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Undefined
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
        ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Undefined
    ));
    assert_eq!(
        returned_number(
            &mut context,
            &invoke_maybe_point_some,
            &[values[1], factory_value]
        ),
        5.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_point_null,
                &[values[0], factory_value],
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
        thrown_message(
            &mut context,
            &invoke_point_invalid_surrogate,
            &[values[0], factory_value]
        )
        .starts_with("TypeError: ")
    );
    assert_eq!(
        returned_number(&mut context, &invoke_direction, &[values[2], factory_value]),
        7.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_pair,
                &[values[2], factory_value],
                ExecutionRequest::default()
            )
            .expect("tuple enum round-trip")
            .completion,
        ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Object
    ));
    assert!(
        thrown_message(
            &mut context,
            &invoke_direction_overflow,
            &[values[2], factory_value]
        )
        .starts_with("RangeError: ")
    );
    assert!(matches!(
        context
            .execute(
                &invoke_unknown,
                &[values[2], factory_value],
                ExecutionRequest::default()
            )
            .expect("unknown enum discriminator")
            .completion,
        ExecutionCompletion::Throw(_)
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_unit_direction,
                &[values[2], factory_value],
                ExecutionRequest::default()
            )
            .expect("unit enum variants round-trip")
            .completion,
        ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Object
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_tuple_record,
                &[values[14], factory_value],
                ExecutionRequest::default()
            )
            .expect("tuple record round-trip")
            .completion,
        ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Object
    ));
    assert!(matches!(
        context
            .execute(
                &invoke_unit_record,
                &[values[15], factory_value],
                ExecutionRequest::default()
            )
            .expect("unit struct round-trip")
            .completion,
        ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Object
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
        returned_number(
            &mut context,
            &invoke_result_input,
            &[values[3], factory_value]
        ),
        -1.0
    );
    assert!(matches!(
        context
            .execute(
                &invoke_result_invalid_tag,
                &[values[0], factory_value],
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
    assert!(
        thrown_message(
            &mut context,
            &invoke_i64,
            &[values[4], Value::number(-9_007_199_254_740_992.0)]
        )
        .starts_with("RangeError: ")
    );
    assert_eq!(
        returned_number(&mut context, &invoke_u64, &[values[5], max_safe]),
        9_007_199_254_740_991.0
    );
    assert!(
        thrown_message(&mut context, &invoke_u64, &[values[5], Value::number(-1.0)])
            .starts_with("RangeError: ")
    );

    assert_eq!(
        thrown_message(&mut context, &invoke_result_error, &[values[6]]),
        "point unavailable"
    );
    assert_eq!(
        returned_number(&mut context, &invoke_result_success, &[values[6]]),
        12.0
    );
    assert_eq!(
        returned_number(&mut context, &invoke_drop, &[values[7], factory_value]),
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

    context
        .release(factory_handle)
        .expect("release fixture factory root");
    context
        .unregister_host_function(factory_slot)
        .expect("unregister fixture factory");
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
