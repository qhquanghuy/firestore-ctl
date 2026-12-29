//! Pure; anything this program cannot represent is an error, never a guess. The exception is
//! [`index`]: listing indexes skips those the domain cannot express.

use std::collections::HashMap;

use gcloud_sdk::google::firestore::admin::v1 as admin;
use gcloud_sdk::google::firestore::admin::v1::index::index_field::{ArrayConfig, Order, ValueMode};
use gcloud_sdk::google::firestore::admin::v1::index::{QueryScope as ProtoScope, State};
use gcloud_sdk::google::firestore::v1 as proto;
use gcloud_sdk::google::firestore::v1::value::ValueType;
use gcloud_sdk::prost_types;

use crate::domain::{
    CollectionId, DatabaseId, DbTarget, DocPath, Document, FieldPath, Fields, GeoPoint, IndexField,
    IndexMode, IndexSpec, NonEmptyVec, QueryScope, ResourceNameError, Timestamp, UpdateTime, Value,
};
use crate::port::{GatewayError, IndexInfo, IndexState};

fn other(message: impl Into<String>) -> GatewayError {
    GatewayError::Other(message.into())
}

/// The root is matched with its trailing `/`, so `d2` is not mistaken for `d`.
fn doc_path(name: &str, t: &DbTarget) -> Result<DocPath, GatewayError> {
    name.strip_prefix(&format!("{}/", t.documents_root()))
        .ok_or_else(|| {
            other(format!(
                "`{name}` is not in database {}/{}",
                t.project, t.database
            ))
        })?
        .parse()
        .map_err(|e| other(format!("`{name}` is not a document: {e}")))
}

pub(super) fn document(d: proto::Document, t: &DbTarget) -> Result<Document, GatewayError> {
    let path = doc_path(&d.name, t)?;
    let update_time = d
        .update_time
        .as_ref()
        .ok_or_else(|| other(format!("document {path} has no update time")))
        .and_then(update_time)?;
    let data = fields(d.fields, t)?;
    Ok(Document {
        path,
        update_time,
        data,
    })
}

fn fields(m: HashMap<String, proto::Value>, t: &DbTarget) -> Result<Fields, GatewayError> {
    m.into_iter()
        .map(|(k, v)| value(v, t).map(|v| (k, v)))
        .collect()
}

fn timestamp(ts: &prost_types::Timestamp) -> Result<Timestamp, GatewayError> {
    u32::try_from(ts.nanos)
        .ok()
        .and_then(|nanos| Timestamp::from_unix(ts.seconds, nanos))
        .ok_or_else(|| {
            other(format!(
                "timestamp {}s {}ns is out of range",
                ts.seconds, ts.nanos
            ))
        })
}

pub(super) fn value(v: proto::Value, t: &DbTarget) -> Result<Value, GatewayError> {
    match v.value_type {
        Some(ValueType::NullValue(_)) => Ok(Value::Null),
        Some(ValueType::BooleanValue(b)) => Ok(Value::Bool(b)),
        Some(ValueType::IntegerValue(i)) => Ok(Value::Int(i)),
        Some(ValueType::DoubleValue(d)) => Ok(Value::Double(d)),
        Some(ValueType::TimestampValue(ts)) => timestamp(&ts).map(Value::Timestamp),
        Some(ValueType::StringValue(s)) => Ok(Value::String(s)),
        Some(ValueType::BytesValue(b)) => Ok(Value::Bytes(b)),
        Some(ValueType::ReferenceValue(name)) => reference(&name, t),
        Some(ValueType::GeoPointValue(g)) => GeoPoint::new(g.latitude, g.longitude)
            .map(Value::Geo)
            .map_err(|e| other(format!("invalid geo point: {e}"))),
        Some(ValueType::ArrayValue(a)) => a
            .values
            .into_iter()
            .map(|v| value(v, t))
            .collect::<Result<_, _>>()
            .map(Value::Array),
        Some(ValueType::MapValue(m)) => fields(m.fields, t).map(Value::Map),
        Some(
            ValueType::FieldReferenceValue(_)
            | ValueType::VariableReferenceValue(_)
            | ValueType::FunctionValue(_)
            | ValueType::PipelineValue(_),
        ) => Err(other("the document holds a pipeline-only value type")),
        None => Err(other("the document holds a value with no type")),
    }
}

fn reference(name: &str, t: &DbTarget) -> Result<Value, GatewayError> {
    if name.starts_with(&format!("{}/", t.documents_root())) {
        doc_path(name, t).map(Value::Ref)
    } else {
        name.parse()
            .map(Value::ForeignRef)
            .map_err(|e: ResourceNameError| other(e.to_string()))
    }
}

pub(super) fn update_time(t: &prost_types::Timestamp) -> Result<UpdateTime, GatewayError> {
    timestamp(t).map(UpdateTime::new)
}

/// Names only: [`document`] cannot be used, as a missing parent has no update time.
pub(super) fn doc_paths(
    r: proto::ListDocumentsResponse,
    t: &DbTarget,
) -> Result<Vec<DocPath>, GatewayError> {
    r.documents
        .into_iter()
        .map(|d| doc_path(&d.name, t))
        .collect()
}

/// The project part of a name is not compared: Google may name the project by its number.
pub(super) fn databases(r: admin::ListDatabasesResponse) -> Result<Vec<DatabaseId>, GatewayError> {
    // A partial list would look complete.
    if !r.unreachable.is_empty() {
        return Err(other(format!(
            "Firestore could not list the databases in {}",
            r.unreachable.join(", ")
        )));
    }
    r.databases
        .into_iter()
        .map(|database| {
            let name = database.name;
            name.rsplit_once("/databases/")
                .ok_or_else(|| other(format!("database `{name}`: not a database name")))?
                .1
                .parse()
                .map_err(|e| other(format!("database `{name}`: {e}")))
        })
        .collect()
}

/// Indexes the domain cannot express are skipped, never approximated; only the implicit trailing
/// `__name__` field is dropped.
pub(super) fn index(c: &CollectionId, i: &admin::Index) -> Option<IndexInfo> {
    let scope = match ProtoScope::try_from(i.query_scope).ok()? {
        ProtoScope::Collection => QueryScope::Collection,
        ProtoScope::CollectionGroup => QueryScope::CollectionGroup,
        ProtoScope::Unspecified | ProtoScope::CollectionRecursive => return None,
    };
    let explicit = match i.fields.split_last() {
        Some((last, rest)) if last.field_path == "__name__" => rest,
        _ => &i.fields[..],
    };
    let fields: Vec<IndexField> = explicit.iter().map(index_field).collect::<Option<_>>()?;
    Some(IndexInfo {
        spec: IndexSpec {
            collection_group: c.clone(),
            scope,
            fields: NonEmptyVec::try_from(fields).ok()?,
        },
        state: match State::try_from(i.state) {
            Ok(State::Ready) => IndexState::Ready,
            Ok(State::Creating) => IndexState::Creating,
            Ok(State::NeedsRepair) => IndexState::NeedsRepair,
            Ok(State::Unspecified) | Err(_) => IndexState::Unknown,
        },
    })
}

fn index_field(f: &admin::index::IndexField) -> Option<IndexField> {
    let mode = match f.value_mode.as_ref()? {
        ValueMode::Order(o) => match Order::try_from(*o).ok()? {
            Order::Ascending => IndexMode::Asc,
            Order::Descending => IndexMode::Desc,
            Order::Unspecified => return None,
        },
        ValueMode::ArrayConfig(a) => match ArrayConfig::try_from(*a).ok()? {
            ArrayConfig::Contains => IndexMode::ArrayContains,
            ArrayConfig::Unspecified => return None,
        },
        ValueMode::VectorConfig(_) | ValueMode::SearchConfig(_) => return None,
    };
    let field = f.field_path.parse::<FieldPath>().ok()?;
    Some(IndexField { field, mode })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use gcloud_sdk::google::firestore::admin::v1::index::index_field::{
        ArrayConfig, Order, ValueMode,
    };
    use gcloud_sdk::google::firestore::admin::v1::index::{
        IndexField, QueryScope as ProtoScope, State,
    };
    use gcloud_sdk::google::firestore::v1::value::ValueType;
    use gcloud_sdk::prost_types;
    use proptest::prelude::*;

    use super::*;
    use crate::domain::arb;
    use crate::domain::{GeoPoint, IndexMode, QueryScope};
    use crate::grpc::test_util::{doc, target};
    use crate::grpc::to_proto;
    use crate::port::IndexState;

    fn every_variant() -> Vec<Value> {
        let ts: Timestamp = "2026-01-05T10:00:00.123456789Z".parse().unwrap();
        vec![
            Value::Null,
            Value::Bool(true),
            Value::Int(-7),
            Value::Double(1.5),
            Value::String("héllo".to_owned()),
            Value::Timestamp(ts),
            Value::Bytes(vec![0, 1, 255]),
            Value::Ref(doc("users/u2/orders/o1")),
            Value::ForeignRef(
                "projects/q/databases/(default)/documents/users/u9"
                    .parse()
                    .unwrap(),
            ),
            Value::Geo(GeoPoint::new(35.5, 139.7).unwrap()),
            Value::Array(vec![Value::Int(1), Value::Array(vec![]), Value::Null]),
            Value::Map(BTreeMap::from([
                ("a".to_owned(), Value::Int(1)),
                ("b".to_owned(), Value::Map(BTreeMap::new())),
            ])),
        ]
    }

    #[test]
    fn value_roundtrip_through_proto() {
        let t = target("p", "jobs-db");
        for v in every_variant() {
            let back = value(to_proto::value(&v, &t), &t).unwrap();
            assert_eq!(back, v);
        }
    }

    #[test]
    fn references_outside_the_database_become_foreign_refs() {
        let ours = target("p", "d");
        for other_db in [target("p", "d2"), target("q", "d")] {
            let foreign = to_proto::value(&Value::Ref(doc("users/u1")), &other_db);
            let name = format!("{}/users/u1", other_db.documents_root());
            assert_eq!(
                value(foreign, &ours),
                Ok(Value::ForeignRef(name.parse().unwrap()))
            );
        }
        let sibling = to_proto::value(&Value::Ref(doc("a/b")), &target("p", "d-2"));
        assert!(matches!(value(sibling, &ours), Ok(Value::ForeignRef(_))));
    }

    #[test]
    fn foreign_refs_roundtrip_and_are_written_verbatim() {
        let t = target("p", "d");
        let name = "projects/q/databases/(default)/documents/users/u1/orders/o1";
        let v = Value::ForeignRef(name.parse().unwrap());
        let proto = to_proto::value(&v, &t);
        assert_eq!(
            proto.value_type,
            Some(ValueType::ReferenceValue(name.to_owned()))
        );
        assert_eq!(value(proto, &t), Ok(v));
    }

    #[test]
    fn a_malformed_reference_is_an_error() {
        let t = target("p", "d");
        for name in [
            "users/u1",
            "projects/q/databases/d",
            "projects/q/databases/d/documents/users",
        ] {
            let bad = proto::Value {
                value_type: Some(ValueType::ReferenceValue(name.to_owned())),
            };
            assert!(
                matches!(value(bad, &t), Err(GatewayError::Other(_))),
                "{name}"
            );
        }
    }

    #[test]
    fn value_without_a_type_or_with_pipeline_kind_is_an_error() {
        let t = target("p", "d");
        let none = proto::Value { value_type: None };
        let pipeline = proto::Value {
            value_type: Some(ValueType::FieldReferenceValue("a".to_owned())),
        };
        assert!(value(none, &t).is_err());
        assert!(value(pipeline, &t).is_err());
    }

    #[test]
    fn out_of_range_geo_point_is_an_error() {
        let t = target("p", "d");
        let bad = proto::Value {
            value_type: Some(ValueType::GeoPointValue(
                gcloud_sdk::google::r#type::LatLng {
                    latitude: 91.0,
                    longitude: 0.0,
                },
            )),
        };
        assert!(value(bad, &t).is_err());
    }

    #[test]
    fn document_reads_path_time_and_fields() {
        let t = target("p", "d");
        let d = proto::Document {
            name: "projects/p/databases/d/documents/users/u1".to_owned(),
            fields: HashMap::from([("n".to_owned(), to_proto::value(&Value::Int(1), &t))]),
            create_time: None,
            update_time: Some(prost_types::Timestamp {
                seconds: 1_767_607_200,
                nanos: 123_456_789,
            }),
        };
        let got = document(d, &t).unwrap();
        assert_eq!(got.path, doc("users/u1"));
        assert_eq!(
            got.update_time.to_string(),
            "2026-01-05T10:00:00.123456789Z"
        );
        assert_eq!(got.data, BTreeMap::from([("n".to_owned(), Value::Int(1))]));
    }

    fn database_list(names: &[&str], unreachable: &[&str]) -> admin::ListDatabasesResponse {
        admin::ListDatabasesResponse {
            databases: names
                .iter()
                .map(|name| admin::Database {
                    name: (*name).to_owned(),
                    ..Default::default()
                })
                .collect(),
            unreachable: unreachable.iter().map(|u| (*u).to_owned()).collect(),
        }
    }

    #[test]
    fn database_ids_come_from_resource_names() {
        let ids = |names: &[&str]| databases(database_list(names, &[]));
        // Google may name the project by its number.
        let got = ids(&[
            "projects/p/databases/(default)",
            "projects/p/databases/jobs-db",
            "projects/123456/databases/logs",
        ]);
        assert_eq!(
            got,
            Ok(["(default)", "jobs-db", "logs"]
                .map(|id| id.parse().unwrap())
                .to_vec())
        );
        assert!(matches!(
            ids(&["projects/p/databases/Bad_Id"]),
            Err(GatewayError::Other(m)) if m.contains("Bad_Id")
        ));
        assert!(matches!(ids(&["projects/p"]), Err(GatewayError::Other(_))));
        assert_eq!(ids(&[]), Ok(Vec::new()));
    }

    #[test]
    fn listed_documents_become_paths() {
        let t = target("p", "d");
        let listed = |documents| {
            doc_paths(
                proto::ListDocumentsResponse {
                    documents,
                    ..Default::default()
                },
                &t,
            )
        };
        let found = proto::Document {
            name: "projects/p/databases/d/documents/users/u1".to_owned(),
            fields: HashMap::from([("n".to_owned(), to_proto::value(&Value::Int(1), &t))]),
            update_time: Some(prost_types::Timestamp {
                seconds: 1,
                nanos: 0,
            }),
            ..Default::default()
        };
        // A missing parent arrives as a name only.
        let missing = proto::Document {
            name: "projects/p/databases/d/documents/users/u2".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            listed(vec![found, missing]),
            Ok(vec![doc("users/u1"), doc("users/u2")])
        );
        let elsewhere = proto::Document {
            name: "projects/p/databases/d2/documents/users/u1".to_owned(),
            ..Default::default()
        };
        assert!(matches!(
            listed(vec![elsewhere]),
            Err(GatewayError::Other(_))
        ));
        assert_eq!(listed(Vec::new()), Ok(Vec::new()));
    }

    #[test]
    fn databases_with_unreachable_locations_are_an_error() {
        let partial = database_list(
            &["projects/p/databases/jobs-db"],
            &["projects/p/locations/nam5"],
        );
        assert!(matches!(
            databases(partial),
            Err(GatewayError::Other(m)) if m.contains("nam5")
        ));
    }

    #[test]
    fn document_from_another_database_or_without_time_is_an_error() {
        let t = target("p", "d");
        let named = |name: &str, time: bool| proto::Document {
            name: name.to_owned(),
            fields: HashMap::new(),
            create_time: None,
            update_time: time.then_some(prost_types::Timestamp {
                seconds: 1,
                nanos: 0,
            }),
        };
        assert!(
            document(
                named("projects/p/databases/d2/documents/users/u1", true),
                &t
            )
            .is_err()
        );
        assert!(
            document(
                named("projects/p/databases/d/documents/users/u1", false),
                &t
            )
            .is_err()
        );
        assert!(document(named("projects/p/databases/d/documents/users", true), &t).is_err());
    }

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn a_value_round_trips_through_proto_bit_for_bit(v in arb::value()) {
            let t = arb::fixed_target();
            let back = value(to_proto::value(&v, &t), &t);
            prop_assert!(back.as_ref().is_ok_and(|b| arb::same_bits(b, &v)), "{back:?}");
        }

        #[test]
        fn a_name_inside_the_target_is_a_ref_of_the_same_path(
            t in arb::db_target(),
            p in arb::doc_path(),
        ) {
            let name = format!("{}/{p}", t.documents_root());
            let proto = proto::Value { value_type: Some(ValueType::ReferenceValue(name)) };
            prop_assert_eq!(value(proto, &t), Ok(Value::Ref(p)));
        }

        #[test]
        fn a_document_round_trips_through_proto(d in arb::document()) {
            let t = arb::fixed_target();
            let message = proto::Document {
                name: to_proto::doc_name(&d.path, &t),
                fields: d
                    .data
                    .iter()
                    .map(|(k, v)| (k.clone(), to_proto::value(v, &t)))
                    .collect(),
                create_time: None,
                update_time: Some(to_proto::update_time(&d.update_time)),
            };
            let back = document(message, &t);
            prop_assert!(
                back.as_ref().is_ok_and(|b| {
                    b.path == d.path
                        && b.update_time == d.update_time
                        && arb::same_fields_bits(&b.data, &d.data)
                }),
                "{back:?}"
            );
        }
    }

    fn index_field(path: &str, mode: ValueMode) -> IndexField {
        IndexField {
            field_path: path.to_owned(),
            value_mode: Some(mode),
        }
    }

    fn proto_index(fields: Vec<IndexField>, scope: ProtoScope, state: State) -> admin::Index {
        admin::Index {
            query_scope: scope as i32,
            fields,
            state: state as i32,
            ..Default::default()
        }
    }

    #[test]
    fn index_maps_fields_scope_and_state_and_drops_name_field() {
        let c: CollectionId = "orders".parse().unwrap();
        let i = proto_index(
            vec![
                index_field("status", ValueMode::Order(Order::Ascending as i32)),
                index_field("tags", ValueMode::ArrayConfig(ArrayConfig::Contains as i32)),
                index_field("created", ValueMode::Order(Order::Descending as i32)),
                index_field("__name__", ValueMode::Order(Order::Descending as i32)),
            ],
            ProtoScope::CollectionGroup,
            State::Creating,
        );
        let info = index(&c, &i).unwrap();
        assert_eq!(info.state, IndexState::Creating);
        assert_eq!(info.spec.scope, QueryScope::CollectionGroup);
        assert_eq!(info.spec.collection_group, c);
        let fields: Vec<_> = info
            .spec
            .fields
            .iter()
            .map(|f| (f.field.to_string(), f.mode))
            .collect();
        assert_eq!(
            fields,
            [
                ("status".to_owned(), IndexMode::Asc),
                ("tags".to_owned(), IndexMode::ArrayContains),
                ("created".to_owned(), IndexMode::Desc),
            ]
        );
    }

    #[test]
    fn index_states_map_and_unrepresentable_indexes_are_skipped() {
        let c: CollectionId = "orders".parse().unwrap();
        let ok = |state| {
            index(
                &c,
                &proto_index(
                    vec![index_field("a", ValueMode::Order(Order::Ascending as i32))],
                    ProtoScope::Collection,
                    state,
                ),
            )
            .map(|i| i.state)
        };
        assert_eq!(ok(State::Ready), Some(IndexState::Ready));
        assert_eq!(ok(State::NeedsRepair), Some(IndexState::NeedsRepair));
        assert_eq!(ok(State::Unspecified), Some(IndexState::Unknown));

        let recursive = proto_index(
            vec![index_field("a", ValueMode::Order(Order::Ascending as i32))],
            ProtoScope::CollectionRecursive,
            State::Ready,
        );
        assert_eq!(index(&c, &recursive), None);
        let name_only = proto_index(
            vec![index_field(
                "__name__",
                ValueMode::Order(Order::Ascending as i32),
            )],
            ProtoScope::Collection,
            State::Ready,
        );
        assert_eq!(index(&c, &name_only), None);
        let no_mode = proto_index(
            vec![IndexField {
                field_path: "a".to_owned(),
                value_mode: None,
            }],
            ProtoScope::Collection,
            State::Ready,
        );
        assert_eq!(index(&c, &no_mode), None);
    }

    #[test]
    fn index_with_an_unparsable_field_path_is_skipped_not_repaired() {
        let c: CollectionId = "orders".parse().unwrap();
        let bad = proto_index(
            vec![
                index_field("ok", ValueMode::Order(Order::Ascending as i32)),
                index_field("a`b", ValueMode::Order(Order::Ascending as i32)),
            ],
            ProtoScope::Collection,
            State::Ready,
        );
        assert_eq!(index(&c, &bad), None);
    }

    #[test]
    fn only_a_trailing_name_field_is_dropped() {
        let c: CollectionId = "orders".parse().unwrap();
        let asc = || ValueMode::Order(Order::Ascending as i32);
        let info = |fields| {
            index(
                &c,
                &proto_index(fields, ProtoScope::Collection, State::Ready),
            )
        };
        let paths = |i: IndexInfo| {
            i.spec
                .fields
                .iter()
                .map(|f| f.field.to_string())
                .collect::<Vec<_>>()
        };
        let middle = info(vec![
            index_field("a", asc()),
            index_field("__name__", asc()),
            index_field("b", asc()),
        ]);
        assert_eq!(paths(middle.unwrap()), ["a", "__name__", "b"]);
        let trailing = info(vec![
            index_field("a", asc()),
            index_field("__name__", asc()),
        ]);
        assert_eq!(paths(trailing.unwrap()), ["a"]);
    }
}
