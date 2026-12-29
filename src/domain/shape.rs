use std::collections::{BTreeMap, BTreeSet};

use itertools::Itertools as _;

use super::document::Document;
use super::field::FieldPath;
use super::value::{Fields, Value};

const MAX_FIELD_DEPTH: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ValueType {
    Null,
    Bool,
    Int,
    Double,
    String,
    Timestamp,
    Bytes,
    Ref,
    Geo,
    Array,
    Map,
}

impl ValueType {
    #[must_use]
    pub fn of(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Int(_) => Self::Int,
            Value::Double(_) => Self::Double,
            Value::String(_) => Self::String,
            Value::Timestamp(_) => Self::Timestamp,
            Value::Bytes(_) => Self::Bytes,
            Value::Ref(_) | Value::ForeignRef(_) => Self::Ref,
            Value::Geo(_) => Self::Geo,
            Value::Array(_) => Self::Array,
            Value::Map(_) => Self::Map,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Double => "double",
            Self::String => "string",
            Self::Timestamp => "timestamp",
            Self::Bytes => "bytes",
            Self::Ref => "ref",
            Self::Geo => "geo",
            Self::Array => "array",
            Self::Map => "map",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FieldShape {
    pub types: BTreeMap<ValueType, usize>,
}

impl FieldShape {
    /// A document that holds the field counts under exactly one type.
    #[must_use]
    pub fn present(&self) -> usize {
        self.types.values().sum()
    }

    /// Null does not count: it is how an optional field is usually left empty.
    #[must_use]
    pub fn mixed(&self) -> bool {
        self.types
            .keys()
            .filter(|kind| **kind != ValueType::Null)
            .nth(1)
            .is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionShape {
    pub sampled: usize,
    pub fields: BTreeMap<FieldPath, FieldShape>,
}

impl CollectionShape {
    #[must_use]
    pub fn of(docs: &[Document]) -> Self {
        let fields = docs
            .iter()
            .flat_map(|doc| nested_keys(&[], &doc.data))
            .filter_map(|(segments, value)| {
                let path = FieldPath::from_segments(segments).ok()?;
                Some((path, ValueType::of(value)))
            })
            .fold(
                BTreeMap::<FieldPath, FieldShape>::new(),
                |mut fields, (path, kind)| {
                    *fields
                        .entry(path)
                        .or_default()
                        .types
                        .entry(kind)
                        .or_default() += 1;
                    fields
                },
            );
        Self {
            sampled: docs.len(),
            fields,
        }
    }
}

#[must_use]
pub fn field_names(docs: &[Document]) -> BTreeSet<FieldPath> {
    CollectionShape::of(docs).fields.into_keys().collect()
}

/// A document yields each path once.
fn nested_keys<'a>(prefix: &[String], fields: &'a Fields) -> Vec<(Vec<String>, &'a Value)> {
    fields
        .iter()
        .flat_map(|(key, value)| {
            let path = prefix.iter().cloned().chain([key.clone()]).collect_vec();
            let below = if let Value::Map(inner) = value
                && path.len() < MAX_FIELD_DEPTH
            {
                nested_keys(&path, inner)
            } else {
                Vec::new()
            };
            std::iter::once((path, value)).chain(below)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::*;
    use crate::domain::{GeoPoint, arb};

    fn doc(data: Fields) -> Document {
        Document {
            path: "users/u1".parse().unwrap(),
            update_time: "2026-01-01T00:00:00Z".parse().unwrap(),
            data,
        }
    }

    fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
        Value::Map(
            entries
                .map(|(k, v)| (k.to_owned(), v))
                .into_iter()
                .collect(),
        )
    }

    fn names(docs: &[Document]) -> Vec<String> {
        field_names(docs)
            .iter()
            .map(FieldPath::to_firestore)
            .collect()
    }

    #[test]
    fn field_names_include_nested() {
        let data = [
            ("a".to_owned(), Value::Int(1)),
            ("b".to_owned(), map([("c", Value::Int(2))])),
        ]
        .into_iter()
        .collect();
        assert_eq!(names(&[doc(data)]), ["a", "b", "b.c"]);
    }

    #[test]
    fn field_names_stop_at_depth_3_skip_arrays_and_quote_odd_keys() {
        let deep = map([("b", map([("c", map([("d", Value::Int(1))]))]))]);
        let data = [
            ("a".to_owned(), deep),
            (
                "list".to_owned(),
                Value::Array(vec![map([("x", Value::Null)])]),
            ),
            ("my.key".to_owned(), map([("k-2", Value::Null)])),
            (String::new(), Value::Null),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            names(&[doc(data)]),
            ["a", "a.b", "a.b.c", "list", "`my.key`", "`my.key`.`k-2`"]
        );
    }

    #[test]
    fn field_names_merge_across_documents() {
        let one = doc([("a".to_owned(), Value::Null)].into_iter().collect());
        let two = doc(
            [("b".to_owned(), Value::Null), ("a".to_owned(), Value::Null)]
                .into_iter()
                .collect(),
        );
        assert_eq!(names(&[one, two]), ["a", "b"]);
    }

    fn holding<const N: usize>(entries: [(&str, Value); N]) -> Document {
        doc(entries
            .map(|(k, v)| (k.to_owned(), v))
            .into_iter()
            .collect())
    }

    #[test]
    fn types_presence_and_mixed_follow_the_sample() {
        let shape = CollectionShape::of(&[
            holding([
                ("age", Value::Int(1)),
                ("address", map([("city", "Oslo".into())])),
            ]),
            holding([("age", "x".into())]),
            holding([("age", Value::Null), ("name", "Ann".into())]),
            holding([]),
        ]);
        assert_eq!(shape.sampled, 4);
        let found: Vec<_> = shape
            .fields
            .iter()
            .map(|(path, field)| {
                let types: Vec<_> = field.types.iter().map(|(t, n)| (*t, *n)).collect();
                (path.to_firestore(), field.present(), types, field.mixed())
            })
            .collect();
        let field = |path: &str, present, types: &[(ValueType, usize)], mixed| {
            (path.to_owned(), present, types.to_vec(), mixed)
        };
        assert_eq!(
            found,
            [
                field("address", 1, &[(ValueType::Map, 1)], false),
                field("address.city", 1, &[(ValueType::String, 1)], false),
                field(
                    "age",
                    3,
                    &[
                        (ValueType::Null, 1),
                        (ValueType::Int, 1),
                        (ValueType::String, 1),
                    ],
                    true
                ),
                field("name", 1, &[(ValueType::String, 1)], false),
            ]
        );

        let mixed = |other: Value| {
            CollectionShape::of(&[holding([("n", Value::Int(1))]), holding([("n", other)])])
                .fields
                .values()
                .map(FieldShape::mixed)
                .collect::<Vec<_>>()
        };
        assert_eq!(mixed(Value::Null), [false]);
        assert_eq!(mixed(Value::Double(1.5)), [true]);

        let empty = CollectionShape::of(&[]);
        assert_eq!((empty.sampled, empty.fields.len()), (0, 0));
    }

    #[test]
    fn every_value_has_a_type_name() {
        let values = [
            Value::Null,
            Value::Bool(true),
            Value::Int(1),
            Value::Double(1.5),
            "a".into(),
            Value::Timestamp("2026-01-01T00:00:00Z".parse().unwrap()),
            Value::Bytes(vec![1]),
            Value::Ref("users/u1".parse().unwrap()),
            Value::ForeignRef("projects/p/databases/d/documents/users/u1".parse().unwrap()),
            Value::Geo(GeoPoint::new(1.0, 2.0).unwrap()),
            Value::Array(Vec::new()),
            Value::Map(Fields::new()),
        ];
        assert_eq!(
            values.map(|v| ValueType::of(&v).as_str()),
            [
                "null",
                "bool",
                "int",
                "double",
                "string",
                "timestamp",
                "bytes",
                "ref",
                "ref",
                "geo",
                "array",
                "map"
            ]
        );
    }

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn a_shape_counts_each_field_once_per_document(
            docs in prop::collection::vec(arb::document(), 0..6),
        ) {
            let shape = CollectionShape::of(&docs);
            prop_assert_eq!(shape.sampled, docs.len());
            let alone: Vec<BTreeSet<FieldPath>> = docs
                .iter()
                .map(|doc| field_names(std::slice::from_ref(doc)))
                .collect();
            let union: BTreeSet<&FieldPath> = alone.iter().flatten().collect();
            prop_assert_eq!(shape.fields.keys().collect::<BTreeSet<_>>(), union);
            for (path, field) in &shape.fields {
                let holders = alone.iter().filter(|names| names.contains(path)).count();
                prop_assert_eq!(field.present(), holders);
                prop_assert!((1..=shape.sampled).contains(&field.present()));
            }
        }
    }
}
