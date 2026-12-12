//! JSON as obs-websocket and the stream carry it.

use serde::Serializer;
use serde_json::{Map, Number, Value};

/// A JSON object: request data, input settings, a transform.
pub type JsonObject = Map<String, Value>;

/// A number as JavaScript writes it: whole numbers without a fraction (`1920`, not `1920.0`), so
/// OBS reads integer settings as integers and files match the TypeScript runtime's byte for byte.
pub fn number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        // SAFETY of the cast: the value is whole and within the range f64 represents exactly.
        Value::Number(Number::from(value as i64))
    } else {
        Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

/// Serializes an `f64` as [`number`] does.
pub fn serialize_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(&number(*value), serializer)
}

/// Serializes an `Option<f64>` as [`number`] does.
pub fn serialize_optional_number<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serialize_number(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// A number as JavaScript's `String(number)` spells it, for CSS and text: `64`, `1.1`, `-0.5`.
pub fn js_number_string(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        // Rust prints the shortest representation that round-trips, as JavaScript does, for
        // every value a show sets (no exponents below 1e21).
        format!("{value}")
    }
}

/// Whether `observed` already satisfies `desired`: objects match recursively as subsets, arrays
/// need equal length and matching elements, and numbers compare by value whether OBS reports them
/// as integers or floats.
pub fn contains(observed: &JsonObject, desired: &JsonObject) -> bool {
    desired.iter().all(|(key, value)| observed.get(key).is_some_and(|current| contains_value(current, value)))
}

fn contains_value(observed: &Value, desired: &Value) -> bool {
    match (observed, desired) {
        (Value::Object(observed), Value::Object(desired)) => contains(observed, desired),
        (Value::Array(observed), Value::Array(desired)) => {
            observed.len() == desired.len()
                && observed.iter().zip(desired).all(|(current, value)| contains_value(current, value))
        }
        (Value::Number(observed), Value::Number(desired)) => observed.as_f64() == desired.as_f64(),
        _ => observed == desired,
    }
}

/// Builds a [`JsonObject`] from `key => value` pairs.
#[macro_export]
#[doc(hidden)]
macro_rules! object {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut object = $crate::json::JsonObject::new();
        $(object.insert(::std::string::String::from($key), ::serde_json::Value::from($value));)*
        object
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn whole_numbers_are_integers() {
        assert_eq!(number(1920.0).to_string(), "1920");
        assert_eq!(number(0.5).to_string(), "0.5");
        assert_eq!(number(-2.0).to_string(), "-2");
    }

    #[test]
    fn numbers_spell_as_javascript_does() {
        assert_eq!(js_number_string(64.0), "64");
        assert_eq!(js_number_string(1.1), "1.1");
        assert_eq!(js_number_string(-0.5), "-0.5");
    }

    #[test]
    fn containment_is_a_recursive_subset_with_numeric_equality() {
        let observed = json!({ "a": 1.0, "b": { "c": [1, 2], "d": true }, "extra": 3 });
        let desired = json!({ "a": 1, "b": { "c": [1, 2] } });
        assert!(contains(observed.as_object().unwrap(), desired.as_object().unwrap()));
        let wrong = json!({ "b": { "c": [1] } });
        assert!(!contains(observed.as_object().unwrap(), wrong.as_object().unwrap()));
    }
}
