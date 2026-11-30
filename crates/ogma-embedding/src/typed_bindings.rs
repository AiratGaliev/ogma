//! Checked Rust ↔ JavaScript value conversions for generated host adapters.
//!
//! Primitive values are copied. Strings and exported records are owned copies.
//! JavaScript objects/functions cross the boundary only through opaque,
//! Runtime/thread-affine persistent handles or callback-scoped rooted borrows.

use crate::{HostCallContext, HostError, Value};
use ogma_runtime::ValueType;

/// Supplies the canonical Rust spelling used to verify an adapter against its descriptor.
pub trait OgmaType {
    /// Returns the canonical, non-aliased Rust spelling for this type.
    fn rust_type_name() -> String;
}

/// Runtime conversion implementation generated for an exported Rust struct or enum.
pub trait OgmaValue: OgmaType + Sized {
    /// Converts an ordinary JavaScript record into an owned Rust value.
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError>;

    /// Copies this Rust value into a fresh ordinary JavaScript record without moving its fields.
    fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError>;
}

/// Converts a JavaScript value into an owned Rust argument.
pub trait FromOgmaValue: OgmaType + Sized {
    /// Performs a checked conversion; no JavaScript coercion is applied.
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError>;
}

/// Converts a Rust result into a JavaScript value without consuming it.
pub trait ToOgmaValue: OgmaType {
    /// Creates the corresponding JavaScript value in the active Runtime.
    fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError>;
}

impl<T: OgmaValue> FromOgmaValue for T {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        <T as OgmaValue>::from_ogma_value(context, value)
    }
}

impl<T: OgmaValue> ToOgmaValue for T {
    fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        <T as OgmaValue>::to_ogma_value(self, context)
    }
}

fn conversion_error(context: &mut HostCallContext<'_>, message: &str) -> HostError {
    context.type_error(message)
}

fn conversion_range_error(context: &mut HostCallContext<'_>, message: &str) -> HostError {
    context.range_error(message)
}

fn number_value(context: &mut HostCallContext<'_>, value: Value) -> Result<f64, HostError> {
    value
        .as_number()
        .ok_or_else(|| conversion_error(context, "expected a JavaScript Number"))
}

fn require_record(context: &mut HostCallContext<'_>, value: Value) -> Result<(), HostError> {
    if value.value_type() == ValueType::Object {
        Ok(())
    } else {
        Err(conversion_error(
            context,
            "expected a JavaScript Object record",
        ))
    }
}

fn own_property(
    context: &mut HostCallContext<'_>,
    object: Value,
    name: &str,
) -> Result<Value, HostError> {
    context
        .read_own_property(object, name)
        .map_err(HostError::Runtime)
}

fn set_property(
    context: &mut HostCallContext<'_>,
    object: Value,
    name: &str,
    value: Value,
) -> Result<(), HostError> {
    context
        .define_own_data_property(object, name, value)
        .map_err(HostError::Runtime)
}

pub(crate) fn argument_count_error(
    context: &mut HostCallContext<'_>,
    expected: usize,
    actual: usize,
) -> HostError {
    conversion_error(
        context,
        &format!("expected {expected} host arguments, received {actual}"),
    )
}

impl OgmaType for bool {
    fn rust_type_name() -> String {
        "bool".to_owned()
    }
}

impl FromOgmaValue for bool {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        value
            .as_boolean()
            .ok_or_else(|| conversion_error(context, "expected a JavaScript Boolean"))
    }
}

impl ToOgmaValue for bool {
    fn to_ogma_value(&self, _context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        Ok(Value::boolean(*self))
    }
}

macro_rules! impl_integer_mapping {
    ($($type:ty),+ $(,)?) => {$(
        impl OgmaType for $type {
            fn rust_type_name() -> String {
                stringify!($type).to_owned()
            }
        }

        impl FromOgmaValue for $type {
            fn from_ogma_value(
                context: &mut HostCallContext<'_>,
                value: Value,
            ) -> Result<Self, HostError> {
                let number = number_value(context, value)?;
                if !number.is_finite() || number.fract() != 0.0 {
                    return Err(conversion_error(
                        context,
                        concat!("expected an integer for Rust ", stringify!($type)),
                    ));
                }
                if number < <$type>::MIN as f64 || number > <$type>::MAX as f64 {
                    return Err(conversion_range_error(
                        context,
                        concat!("integer is outside the range of Rust ", stringify!($type)),
                    ));
                }
                Ok(number as $type)
            }
        }

        impl ToOgmaValue for $type {
            fn to_ogma_value(
                &self,
                _context: &mut HostCallContext<'_>,
            ) -> Result<Value, HostError> {
                Ok(Value::number(*self as f64))
            }
        }
    )+};
}

impl_integer_mapping!(i8, i16, i32);

macro_rules! impl_unsigned_mapping {
    ($($type:ty),+ $(,)?) => {$(
        impl OgmaType for $type {
            fn rust_type_name() -> String {
                stringify!($type).to_owned()
            }
        }

        impl FromOgmaValue for $type {
            fn from_ogma_value(
                context: &mut HostCallContext<'_>,
                value: Value,
            ) -> Result<Self, HostError> {
                let number = number_value(context, value)?;
                if !number.is_finite() || number.fract() != 0.0 {
                    return Err(conversion_error(
                        context,
                        concat!("expected an integer for Rust ", stringify!($type)),
                    ));
                }
                if number < 0.0 || number > <$type>::MAX as f64 {
                    return Err(conversion_range_error(
                        context,
                        concat!("integer is outside the range of Rust ", stringify!($type)),
                    ));
                }
                Ok(number as $type)
            }
        }

        impl ToOgmaValue for $type {
            fn to_ogma_value(
                &self,
                _context: &mut HostCallContext<'_>,
            ) -> Result<Value, HostError> {
                Ok(Value::number(*self as f64))
            }
        }
    )+};
}

impl_unsigned_mapping!(u8, u16, u32);

// JavaScript Number is binary64. Values outside this range cannot be represented
// as exact integers, so i64/u64 use a checked safe-integer subset until BigInt exists.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

macro_rules! impl_safe_64bit_integer {
    ($type:ty, $minimum:expr, $maximum:expr, $message:literal) => {
        impl OgmaType for $type {
            fn rust_type_name() -> String {
                stringify!($type).to_owned()
            }
        }

        impl FromOgmaValue for $type {
            fn from_ogma_value(
                context: &mut HostCallContext<'_>,
                value: Value,
            ) -> Result<Self, HostError> {
                let number = number_value(context, value)?;
                if !number.is_finite() || number.fract() != 0.0 {
                    return Err(conversion_error(context, $message));
                }
                if number < $minimum || number > $maximum {
                    return Err(conversion_range_error(context, $message));
                }
                Ok(number as $type)
            }
        }

        impl ToOgmaValue for $type {
            fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
                if (*self as f64) < $minimum || (*self as f64) > $maximum {
                    return Err(conversion_range_error(context, $message));
                }
                Ok(Value::number(*self as f64))
            }
        }
    };
}

impl_safe_64bit_integer!(
    i64,
    -MAX_SAFE_INTEGER,
    MAX_SAFE_INTEGER,
    "expected an exact JavaScript safe integer for Rust i64"
);
impl_safe_64bit_integer!(
    u64,
    0.0,
    MAX_SAFE_INTEGER,
    "expected an exact JavaScript safe integer for Rust u64"
);

impl OgmaType for f32 {
    fn rust_type_name() -> String {
        "f32".to_owned()
    }
}

impl FromOgmaValue for f32 {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        let number = number_value(context, value)?;
        let converted = number as f32;
        if number.is_finite() && !converted.is_finite() {
            return Err(conversion_range_error(
                context,
                "Number is outside the f32 range",
            ));
        }
        Ok(converted)
    }
}

impl ToOgmaValue for f32 {
    fn to_ogma_value(&self, _context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        Ok(Value::number(f64::from(*self)))
    }
}

impl OgmaType for f64 {
    fn rust_type_name() -> String {
        "f64".to_owned()
    }
}

impl FromOgmaValue for f64 {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        number_value(context, value)
    }
}

impl ToOgmaValue for f64 {
    fn to_ogma_value(&self, _context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        Ok(Value::number(*self))
    }
}

impl OgmaType for String {
    fn rust_type_name() -> String {
        "String".to_owned()
    }
}

impl FromOgmaValue for String {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        if value.value_type() != ValueType::String {
            return Err(conversion_error(context, "expected a JavaScript String"));
        }
        let decoded = String::from_utf16(context.string_utf16(value).map_err(HostError::Runtime)?);
        decoded.map_err(|_| {
            conversion_error(
                context,
                "JavaScript String contains an unpaired UTF-16 surrogate",
            )
        })
    }
}

impl ToOgmaValue for String {
    fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        context.create_string(self).map_err(HostError::Runtime)
    }
}

impl OgmaType for () {
    fn rust_type_name() -> String {
        "()".to_owned()
    }
}

impl FromOgmaValue for () {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        if value.is_undefined() {
            Ok(())
        } else {
            Err(conversion_error(
                context,
                "expected undefined for Rust unit",
            ))
        }
    }
}

impl ToOgmaValue for () {
    fn to_ogma_value(&self, _context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        Ok(Value::undefined())
    }
}

impl<T: OgmaType> OgmaType for Option<T> {
    fn rust_type_name() -> String {
        format!("Option<{}>", T::rust_type_name())
    }
}

impl<T: FromOgmaValue> FromOgmaValue for Option<T> {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        if value.is_undefined() {
            Ok(None)
        } else {
            T::from_ogma_value(context, value).map(Some)
        }
    }
}

impl<T: ToOgmaValue> ToOgmaValue for Option<T> {
    fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        match self {
            Some(value) => value.to_ogma_value(context),
            None => Ok(Value::undefined()),
        }
    }
}

impl<T: OgmaType, E: OgmaType> OgmaType for Result<T, E> {
    fn rust_type_name() -> String {
        format!("Result<{}, {}>", T::rust_type_name(), E::rust_type_name())
    }
}

/// Result values used as record fields are represented as a discriminated record.
/// Function return Result<T, E> continues to map Ok(T) to a normal completion and Err(E) to Throw(E).
impl<T: FromOgmaValue, E: FromOgmaValue> FromOgmaValue for Result<T, E> {
    fn from_ogma_value(context: &mut HostCallContext<'_>, value: Value) -> Result<Self, HostError> {
        require_record(context, value)?;
        let tag_value = own_property(context, value, "__ogma_result")?;
        let tag = String::from_ogma_value(context, tag_value)?;
        match tag.as_str() {
            "ok" => {
                let field = own_property(context, value, "value")?;
                T::from_ogma_value(context, field).map(Ok)
            }
            "err" => {
                let field = own_property(context, value, "error")?;
                E::from_ogma_value(context, field).map(Err)
            }
            _ => Err(conversion_error(
                context,
                "expected a Result record tagged with __ogma_result: \"ok\" or \"err\"",
            )),
        }
    }
}

impl<T: ToOgmaValue, E: ToOgmaValue> ToOgmaValue for Result<T, E> {
    fn to_ogma_value(&self, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        context.with_rooted_object(|context, object| {
            match self {
                Ok(value) => {
                    let tag = context.create_string("ok").map_err(HostError::Runtime)?;
                    set_property(context, object, "__ogma_result", tag)?;
                    let value = value.to_ogma_value(context)?;
                    set_property(context, object, "value", value)?;
                }
                Err(error) => {
                    let tag = context.create_string("err").map_err(HostError::Runtime)?;
                    set_property(context, object, "__ogma_result", tag)?;
                    let error = error.to_ogma_value(context)?;
                    set_property(context, object, "error", error)?;
                }
            }
            Ok(object)
        })
    }
}
