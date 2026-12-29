use std::collections::BTreeSet;

use itertools::Itertools as _;

use super::document::Document;
use super::field::FieldPath;
use super::value::{Fields, Value};

const MAX_FIELD_DEPTH: usize = 3;

#[must_use]
pub fn field_names(docs: &[Document]) -> BTreeSet<FieldPath> {
    docs.iter()
        .flat_map(|doc| nested_keys(&[], &doc.data))
        .filter_map(|segments| FieldPath::from_segments(segments).ok())
        .collect()
}

fn nested_keys(prefix: &[String], fields: &Fields) -> Vec<Vec<String>> {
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
            std::iter::once(path).chain(below)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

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
}
