use chrono::SubsecRound as _;
use itertools::Itertools as _;
use thiserror::Error;

use super::diff::same;
use super::document::Document;
use super::field::FieldPath;
use super::nonempty::NonEmptyVec;
use super::path::DocPath;
use super::value::{Fields, Timestamp, UpdateTime, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum FieldOp {
    Set(FieldPath, Value),
    ArrayUnion(FieldPath, Vec<Value>),
    ArrayRemove(FieldPath, Vec<Value>),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WriteError {
    #[error(
        "conflicting changes to `{first}` and `{second}`: each field can be changed once, and not together with a field inside it"
    )]
    Overlap { first: FieldPath, second: FieldPath },
}

impl FieldOp {
    #[must_use]
    pub fn path(&self) -> &FieldPath {
        match self {
            Self::Set(p, _) | Self::ArrayUnion(p, _) | Self::ArrayRemove(p, _) => p,
        }
    }
}

/// Firestore rejects a field changed twice (a set and an array change included) and a map changed
/// together with a field inside it (`a` with `a.b`).
pub fn check_field_ops(ops: &NonEmptyVec<FieldOp>) -> Result<(), WriteError> {
    let overlaps = |a: &FieldPath, b: &FieldPath| {
        a.segments().starts_with(b.segments()) || b.segments().starts_with(a.segments())
    };
    ops.iter()
        .map(FieldOp::path)
        .collect_vec()
        .into_iter()
        .array_combinations::<2>()
        .find(|[a, b]| overlaps(a, b))
        .map_or(Ok(()), |[a, b]| {
            Err(WriteError::Overlap {
                first: a.clone(),
                second: b.clone(),
            })
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    None,
    UnchangedSince(UpdateTime),
}

impl Guard {
    #[must_use]
    pub fn unchanged_since(&self) -> Option<&UpdateTime> {
        match self {
            Self::None => None,
            Self::UnchangedSince(t) => Some(t),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetMode {
    Create,
    Overwrite(Guard),
    Merge(Guard),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetDoc {
    pub path: DocPath,
    pub data: Fields,
    pub mode: SetMode,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateDoc {
    pub path: DocPath,
    pub ops: NonEmptyVec<FieldOp>,
    pub guard: Guard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteDoc {
    pub path: DocPath,
    pub guard: Guard,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    Set(SetDoc),
    Update(UpdateDoc),
    Delete(DeleteDoc),
}

/// Why Firestore refuses a write, given the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Missing,
    Exists,
    Changed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// `None`: the document is deleted.
    pub after: Option<Fields>,
    /// The same change, which fails if the document is no longer the one planned against.
    pub guarded: Write,
}

impl Write {
    /// What Firestore does with this write, by the rules on `Firestore::write`.
    pub fn plan(&self, current: Option<&Document>) -> Result<Plan, Refusal> {
        match current {
            Some(doc) => self.plan_on(doc),
            None => self.plan_on_nothing(),
        }
    }

    fn plan_on(&self, doc: &Document) -> Result<Plan, Refusal> {
        if self.guard().is_some_and(|t| *t != doc.update_time) {
            return Err(Refusal::Changed);
        }
        let since = Guard::UnchangedSince(doc.update_time);
        let (after, guarded) = match self {
            Self::Set(w) => {
                let (after, mode) = match w.mode {
                    SetMode::Create => return Err(Refusal::Exists),
                    SetMode::Overwrite(_) => (stored_fields(&w.data), SetMode::Overwrite(since)),
                    SetMode::Merge(_) => (
                        merged(doc.data.clone(), &stored_fields(&w.data)),
                        SetMode::Merge(since),
                    ),
                };
                (Some(after), Self::Set(SetDoc { mode, ..w.clone() }))
            }
            Self::Update(w) => (
                Some(w.ops.iter().fold(doc.data.clone(), applied)),
                Self::Update(UpdateDoc {
                    guard: since,
                    ..w.clone()
                }),
            ),
            Self::Delete(w) => (
                None,
                Self::Delete(DeleteDoc {
                    guard: since,
                    ..w.clone()
                }),
            ),
        };
        Ok(Plan { after, guarded })
    }

    // There is no update time to guard on, so the guarded form of a set is a create.
    fn plan_on_nothing(&self) -> Result<Plan, Refusal> {
        if self.guard().is_some() {
            return Err(Refusal::Changed);
        }
        match self {
            Self::Set(w) => Ok(Plan {
                after: Some(stored_fields(&w.data)),
                guarded: Self::Set(SetDoc {
                    mode: SetMode::Create,
                    ..w.clone()
                }),
            }),
            Self::Update(_) | Self::Delete(_) => Err(Refusal::Missing),
        }
    }

    #[must_use]
    pub fn path(&self) -> &DocPath {
        match self {
            Self::Set(w) => &w.path,
            Self::Update(w) => &w.path,
            Self::Delete(w) => &w.path,
        }
    }

    #[must_use]
    pub fn guard(&self) -> Option<&UpdateTime> {
        match self {
            Self::Set(SetDoc { mode, .. }) => match mode {
                SetMode::Create => None,
                SetMode::Overwrite(g) | SetMode::Merge(g) => g.unchanged_since(),
            },
            Self::Update(w) => w.guard.unchanged_since(),
            Self::Delete(w) => w.guard.unchanged_since(),
        }
    }
}

fn map_of(v: Option<Value>) -> Fields {
    if let Some(Value::Map(m)) = v {
        m
    } else {
        Fields::new()
    }
}

fn items_of(v: Option<Value>) -> Vec<Value> {
    if let Some(Value::Array(items)) = v {
        items
    } else {
        Vec::new()
    }
}

// The leaves of the adapter's merge mask: a non-empty map merges field by field, anything else
// replaces.
fn merged(mut current: Fields, data: &Fields) -> Fields {
    for (key, value) in data {
        let value = if let Value::Map(m) = value
            && !m.is_empty()
        {
            Value::Map(merged(map_of(current.remove(key)), m))
        } else {
            value.clone()
        };
        current.insert(key.clone(), value);
    }
    current
}

fn applied(fields: Fields, op: &FieldOp) -> Fields {
    changed_at(fields, op.path().segments(), |old| match op {
        FieldOp::Set(_, v) => stored(v),
        FieldOp::ArrayUnion(_, add) => {
            Value::Array(add.iter().map(stored).fold(items_of(old), |mut items, v| {
                if !items.iter().any(|item| same_in_array(item, &v)) {
                    items.push(v);
                }
                items
            }))
        }
        FieldOp::ArrayRemove(_, gone) => {
            let gone: Vec<Value> = gone.iter().map(stored).collect();
            Value::Array(
                items_of(old)
                    .into_iter()
                    .filter(|item| !gone.iter().any(|v| same_in_array(item, v)))
                    .collect(),
            )
        }
    })
}

// Firestore stores a written timestamp to the microsecond, rounded down.
fn stored(v: &Value) -> Value {
    match v {
        Value::Timestamp(t) => Value::Timestamp(Timestamp::new(t.as_datetime().trunc_subsecs(6))),
        Value::Array(items) => Value::Array(items.iter().map(stored).collect()),
        Value::Map(m) => Value::Map(stored_fields(m)),
        Value::Null
        | Value::Bool(_)
        | Value::Int(_)
        | Value::Double(_)
        | Value::String(_)
        | Value::Bytes(_)
        | Value::Ref(_)
        | Value::ForeignRef(_)
        | Value::Geo(_) => v.clone(),
    }
}

fn stored_fields(fields: &Fields) -> Fields {
    fields.iter().map(|(k, v)| (k.clone(), stored(v))).collect()
}

// Creates the maps on the way and replaces what is not one.
fn changed_at(
    mut fields: Fields,
    path: &[String],
    change: impl FnOnce(Option<Value>) -> Value,
) -> Fields {
    if let Some((key, rest)) = path.split_first() {
        let old = fields.remove(key);
        let new = if rest.is_empty() {
            change(old)
        } else {
            Value::Map(changed_at(map_of(old), rest, change))
        };
        fields.insert(key.clone(), new);
    }
    fields
}

// Firestore's equality for array-union and array-remove (`append_missing_elements`).
fn same_in_array(a: &Value, b: &Value) -> bool {
    match (a, b) {
        // The decimal text of a whole double is exact, which a cast is not.
        (Value::Int(i), Value::Double(d)) | (Value::Double(d), Value::Int(i)) => {
            d.fract() == 0.0 && format!("{d:.0}").parse() == Ok(*i)
        }
        #[expect(
            clippy::float_cmp,
            reason = "Firestore compares array elements exactly"
        )]
        (Value::Double(x), Value::Double(y)) => x == y || (x.is_nan() && y.is_nan()),
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| same_in_array(x, y))
        }
        (Value::Map(xs), Value::Map(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|((ka, x), (kb, y))| ka == kb && same_in_array(x, y))
        }
        (
            Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Double(_)
            | Value::String(_)
            | Value::Timestamp(_)
            | Value::Bytes(_)
            | Value::Ref(_)
            | Value::ForeignRef(_)
            | Value::Geo(_)
            | Value::Array(_)
            | Value::Map(_),
            _,
        ) => same(a, b),
    }
}

#[cfg(test)]
mod tests {
    use proptest::option;
    use proptest::prelude::*;

    use super::*;
    use crate::domain::arb;

    fn value(token: &str) -> Value {
        crate::parse::parse_token(token).unwrap()
    }

    fn fields(pairs: &[(&str, Value)]) -> Fields {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(fields(pairs))
    }

    fn time(s: &str) -> UpdateTime {
        s.parse().unwrap()
    }

    fn stored(data: Fields) -> Document {
        Document {
            path: "users/u1".parse().unwrap(),
            update_time: time("2026-01-01T00:00:00Z"),
            data,
        }
    }

    fn set_doc(data: Fields, mode: SetMode) -> Write {
        Write::Set(SetDoc {
            path: "users/u1".parse().unwrap(),
            data,
            mode,
        })
    }

    fn update_doc(written: &[&str], guard: Guard) -> Write {
        Write::Update(UpdateDoc {
            path: "users/u1".parse().unwrap(),
            ops: ops(written.iter().map(|op| op.parse().unwrap()).collect()),
            guard,
        })
    }

    fn delete_doc(guard: Guard) -> Write {
        Write::Delete(DeleteDoc {
            path: "users/u1".parse().unwrap(),
            guard,
        })
    }

    fn after(w: &Write, current: Option<&Document>) -> Option<Fields> {
        w.plan(current).unwrap().after
    }

    fn one() -> Fields {
        fields(&[("a", Value::Int(1))])
    }

    fn refusals(doc: &Document) {
        let same_time = Guard::UnchangedSince(doc.update_time);
        let other = Guard::UnchangedSince(time("2025-12-31T00:00:00Z"));
        for (w, current, refusal) in [
            (set_doc(one(), SetMode::Create), Some(doc), Refusal::Exists),
            (update_doc(&["n=2"], Guard::None), None, Refusal::Missing),
            (delete_doc(Guard::None), None, Refusal::Missing),
            (
                set_doc(one(), SetMode::Overwrite(other)),
                Some(doc),
                Refusal::Changed,
            ),
            (
                set_doc(one(), SetMode::Merge(other)),
                Some(doc),
                Refusal::Changed,
            ),
            (update_doc(&["n=2"], other), Some(doc), Refusal::Changed),
            (delete_doc(other), Some(doc), Refusal::Changed),
            (delete_doc(same_time), None, Refusal::Changed),
            (
                set_doc(one(), SetMode::Merge(same_time)),
                None,
                Refusal::Changed,
            ),
        ] {
            assert_eq!(w.plan(current).err(), Some(refusal), "{w:?}");
        }
    }

    fn sets_and_deletes(doc: &Document) {
        let same_time = Guard::UnchangedSince(doc.update_time);
        for mode in [SetMode::Create, SetMode::Overwrite(Guard::None)] {
            assert_eq!(after(&set_doc(one(), mode), None), Some(one()));
        }
        assert_eq!(
            after(&set_doc(one(), SetMode::Overwrite(same_time)), Some(doc)),
            Some(one())
        );
        let merge = |patch: &[(&str, Value)], current: &Document| {
            let w = set_doc(fields(patch), SetMode::Merge(Guard::None));
            after(&w, Some(current))
        };
        assert_eq!(
            merge(&[("m", map(&[("y", Value::Int(2))])), ("k", map(&[]))], doc),
            Some(fields(&[
                ("n", Value::Int(1)),
                ("tags", value("[a]")),
                ("m", map(&[("x", Value::Int(1)), ("y", Value::Int(2))])),
                ("k", map(&[])),
            ]))
        );
        assert_eq!(
            merge(&[("m", "s".into())], doc).unwrap().get("m"),
            Some(&"s".into())
        );
        let over_text = stored(fields(&[("a", "s".into())]));
        let nested = [("a", map(&[("x", Value::Int(1))]))];
        assert_eq!(merge(&nested, &over_text), Some(fields(&nested)));
        assert_eq!(after(&delete_doc(Guard::None), Some(doc)), None);
    }

    fn field_ops_applied(doc: &Document) {
        let updated = |op: &str, current: &Document| {
            after(&update_doc(&[op], Guard::None), Some(current)).unwrap()
        };
        let ints = stored(fields(&[("tags", value("[1]"))]));
        let zero = stored(fields(&[("tags", value("[0.0]"))]));
        for (op, current, field, expected) in [
            ("tags+=[a, b, b]", doc, "tags", value("[a, b]")),
            ("tags-=a", doc, "tags", value("[]")),
            ("n+=1", doc, "n", value("[1]")),
            ("n-=1", doc, "n", value("[]")),
            ("tags+=1.0", &ints, "tags", value("[1]")),
            ("tags-=1.0", &ints, "tags", value("[]")),
            ("tags+=-0.0", &zero, "tags", value("[0.0]")),
            ("m.x=2", doc, "m", map(&[("x", Value::Int(2))])),
            ("n.y=1", doc, "n", map(&[("y", Value::Int(1))])),
            (
                "new.deep.z=1",
                doc,
                "new",
                map(&[("deep", map(&[("z", Value::Int(1))]))]),
            ),
        ] {
            assert_eq!(updated(op, current).get(field), Some(&expected), "{op}");
        }
        assert_eq!(updated("n=2", doc).get("tags"), doc.data.get("tags"));

        let not_a_number = vec![Value::Double(f64::NAN)];
        let nan = stored(fields(&[("tags", Value::Array(not_a_number.clone()))]));
        let union_of_nan = Write::Update(UpdateDoc {
            path: "users/u1".parse().unwrap(),
            ops: ops(vec![FieldOp::ArrayUnion(
                "tags".parse().unwrap(),
                not_a_number,
            )]),
            guard: Guard::None,
        });
        assert!(matches!(
            after(&union_of_nan, Some(&nan)).unwrap().get("tags"),
            Some(Value::Array(items)) if items.len() == 1
        ));
    }

    fn guarded_writes(doc: &Document) {
        let same_time = Guard::UnchangedSince(doc.update_time);
        let guarded = |w: &Write, current: Option<&Document>| w.plan(current).unwrap().guarded;
        for (written, expected) in [
            (
                set_doc(one(), SetMode::Overwrite(Guard::None)),
                set_doc(one(), SetMode::Overwrite(same_time)),
            ),
            (
                set_doc(one(), SetMode::Merge(Guard::None)),
                set_doc(one(), SetMode::Merge(same_time)),
            ),
            (
                update_doc(&["n=2"], Guard::None),
                update_doc(&["n=2"], same_time),
            ),
            (delete_doc(Guard::None), delete_doc(same_time)),
        ] {
            assert_eq!(guarded(&written, Some(doc)), expected);
        }
        let deep = fields(&[("a", map(&[("b", Value::Int(1))]))]);
        for (data, mode) in [
            (one(), SetMode::Overwrite(Guard::None)),
            (deep, SetMode::Merge(Guard::None)),
        ] {
            assert_eq!(
                guarded(&set_doc(data.clone(), mode), None),
                set_doc(data, SetMode::Create)
            );
        }
    }

    #[test]
    fn plan_predicts_what_firestore_does_to_the_document() {
        let doc = stored(fields(&[
            ("n", Value::Int(1)),
            ("tags", value("[a]")),
            ("m", map(&[("x", Value::Int(1))])),
        ]));
        refusals(&doc);
        sets_and_deletes(&doc);
        field_ops_applied(&doc);
        guarded_writes(&doc);
    }

    fn same_after(a: Option<&Fields>, b: Option<&Fields>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => arb::same_fields(a, b),
            (a, b) => a.is_none() && b.is_none(),
        }
    }

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn a_guarded_write_makes_the_same_change_or_is_refused(
            w in arb::write(),
            current in option::of(arb::document()),
            other_time in arb::update_time(),
            other in arb::document(),
        ) {
            let at_path = |d: Document| Document { path: w.path().clone(), ..d };
            let current = current.map(at_path);
            let Ok(planned) = w.plan(current.as_ref()) else {
                return Ok(());
            };
            let again = planned.guarded.plan(current.as_ref());
            prop_assert!(again.is_ok(), "{:?}", again);
            if let Ok(again) = again {
                prop_assert!(same_after(again.after.as_ref(), planned.after.as_ref()));
                prop_assert!(
                    arb::same_write(&again.guarded, &planned.guarded),
                    "{:?} then {:?}",
                    planned.guarded,
                    again.guarded
                );
            }
            let refused = |current: Option<&Document>| planned.guarded.plan(current).err();
            if let Some(doc) = current {
                prop_assume!(doc.update_time != other_time);
                let changed = Document { update_time: other_time, ..doc };
                prop_assert_eq!(refused(Some(&changed)), Some(Refusal::Changed));
                prop_assert_eq!(refused(None), Some(Refusal::Changed));
            } else {
                let created = at_path(other);
                prop_assert_eq!(refused(Some(&created)), Some(Refusal::Exists));
            }
        }
    }

    #[test]
    fn write_path_is_the_target_document() {
        let path: DocPath = "users/u1".parse().unwrap();
        let delete = Write::Delete(DeleteDoc {
            path: path.clone(),
            guard: Guard::None,
        });
        let set = Write::Set(SetDoc {
            path: path.clone(),
            data: Fields::new(),
            mode: SetMode::Create,
        });
        assert_eq!((delete.path(), set.path()), (&path, &path));
    }

    #[test]
    fn guard_is_the_unchanged_since_time_of_any_write_kind() {
        let path: DocPath = "users/u1".parse().unwrap();
        let t: UpdateTime = "2026-01-05T10:00:00.5Z".parse().unwrap();
        let g = Guard::UnchangedSince(t);
        let set = |mode| {
            Write::Set(SetDoc {
                path: path.clone(),
                data: Fields::new(),
                mode,
            })
        };
        let writes = [
            set(SetMode::Overwrite(g)),
            set(SetMode::Merge(g)),
            Write::Delete(DeleteDoc {
                path: path.clone(),
                guard: g,
            }),
            Write::Update(UpdateDoc {
                path: path.clone(),
                ops: NonEmptyVec::try_from(vec![FieldOp::Set("a".parse().unwrap(), Value::Null)])
                    .unwrap(),
                guard: g,
            }),
        ];
        assert!(writes.iter().all(|w| w.guard() == Some(&t)));
        let unguarded = [
            set(SetMode::Create),
            set(SetMode::Overwrite(Guard::None)),
            Write::Delete(DeleteDoc {
                path,
                guard: Guard::None,
            }),
        ];
        assert!(unguarded.iter().all(|w| w.guard().is_none()));
    }

    fn ops(ops: Vec<FieldOp>) -> NonEmptyVec<FieldOp> {
        NonEmptyVec::try_from(ops).unwrap()
    }

    #[test]
    fn field_ops_that_overlap_are_rejected() {
        let path = |s: &str| s.parse::<FieldPath>().unwrap();
        let set = |p: &str| FieldOp::Set(path(p), Value::Int(1));
        let union = |p: &str| FieldOp::ArrayUnion(path(p), vec![Value::Int(1)]);
        let remove = |p: &str| FieldOp::ArrayRemove(path(p), vec![Value::Int(1)]);
        for conflict in [
            vec![set("a"), set("a.b")],
            vec![set("a.b"), set("a")],
            vec![set("a"), set("a")],
            vec![set("tags"), union("tags")],
            vec![union("tags"), remove("tags")],
        ] {
            assert!(
                matches!(
                    check_field_ops(&ops(conflict.clone())),
                    Err(WriteError::Overlap { .. })
                ),
                "{conflict:?}"
            );
        }
        let err = check_field_ops(&ops(vec![set("x"), set("a"), set("a.b")])).unwrap_err();
        assert_eq!(
            err,
            WriteError::Overlap {
                first: path("a"),
                second: path("a.b")
            }
        );
        assert!(err.to_string().contains("`a` and `a.b`"));
    }

    #[test]
    fn siblings_and_lookalikes_do_not_overlap() {
        let set = |p: &str| FieldOp::Set(p.parse().unwrap(), Value::Int(1));
        let fine = ops(vec![
            set("a.b"),
            set("a.c"),
            set("ab"),
            set("`a.b`"),
            set("a2"),
        ]);
        assert_eq!(check_field_ops(&fine), Ok(()));
    }
}
