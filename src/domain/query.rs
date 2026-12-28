use std::collections::BTreeSet;
use std::num::NonZeroU32;

use itertools::Itertools as _;

use super::document::Document;
use super::field::FieldPath;
use super::ids::CollectionId;
use super::nonempty::NonEmptyVec;
use super::path::{CollectionPath, DocPath};
use super::value::{Fields, Value};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    NotIn,
    ArrayContains,
    ArrayContainsAny,
}

impl Op {
    pub const ALL: [Self; 10] = [
        Self::Eq,
        Self::Ne,
        Self::Lt,
        Self::Le,
        Self::Gt,
        Self::Ge,
        Self::In,
        Self::NotIn,
        Self::ArrayContains,
        Self::ArrayContainsAny,
    ];

    #[must_use]
    pub fn from_symbol(symbol: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.symbol() == symbol)
    }

    #[must_use]
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::In => "in",
            Self::NotIn => "not-in",
            Self::ArrayContains => "array-contains",
            Self::ArrayContainsAny => "array-contains-any",
        }
    }

    #[must_use]
    pub fn takes_list(self) -> bool {
        matches!(self, Self::In | Self::NotIn | Self::ArrayContainsAny)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    field: FieldPath,
    op: Op,
    value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FilterError {
    #[error("`{}` needs a list value like [a, b]", .0.symbol())]
    NeedsList(Op),
    #[error("`{}` needs a non-empty list", .0.symbol())]
    EmptyList(Op),
    #[error("`{}` does not take a list (quote it to match a string)", .0.symbol())]
    UnexpectedList(Op),
}

impl Filter {
    pub fn new(field: FieldPath, op: Op, value: Value) -> Result<Self, FilterError> {
        match (&value, op.takes_list()) {
            (Value::Array(items), true) if items.is_empty() => Err(FilterError::EmptyList(op)),
            (Value::Array(_), false) => Err(FilterError::UnexpectedList(op)),
            (Value::Array(_), true) | (_, false) => Ok(Self { field, op, value }),
            (_, true) => Err(FilterError::NeedsList(op)),
        }
    }

    #[must_use]
    pub fn field(&self) -> &FieldPath {
        &self.field
    }

    #[must_use]
    pub fn op(&self) -> Op {
        self.op
    }

    #[must_use]
    pub fn value(&self) -> &Value {
        &self.value
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderBy {
    pub field: FieldPath,
    pub direction: Direction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Collection(CollectionPath),
    Group {
        parent: Option<DocPath>,
        id: CollectionId,
    },
}

impl Scope {
    /// Is `doc` one the query reads? A group reads every depth below its parent, as Firestore's
    /// `all_descendants` does.
    #[must_use]
    pub fn contains(&self, doc: &DocPath) -> bool {
        match self {
            Self::Collection(c) => doc.collection() == c,
            Self::Group { parent, id } => {
                let collection = doc.collection();
                collection.id() == id
                    && parent.as_ref().is_none_or(|parent| {
                        std::iter::successors(collection.parent(), |d| d.collection().parent())
                            .any(|ancestor| ancestor == parent)
                    })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit(NonZeroU32);

impl From<NonZeroU32> for Limit {
    fn from(n: NonZeroU32) -> Self {
        Self(n)
    }
}

impl Limit {
    /// The page of a scan: a few MB of typical documents, well inside the default call deadline.
    pub const PAGE: Self = Self(NonZeroU32::new(300).unwrap());

    #[must_use]
    pub fn get(self) -> u32 {
        self.0.get()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub scope: Scope,
    pub filters: Vec<Filter>,
    pub order: Vec<OrderBy>,
    pub limit: Option<Limit>,
    pub offset: u32,
    pub select: Option<Vec<FieldPath>>,
}

/// Firestore's field path for the document name.
#[must_use]
pub fn is_document_name(f: &FieldPath) -> bool {
    f.segments() == ["__name__"]
}

fn is_inequality(op: Op) -> bool {
    match op {
        Op::Lt | Op::Le | Op::Gt | Op::Ge | Op::Ne | Op::NotIn => true,
        Op::Eq | Op::In | Op::ArrayContains | Op::ArrayContainsAny => false,
    }
}

impl Query {
    /// The direction of every order Firestore adds by itself: that of the last explicit one.
    #[must_use]
    pub fn implicit_direction(&self) -> Direction {
        self.order.last().map_or(Direction::Asc, |o| o.direction)
    }

    /// Firestore's implicit order made explicit, as the official SDKs normalise it. The document
    /// name, which ends it, is left to the adapter.
    #[must_use]
    pub fn scan_order(&self) -> Vec<OrderBy> {
        let direction = self.implicit_direction();
        let implicit = self
            .filters
            .iter()
            .filter(|f| is_inequality(f.op()))
            .map(Filter::field)
            .filter(|&field| {
                !is_document_name(field) && self.order.iter().all(|o| o.field != *field)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|field| OrderBy {
                field: field.clone(),
                direction,
            });
        self.order.iter().cloned().chain(implicit).collect()
    }

    /// The projection a scan sends: it also fetches the fields the cursor is read from. Firestore
    /// refuses overlapping paths, so only the shortest of a nest stays.
    #[must_use]
    pub fn scan_select(&self) -> Option<Vec<FieldPath>> {
        let selected = self.select.as_ref()?;
        let order = self.scan_order();
        let all: Vec<&FieldPath> = selected
            .iter()
            .chain(
                order
                    .iter()
                    .map(|o| &o.field)
                    .filter(|field| !is_document_name(field)),
            )
            .collect();
        Some(
            all.iter()
                .copied()
                .filter(|path| {
                    !all.iter().any(|other| {
                        other.segments().len() < path.segments().len()
                            && path.segments().starts_with(other.segments())
                    })
                })
                .unique()
                .cloned()
                .collect(),
        )
    }
}

fn value_at<'a>(fields: &'a Fields, path: &FieldPath) -> Option<&'a Value> {
    let (first, rest) = path.segments().split_first()?;
    rest.iter().try_fold(fields.get(first)?, |value, key| {
        if let Value::Map(m) = value {
            m.get(key)
        } else {
            None
        }
    })
}

fn insert_at(fields: &mut Fields, segments: &[String], value: &Value) {
    match segments {
        [] => {}
        [last] => {
            fields.insert(last.clone(), value.clone());
        }
        [head, rest @ ..] => {
            let child = fields
                .entry(head.clone())
                .or_insert_with(|| Value::Map(Fields::new()));
            if let Value::Map(m) = child {
                insert_at(m, rest, value);
            }
        }
    }
}

/// The client-side copy of a Firestore projection.
#[must_use]
pub fn project(fields: &Fields, paths: &[FieldPath]) -> Fields {
    paths.iter().fold(Fields::new(), |mut kept, path| {
        if let Some(value) = value_at(fields, path) {
            insert_at(&mut kept, path.segments(), value);
        }
        kept
    })
}

/// Where a page starts: the order values and doc path of the last document read.
#[derive(Debug, Clone, PartialEq)]
pub struct Cursor {
    values: Vec<Value>,
    last: DocPath,
}

impl Cursor {
    /// `None` when the document lacks one of the order fields.
    #[must_use]
    pub fn after(doc: &Document, order: &[OrderBy]) -> Option<Self> {
        order
            .iter()
            .map(|o| {
                if is_document_name(&o.field) {
                    Some(Value::Ref(doc.path.clone()))
                } else {
                    value_at(&doc.data, &o.field).cloned()
                }
            })
            .collect::<Option<_>>()
            .map(|values| Self {
                values,
                last: doc.path.clone(),
            })
    }

    #[must_use]
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    #[must_use]
    pub fn last(&self) -> &DocPath {
        &self.last
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Aggregation {
    Count,
    Sum(FieldPath),
    Avg(FieldPath),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggregateQuery {
    pub query: Query,
    pub aggregations: NonEmptyVec<Aggregation>,
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::*;
    use crate::domain::arb;

    fn field() -> FieldPath {
        "a".parse().unwrap()
    }

    #[test]
    fn operators_are_spelled_as_users_type_them() {
        let spelled = [
            ("==", Op::Eq),
            ("!=", Op::Ne),
            ("<", Op::Lt),
            ("<=", Op::Le),
            (">", Op::Gt),
            (">=", Op::Ge),
            ("in", Op::In),
            ("not-in", Op::NotIn),
            ("array-contains", Op::ArrayContains),
            ("array-contains-any", Op::ArrayContainsAny),
        ];
        assert_eq!(spelled.len(), Op::ALL.len());
        for (symbol, op) in spelled {
            assert_eq!(Op::from_symbol(symbol), Some(op), "{symbol}");
            assert_eq!(op.symbol(), symbol);
        }
    }

    #[test]
    fn filter_new_enforces_list_rules() {
        let list = |n: usize| Value::Array(vec![Value::Null; n]);
        assert_eq!(
            Filter::new(field(), Op::In, Value::Int(1)),
            Err(FilterError::NeedsList(Op::In))
        );
        assert_eq!(
            Filter::new(field(), Op::NotIn, list(0)),
            Err(FilterError::EmptyList(Op::NotIn))
        );
        assert_eq!(
            Filter::new(field(), Op::Eq, list(1)),
            Err(FilterError::UnexpectedList(Op::Eq))
        );
        assert!(Filter::new(field(), Op::ArrayContainsAny, list(2)).is_ok());
        assert!(Filter::new(field(), Op::Lt, Value::Int(1)).is_ok());
    }

    fn paths(fields: &[&str]) -> Vec<FieldPath> {
        fields.iter().map(|f| f.parse().unwrap()).collect()
    }

    fn orders(terms: &[&str]) -> Vec<OrderBy> {
        terms.iter().map(|o| o.parse().unwrap()).collect()
    }

    fn scanned(filters: &[&str], order: &[&str], select: Option<&[&str]>) -> Query {
        Query {
            scope: Scope::Collection("users".parse().unwrap()),
            filters: filters.iter().map(|f| f.parse().unwrap()).collect(),
            order: orders(order),
            limit: None,
            offset: 0,
            select: select.map(paths),
        }
    }

    #[test]
    fn scan_query_makes_the_implicit_order_explicit_and_widens_the_projection() {
        type Case = (
            &'static [&'static str],
            &'static [&'static str],
            &'static [&'static str],
        );
        let ordered: [Case; 6] = [
            (&["age >= 18"], &[], &["age"]),
            (
                &["age > 1", "b != 2"],
                &["name:desc"],
                &["name:desc", "age:desc", "b:desc"],
            ),
            (&["age < 9"], &["age"], &["age"]),
            (&["a == 1"], &[], &[]),
            (&["a not-in [1]"], &[], &["a"]),
            (&["__name__ > ref:users/u1"], &[], &[]),
        ];
        for (filters, order, expected) in ordered {
            assert_eq!(
                scanned(filters, order, None).scan_order(),
                orders(expected),
                "{filters:?} {order:?}"
            );
        }
        let projected: [Case; 4] = [
            (&["tag"], &["n"], &["tag", "n"]),
            (&["a"], &["a.b"], &["a"]),
            (&["a.b"], &["a"], &["a"]),
            (&["a"], &["__name__"], &["a"]),
        ];
        for (select, order, expected) in projected {
            assert_eq!(
                scanned(&[], order, Some(select)).scan_select(),
                Some(paths(expected)),
                "{select:?} {order:?}"
            );
        }
        assert_eq!(scanned(&[], &["n"], None).scan_select(), None);
    }

    // One segment, so a key with dots or backticks stays one field.
    fn key_path(key: &str) -> FieldPath {
        FieldPath::from_segments([key.to_owned()]).unwrap()
    }

    fn ascending(paths: impl IntoIterator<Item = FieldPath>) -> Vec<OrderBy> {
        paths
            .into_iter()
            .map(|field| OrderBy {
                field,
                direction: Direction::Asc,
            })
            .collect()
    }

    fn document_and_order() -> impl Strategy<Value = (Document, Vec<FieldPath>)> {
        arb::document()
            .prop_filter("a field with a name", |d| {
                d.data.keys().any(|k| !k.is_empty())
            })
            .prop_flat_map(|d| {
                let paths: Vec<FieldPath> = d
                    .data
                    .keys()
                    .filter(|k| !k.is_empty())
                    .map(|k| key_path(k))
                    .chain([key_path("__name__")])
                    .collect();
                (Just(d), vec(select(paths), 1..=3))
            })
    }

    fn field_paths(fields: &Fields) -> Vec<Vec<String>> {
        fields
            .iter()
            .filter(|(key, _)| !key.is_empty())
            .flat_map(|(key, value)| {
                let below = if let Value::Map(m) = value {
                    field_paths(m)
                } else {
                    Vec::new()
                };
                std::iter::once(vec![key.clone()]).chain(
                    below
                        .into_iter()
                        .map(|rest| [vec![key.clone()], rest].concat()),
                )
            })
            .collect()
    }

    fn fields_and_selections() -> impl Strategy<Value = (Fields, Vec<FieldPath>, Vec<FieldPath>)> {
        (arb::fields(), vec(arb::field_path(), 1..=2)).prop_flat_map(|(f, others)| {
            let pool: Vec<FieldPath> = field_paths(&f)
                .into_iter()
                .map(|segments| FieldPath::from_segments(segments).unwrap())
                .chain(others)
                .collect();
            (
                Just(f),
                vec(select(pool.clone()), 0..=3),
                vec(select(pool), 0..=3),
            )
        })
    }

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn projecting_again_keeps_only_the_selected_fields(
            (f, s, extra) in fields_and_selections(),
        ) {
            let projected = project(&f, &s);
            let wider = project(&f, &[s.clone(), extra].concat());
            prop_assert!(arb::same_fields(&project(&wider, &s), &projected));
            for key in projected.keys() {
                prop_assert!(s.iter().any(|p| p.segments()[0] == *key), "{key:?} {s:?}");
            }
            for path in &s {
                let kept = value_at(&projected, path);
                let stored = value_at(&f, path);
                prop_assert_eq!(kept.is_some(), stored.is_some(), "{}", path);
                if let (Some(kept), Some(stored)) = (kept, stored) {
                    prop_assert!(arb::same(kept, stored), "{path}");
                }
            }

            let map = |entries: &[(&str, Value)]| {
                entries
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect::<Fields>()
            };
            let inner = map(&[("b", Value::Int(1)), ("c", Value::Int(2))]);
            let example = map(&[("a", Value::Map(inner)), ("n", Value::Int(3))]);
            let a_b = paths(&["a.b"]);
            let again = project(&project(&example, &paths(&["a.b", "n"])), &a_b);
            prop_assert_eq!(&again, &map(&[("a", Value::Map(map(&[("b", Value::Int(1))])))]));
            prop_assert_eq!(project(&example, &a_b), again);
        }

        #[test]
        fn cursor_holds_the_order_values_of_the_last_document(
            (d, paths) in document_and_order(),
        ) {
            let cursor = Cursor::after(&d, &ascending(paths.clone()));
            prop_assert!(cursor.is_some());
            let cursor = cursor.unwrap();
            prop_assert_eq!(cursor.last(), &d.path);
            prop_assert_eq!(cursor.values().len(), paths.len());
            for (path, value) in paths.iter().zip(cursor.values()) {
                let stored = if is_document_name(path) {
                    Value::Ref(d.path.clone())
                } else {
                    d.data[&path.segments()[0]].clone()
                };
                prop_assert!(arb::same(value, &stored), "{path}: {value:?} {stored:?}");
            }
            let absent = key_path(&format!("{}x", d.data.keys().join("")));
            let more = ascending(paths.into_iter().chain([absent]));
            prop_assert_eq!(Cursor::after(&d, &more), None);

            let nested = Document {
                path: "items/i1".parse().unwrap(),
                data: Fields::from([
                    ("n".to_owned(), Value::Int(7)),
                    (
                        "a".to_owned(),
                        Value::Map(Fields::from([("b".to_owned(), Value::Int(1))])),
                    ),
                ]),
                ..d
            };
            let after = |order: &[&str]| {
                Cursor::after(&nested, &orders(order)).map(|c| c.values().to_vec())
            };
            prop_assert_eq!(
                after(&["n", "a.b", "__name__"]),
                Some(vec![
                    Value::Int(7),
                    Value::Int(1),
                    Value::Ref(nested.path.clone()),
                ])
            );
            prop_assert_eq!(after(&["n.b"]), None);
        }

        #[test]
        fn a_scope_contains_exactly_the_documents_it_reads(d in arb::doc_path()) {
            let collection = |c: &str| Scope::Collection(c.parse().unwrap());
            let group = |parent: Option<&str>, id: &str| Scope::Group {
                parent: parent.map(|p| p.parse().unwrap()),
                id: id.parse().unwrap(),
            };
            let examples = [
                (collection("users"), "users/u1", true),
                (collection("users"), "users/u1/orders/o1", false),
                (collection("users"), "orders/o1", false),
                (collection("users/u1/orders"), "users/u1/orders/o1", true),
                (collection("users/u1/orders"), "users/u2/orders/o1", false),
                (group(None, "orders"), "orders/o1", true),
                (group(None, "orders"), "shops/s1/orders/o1", true),
                (group(None, "orders"), "users/u1", false),
                (group(Some("shops/s1"), "orders"), "shops/s1/orders/o1", true),
                (group(Some("shops/s1"), "orders"), "shops/s1/x/y/orders/o2", true),
                (group(Some("shops/s1"), "orders"), "shops/s2/orders/o1", false),
                (group(Some("shops/s1"), "orders"), "orders/o1", false),
                (group(Some("users/u1"), "users"), "users/u1/users/u2", true),
                (group(Some("users/u1"), "users"), "users/u1", false),
            ];
            for (scope, doc, read) in examples {
                prop_assert_eq!(scope.contains(&doc.parse().unwrap()), read, "{:?} {}", scope, doc);
            }

            let own = d.collection().id().clone();
            let below = |parent: Option<&DocPath>| Scope::Group {
                parent: parent.cloned(),
                id: own.clone(),
            };
            prop_assert!(Scope::Collection(d.collection().clone()).contains(&d), "{d}");
            prop_assert!(below(None).contains(&d), "{d}");
            let ancestors = std::iter::successors(d.collection().parent(), |a| a.collection().parent());
            for ancestor in ancestors {
                prop_assert!(below(Some(ancestor)).contains(&d), "{ancestor} {d}");
            }
            prop_assert!(!below(Some(&d)).contains(&d), "{d}");
        }
    }
}
