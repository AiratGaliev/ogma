//! Checked value conversions used by generated Rust host-function adapters.
//!
//! This is the deliberately small OGM-56 primitive profile. Object receivers,
//! opaque Rust object handles, borrowed views and wider numeric mappings belong
//! to the follow-up interop work.

use crate::{HostCallContext, HostError, Value};
use ogma_runtime::ValueType;

/// Supplies the canonical Rust spelling used to verify an adapter against its descriptor.
pub trait OgmaType {
    /// Returns the canonical, non-aliased Rust spelling for this type.
    fn rust_type_name() -> String;
}

/// Converts a JavaScript value into an owned Rust argument.
pub trait FromOgmaValue: OgmaType + Sized {
    /// Performs a checked conversion; no JavaScript coercion is applied.
    fn from_ogma_value(
        context: &mut HostCallContext<'_>,
        value: Value,
    ) -> Result<Self, HostError>;
}

/// Converts an owned Rust result into a JavaScript value.
pub trait IntoOgmaValue: OgmaType {
    /// Creates the corresponding JavaScript value in the active Runtime.
    fn into_ogma_value(
        self,
        context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError>;
}

fn conversion_error(context: &mut HostCallContext<'_>, message: &str) -> HostError {
    match context.create_string(message) {
        Ok(value) => HostError::Throw(value),
        Err(error) => HostError::Runtime(error),
    }
}

fn number_value(
    context: &mut HostCallContext<'_>,
    value: Value,
) -> Result<f64, HostError> {
    value
        .as_number()
        .ok_or_else(|| conversion_error(context, "expected a JavaScript Number"))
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
    fn from_ogma_value(
        context: &mut HostCallContext<'_>,
        value: Value,
    ) -> Result<Self, HostError> {
        value
            .as_boolean()
            .ok_or_else(|| conversion_error(context, "expected a JavaScript Boolean"))
    }
}

impl IntoOgmaValue for bool {
    fn into_ogma_value(
        self,
        _context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError> {
        Ok(Value::boolean(self))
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
                if !number.is_finite()
                    || number.fract() != 0.0
                    || number < <$type>::MIN as f64
                    || number > <$type>::MAX as f64
                {
                    return Err(conversion_error(
                        context,
                        concat!("expected an integer in the range of ", stringify!($type)),
                    ));
                }
                Ok(number as $type)
            }
        }

        impl IntoOgmaValue for $type {
            fn into_ogma_value(
                self,
                _context: &mut HostCallContext<'_>,
            ) -> Result<Value, HostError> {
                Ok(Value::number(self as f64))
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
                if !number.is_finite()
                    || number.fract() != 0.0
                    || number < 0.0
                    || number > <$type>::MAX as f64
                {
                    return Err(conversion_error(
                        context,
                        concat!("expected a non-negative integer in the range of ", stringify!($type)),
                    ));
                }
                Ok(number as $type)
            }
        }

        impl IntoOgmaValue for $type {
            fn into_ogma_value(
                self,
                _context: &mut HostCallContext<'_>,
            ) -> Result<Value, HostError> {
                Ok(Value::number(self as f64))
            }
        }
    )+};
}

impl_unsigned_mapping!(u8, u16, u32);

impl OgmaType for f32 {
    fn rust_type_name() -> String {
        "f32".to_owned()
    }
}

impl FromOgmaValue for f32 {
    fn from_ogma_value(
        context: &mut HostCallContext<'_>,
        value: Value,
    ) -> Result<Self, HostError> {
        let number = number_value(context, value)?;
        let converted = number as f32;
        if number.is_finite() && !converted.is_finite() {
            return Err(conversion_error(context, "Number is outside the f32 range"));
        }
        Ok(converted)
    }
}

impl IntoOgmaValue for f32 {
    fn into_ogma_value(
        self,
        _context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError> {
        Ok(Value::number(f64::from(self)))
    }
}

impl OgmaType for f64 {
    fn rust_type_name() -> String {
        "f64".to_owned()
    }
}

impl FromOgmaValue for f64 {
    fn from_ogma_value(
        context: &mut HostCallContext<'_>,
        value: Value,
    ) -> Result<Self, HostError> {
        number_value(context, value)
    }
}

impl IntoOgmaValue for f64 {
    fn into_ogma_value(
        self,
        _context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError> {
        Ok(Value::number(self))
    }
}

impl OgmaType for String {
    fn rust_type_name() -> String {
        "String".to_owned()
    }
}

impl FromOgmaValue for String {
    fn from_ogma_value(
        context: &mut HostCallContext<'_>,
        value: Value,
    ) -> Result<Self, HostError> {
        if value.value_type() != ValueType::String {
            return Err(conversion_error(context, "expected a JavaScript String"));
        }
        let decoded = String::from_utf16(
            context
                .string_utf16(value)
                .map_err(HostError::Runtime)?,
        );
        decoded.map_err(|_| {
            conversion_error(
                context,
                "JavaScript String contains an unpaired UTF-16 surrogate",
            )
        })
    }
}

impl IntoOgmaValue for String {
    fn into_ogma_value(
        self,
        context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError> {
        context.create_string(&self).map_err(HostError::Runtime)
    }
}

impl OgmaType for () {
    fn rust_type_name() -> String {
        "()".to_owned()
    }
}

impl IntoOgmaValue for () {
    fn into_ogma_value(
        self,
        _context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError> {
        Ok(Value::undefined())
    }
}

impl<T: OgmaType> OgmaType for Option<T> {
    fn rust_type_name() -> String {
        format!("Option<{}>", T::rust_type_name())
    }
}

impl<T: FromOgmaValue> FromOgmaValue for Option<T> {
    fn from_ogma_value(
        context: &mut HostCallContext<'_>,
        value: Value,
    ) -> Result<Self, HostError> {
        if value.is_undefined() {
            Ok(None)
        } else {
            T::from_ogma_value(context, value).map(Some)
        }
    }
}

impl<T: IntoOgmaValue> IntoOgmaValue for Option<T> {
    fn into_ogma_value(
        self,
        context: &mut HostCallContext<'_>,
    ) -> Result<Value, HostError> {
        match self {
            Some(value) => value.into_ogma_value(context),
            None => Ok(Value::undefined()),
        }
    }
}

impl<T: OgmaType, E: OgmaType> OgmaType for Result<T, E> {
    fn rust_type_name() -> String {
        format!("Result<{}, {}>", T::rust_type_name(), E::rust_type_name())
    }
}
