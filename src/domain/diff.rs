use super::value::{Fields, Value};

// Typed JSON writes every NaN as `"NaN"`, so a NaN's sign and payload do not survive it; every
// NaN agrees with every NaN. Any other double, and a geo point's coordinates, agree by bits.
#[must_use]
pub fn same(a: &Value, b: &Value) -> bool {
    agree(a, b, nan_or_bits)
}

#[must_use]
pub fn same_fields(a: &Fields, b: &Fields) -> bool {
    agree_fields(a, b, nan_or_bits)
}

fn nan_or_bits(x: f64, y: f64) -> bool {
    (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits()
}

pub(crate) fn agree(a: &Value, b: &Value, double: fn(f64, f64) -> bool) -> bool {
    match (a, b) {
        (Value::Double(x), Value::Double(y)) => double(*x, *y),
        (Value::Geo(x), Value::Geo(y)) => double(x.lat(), y.lat()) && double(x.lng(), y.lng()),
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| agree(x, y, double))
        }
        (Value::Map(xs), Value::Map(ys)) => agree_fields(xs, ys, double),
        (Value::Double(_) | Value::Geo(_) | Value::Array(_) | Value::Map(_), _) => false,
        (
            Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::String(_)
            | Value::Timestamp(_)
            | Value::Bytes(_)
            | Value::Ref(_)
            | Value::ForeignRef(_),
            _,
        ) => a == b,
    }
}

pub(crate) fn agree_fields(a: &Fields, b: &Fields, double: fn(f64, f64) -> bool) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((ka, x), (kb, y))| ka == kb && agree(x, y, double))
}
