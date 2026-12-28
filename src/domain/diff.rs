use itertools::Itertools as _;

use super::field::{FieldPath, FieldPathError};
use super::value::{Fields, Value};

/// A missing side means the field is absent, which is not the same as a `null` value.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub field: FieldPath,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// One change per field that differs, sorted by field path. Non-empty maps on both sides are
/// compared field by field, anything else as a whole.
pub fn diff(before: &Fields, after: &Fields) -> Result<Vec<Change>, FieldPathError> {
    diff_below(&[], before, after)
}

fn diff_below(
    parent: &[String],
    before: &Fields,
    after: &Fields,
) -> Result<Vec<Change>, FieldPathError> {
    before
        .keys()
        .merge(after.keys())
        .dedup()
        .map(|key| {
            let segments: Vec<String> = parent.iter().chain([key]).cloned().collect();
            match (before.get(key), after.get(key)) {
                (Some(Value::Map(b)), Some(Value::Map(a))) if !b.is_empty() && !a.is_empty() => {
                    diff_below(&segments, b, a)
                }
                (b, a) if b.zip(a).is_some_and(|(b, a)| same(b, a)) => Ok(Vec::new()),
                (b, a) => FieldPath::from_segments(segments).map(|field| {
                    vec![Change {
                        field,
                        before: b.cloned(),
                        after: a.cloned(),
                    }]
                }),
            }
        })
        .flatten_ok()
        .collect()
}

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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::domain::arb;

    fn fields(pairs: &[(&str, Value)]) -> Fields {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(fields(pairs))
    }

    fn list(items: &[&str]) -> Value {
        Value::Array(items.iter().map(|s| Value::from(*s)).collect())
    }

    fn change(field: &str, before: Option<Value>, after: Option<Value>) -> Change {
        Change {
            field: field.parse().unwrap(),
            before,
            after,
        }
    }

    #[test]
    fn diff_lists_each_changed_field_once() {
        let before = fields(&[
            ("plan", "free".into()),
            ("tags", list(&["a"])),
            ("legacyId", "x9".into()),
        ]);
        let after = fields(&[
            ("plan", "pro".into()),
            ("tags", list(&["a", "beta"])),
            ("note", "hi".into()),
        ]);
        assert_eq!(
            diff(&before, &after),
            Ok(vec![
                change("legacyId", Some("x9".into()), None),
                change("note", None, Some("hi".into())),
                change("plan", Some("free".into()), Some("pro".into())),
                change("tags", Some(list(&["a"])), Some(list(&["a", "beta"]))),
            ])
        );

        let nested = fields(&[("a", map(&[("x", Value::Int(1)), ("y", Value::Int(2))]))]);
        let edited = fields(&[(
            "a",
            map(&[("x", Value::Int(9)), ("y", Value::Int(2)), ("z", map(&[]))]),
        )]);
        assert_eq!(
            diff(&nested, &edited),
            Ok(vec![
                change("a.x", Some(Value::Int(1)), Some(Value::Int(9))),
                change("a.z", None, Some(map(&[]))),
            ])
        );

        let inner = map(&[("x", Value::Int(1))]);
        assert_eq!(
            diff(
                &fields(&[("a", inner.clone())]),
                &fields(&[("a", "s".into())])
            ),
            Ok(vec![change("a", Some(inner), Some("s".into()))])
        );
        assert_eq!(
            diff(&fields(&[("n", Value::Null)]), &Fields::new()),
            Ok(vec![change("n", Some(Value::Null), None)])
        );

        let nan = fields(&[("n", Value::Double(f64::NAN))]);
        assert_eq!(diff(&nan, &nan), Ok(vec![]));
        assert_eq!(
            diff(
                &fields(&[("n", Value::Int(1))]),
                &fields(&[("n", Value::Double(1.0))])
            ),
            Ok(vec![change(
                "n",
                Some(Value::Int(1)),
                Some(Value::Double(1.0))
            )])
        );
        assert!(diff(&fields(&[("", Value::Int(1))]), &Fields::new()).is_err());
    }

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn diff_is_empty_exactly_when_nothing_changed(a in arb::fields(), b in arb::fields()) {
            if let Ok(changes) = diff(&a, &b) {
                prop_assert_eq!(changes.is_empty(), same_fields(&a, &b), "{:?}", changes);
                prop_assert!(changes.iter().zip(changes.iter().skip(1)).all(|(x, y)| x.field < y.field));
                let unchanged = |c: &Change| {
                    c.before.as_ref().zip(c.after.as_ref()).is_some_and(|(x, y)| same(x, y))
                };
                prop_assert!(!changes.iter().any(unchanged), "{:?}", changes);
            }
            prop_assert_eq!(diff(&a, &a), Ok(vec![]));
        }
    }
}
