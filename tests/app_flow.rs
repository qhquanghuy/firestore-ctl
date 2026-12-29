#![expect(clippy::unwrap_used, reason = "test code fails by panicking")]

mod support;

use std::convert::Infallible;
use std::num::NonZeroU32;
use std::ops::ControlFlow;
use std::process::ExitCode;

use clap::Parser as _;
use firectl::app::{
    AppError, Context, Output, Planned, Preview, Request, authorize, run, sample_query, scan,
    scan_from,
};
use firectl::cli::Cli;
use firectl::domain::{
    AggregateQuery, Aggregation, CallDeadline, Change, CollectionPath, CollectionShape, DbTarget,
    DeleteDoc, Direction, DocPath, Document, FieldOp, Fields, Filter, Guard, IndexAdvice, Limit,
    NonEmptyVec, Op, OrderBy, Query, Scope, SetDoc, SetMode, UpdateDoc, UpdateTime, Value, Write,
};
use firectl::exit::{exit_code, exit_code_value};
use firectl::policy::{PolicyError, WriteDenied, WritePolicy};
use firectl::port::{GatewayError, Written};
use support::fake::{FakeFirestore, default_target};

fn path(s: &str) -> DocPath {
    s.parse().unwrap()
}

fn time(s: &str) -> UpdateTime {
    s.parse().unwrap()
}

fn doc(p: &str) -> Document {
    Document {
        path: path(p),
        update_time: time("2026-01-01T00:00:00Z"),
        data: Fields::from([("name".to_owned(), Value::from("Ann"))]),
    }
}

fn ctx(policy: Option<&str>, target: DbTarget) -> Context {
    Context {
        target,
        policy: WritePolicy::from_env_value(policy).unwrap(),
    }
}

fn ctx_read_only() -> Context {
    ctx(None, default_target())
}

fn ctx_writable() -> Context {
    ctx(Some("d"), default_target())
}

async fn exec(ctx: &Context, fs: &FakeFirestore, req: Request) -> Result<Output, AppError> {
    run(fs, authorize(ctx, req)?).await
}

fn delete(p: &str) -> Write {
    delete_guarded(p, Guard::None)
}

fn delete_guarded(p: &str, guard: Guard) -> Write {
    Write::Delete(DeleteDoc {
        path: path(p),
        guard,
    })
}

fn set(p: &str, mode: SetMode) -> Write {
    Write::Set(SetDoc {
        path: path(p),
        data: Fields::from([("name".to_owned(), Value::from("Bob"))]),
        mode,
    })
}

fn update(p: &str, guard: Guard) -> Write {
    Write::Update(UpdateDoc {
        path: path(p),
        ops: NonEmptyVec::try_from(vec![FieldOp::Set("age".parse().unwrap(), Value::Int(7))])
            .unwrap(),
        guard,
    })
}

fn stale() -> Guard {
    Guard::UnchangedSince(time("2025-12-31T00:00:00Z"))
}

fn current() -> Guard {
    Guard::UnchangedSince(time("2026-01-01T00:00:00Z"))
}

fn denied() -> WriteDenied {
    WritePolicy::from_env_value(None)
        .unwrap()
        .authorize(&default_target())
        .unwrap_err()
}

fn users_query(filters: Vec<Filter>, order: Vec<OrderBy>) -> Query {
    Query {
        scope: Scope::Collection(CollectionPath::new(None, "users".parse().unwrap())),
        filters,
        order,
        limit: None,
        offset: 0,
        select: None,
    }
}

fn eq(field: &str, v: &str) -> Filter {
    Filter::new(field.parse().unwrap(), Op::Eq, Value::from(v)).unwrap()
}

fn order(field: &str) -> OrderBy {
    OrderBy {
        field: field.parse().unwrap(),
        direction: Direction::Asc,
    }
}

fn gateway(e: GatewayError) -> Result<Output, AppError> {
    Err(AppError::Gateway(e))
}

#[tokio::test]
async fn write_denied_never_reaches_gateway() {
    let fs = FakeFirestore::default();
    let r = authorize(&ctx_read_only(), Request::Write(delete("users/u1")));
    assert!(matches!(r, Err(AppError::WritesDisabled(_))));
    assert_eq!(fs.calls(), Vec::<&str>::new());
}

#[tokio::test]
async fn authorized_write_reaches_gateway_with_its_grant() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(&ctx_writable(), &fs, Request::Write(delete("users/u1"))).await;
    assert_eq!(
        r,
        Ok(Output::Written {
            path: path("users/u1"),
            result: Written::Deleted
        })
    );
    assert_eq!(fs.calls(), ["write"]);
}

#[tokio::test]
async fn run_uses_the_grant_it_was_given() {
    let other = DbTarget {
        project: "p".parse().unwrap(),
        database: "other".parse().unwrap(),
    };
    let fs = FakeFirestore::for_target(other);
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(set("users/u1", SetMode::Create)),
    )
    .await;
    assert!(matches!(r, Err(AppError::Gateway(GatewayError::Other(_)))));
    assert!(fs.stored(&path("users/u1")).is_none());
}

#[tokio::test]
async fn reads_need_no_write_access() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(&ctx_read_only(), &fs, Request::Get(path("users/u1"))).await;
    assert_eq!(r, Ok(Output::Document(doc("users/u1"))));
}

#[tokio::test]
async fn set_create_fails_when_exists() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(set("users/u1", SetMode::Create)),
    )
    .await;
    assert_eq!(r, gateway(GatewayError::AlreadyExists(path("users/u1"))));
}

#[tokio::test]
async fn set_create_writes_new_document() {
    let fs = FakeFirestore::default();
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(set("users/u1", SetMode::Create)),
    )
    .await
    .unwrap();
    let stored = fs.stored(&path("users/u1")).unwrap();
    assert_eq!(
        r,
        Output::Written {
            path: path("users/u1"),
            result: Written::Updated(stored.update_time)
        }
    );
}

#[tokio::test]
async fn unguarded_overwrite_and_merge_upsert() {
    for mode in [SetMode::Overwrite(Guard::None), SetMode::Merge(Guard::None)] {
        let fs = FakeFirestore::default();
        let r = exec(&ctx_writable(), &fs, Request::Write(set("users/u1", mode))).await;
        assert!(r.is_ok(), "{mode:?}");
        assert!(fs.stored(&path("users/u1")).is_some(), "{mode:?}");
    }
}

#[tokio::test]
async fn guarded_overwrite_and_merge_check_update_time() {
    for mode in [
        SetMode::Overwrite as fn(Guard) -> SetMode,
        SetMode::Merge as fn(Guard) -> SetMode,
    ] {
        let fs = FakeFirestore::with(doc("users/u1"));
        let changed = exec(
            &ctx_writable(),
            &fs,
            Request::Write(set("users/u1", mode(stale()))),
        )
        .await;
        assert_eq!(
            changed,
            gateway(GatewayError::PreconditionFailed(path("users/u1")))
        );
        let fresh = exec(
            &ctx_writable(),
            &fs,
            Request::Write(set("users/u1", mode(current()))),
        )
        .await;
        assert!(fresh.is_ok());
        let missing = exec(
            &ctx_writable(),
            &FakeFirestore::default(),
            Request::Write(set("users/u1", mode(current()))),
        )
        .await;
        assert_eq!(
            missing,
            gateway(GatewayError::PreconditionFailed(path("users/u1")))
        );
    }
}

#[tokio::test]
async fn merging_a_select_projection_changes_only_the_selected_fields() {
    let seeded = Document {
        data: Fields::from([
            ("a".to_owned(), Value::Int(0)),
            ("z".to_owned(), Value::Int(1)),
        ]),
        ..doc("users/u1")
    };
    let fs = FakeFirestore::with(seeded);
    let cli = Cli::try_parse_from([
        "firectl",
        "--project",
        "p",
        "set",
        "users/u1",
        "--merge",
        "--data",
        r#"{"_select":["a"],"data":{"a":1}}"#,
    ])
    .unwrap();
    let req = cli.into_request(std::io::empty()).unwrap();
    exec(&ctx_writable(), &fs, req).await.unwrap();
    assert_eq!(
        fs.stored(&path("users/u1")).unwrap().data,
        Fields::from([
            ("a".to_owned(), Value::Int(1)),
            ("z".to_owned(), Value::Int(1))
        ])
    );
}

#[tokio::test]
async fn merging_a_select_projection_is_guarded_by_its_update_time() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let cli = Cli::try_parse_from([
        "firectl",
        "--project",
        "p",
        "set",
        "users/u1",
        "--merge",
        "--data",
        r#"{"_updateTime":"2025-12-31T00:00:00Z","_select":["a"],"data":{"a":1}}"#,
    ])
    .unwrap();
    let req = cli.into_request(std::io::empty()).unwrap();
    let r = exec(&ctx_writable(), &fs, req).await;
    assert_eq!(
        r,
        gateway(GatewayError::PreconditionFailed(path("users/u1")))
    );
    assert_eq!(exit_code_value(&r.unwrap_err()), 5);
    assert_eq!(fs.stored(&path("users/u1")), Some(doc("users/u1")));
}

#[tokio::test]
async fn update_applies_field_ops() {
    let fs = FakeFirestore::with(doc("users/u1"));
    exec(
        &ctx_writable(),
        &fs,
        Request::Write(update("users/u1", Guard::None)),
    )
    .await
    .unwrap();
    let data = fs.stored(&path("users/u1")).unwrap().data;
    assert_eq!(data.get("age"), Some(&Value::Int(7)));
    assert_eq!(data.get("name"), Some(&Value::from("Ann")));
}

#[tokio::test]
async fn update_missing_is_not_found() {
    let fs = FakeFirestore::default();
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(update("users/u1", Guard::None)),
    )
    .await;
    assert_eq!(r, gateway(GatewayError::NotFound(path("users/u1"))));
}

#[tokio::test]
async fn delete_missing_is_not_found() {
    let fs = FakeFirestore::default();
    let r = exec(&ctx_writable(), &fs, Request::Write(delete("users/u1"))).await;
    assert_eq!(r, gateway(GatewayError::NotFound(path("users/u1"))));
}

#[tokio::test]
async fn guarded_delete_on_missing_document_fails_precondition() {
    let fs = FakeFirestore::default();
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(delete_guarded("users/u1", current())),
    )
    .await;
    assert_eq!(
        r,
        gateway(GatewayError::PreconditionFailed(path("users/u1")))
    );
}

#[tokio::test]
async fn guarded_write_fails_after_change() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(delete_guarded("users/u1", stale())),
    )
    .await;
    assert_eq!(
        r,
        gateway(GatewayError::PreconditionFailed(path("users/u1")))
    );
    assert!(fs.stored(&path("users/u1")).is_some());
}

#[tokio::test]
async fn guarded_write_succeeds_when_unchanged() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(
        &ctx_writable(),
        &fs,
        Request::Write(delete_guarded("users/u1", current())),
    )
    .await;
    assert!(r.is_ok());
    assert!(fs.stored(&path("users/u1")).is_none());
}

#[tokio::test]
async fn get_returns_document() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(&ctx_read_only(), &fs, Request::Get(path("users/u1"))).await;
    assert_eq!(r, Ok(Output::Document(doc("users/u1"))));
}

#[tokio::test]
async fn get_missing_is_not_found() {
    let fs = FakeFirestore::default();
    let r = exec(&ctx_read_only(), &fs, Request::Get(path("users/u1"))).await;
    assert_eq!(r, Err(AppError::NotFound(path("users/u1"))));
}

#[tokio::test]
async fn query_filters_by_equality() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let query = |name| Request::Query(users_query(vec![eq("name", name)], vec![]));
    let hit = exec(&ctx_read_only(), &fs, query("Ann")).await;
    let miss = exec(&ctx_read_only(), &fs, query("Zed")).await;
    let documents = |docs| Ok(Output::Documents { docs, select: None });
    assert_eq!(hit, documents(vec![doc("users/u1")]));
    assert_eq!(miss, documents(vec![]));
}

#[tokio::test]
async fn fake_refuses_what_it_does_not_model() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(
        &ctx_read_only(),
        &fs,
        Request::Query(users_query(vec![], vec![order("name")])),
    )
    .await;
    assert!(matches!(r, Err(AppError::Gateway(GatewayError::Other(_)))));
}

#[tokio::test]
async fn a_scan_reads_each_page_once_and_stops_when_the_reader_closes() {
    let users = |n: usize| (1..=n).map(|i| doc(&format!("users/u{i}")));
    let pages_of = |n| {
        users(n)
            .collect::<Vec<_>>()
            .chunks(2)
            .map(<[Document]>::to_vec)
            .collect::<Vec<_>>()
    };
    let all = users_query(vec![], vec![]);
    let two = Limit::from(NonZeroU32::new(2).unwrap());
    let read = async |fs: &FakeFirestore| {
        let mut pages = Vec::new();
        let end = scan(fs, &all, two, |page| {
            pages.push(page);
            ControlFlow::<&str>::Continue(())
        })
        .await;
        (pages, end)
    };

    // One call, so one deadline, per page; with four documents the last call finds nothing.
    for (stored, calls) in [(5, 3), (4, 3), (0, 1)] {
        let fs = FakeFirestore::with_all(users(stored));
        let (pages, end) = read(&fs).await;
        assert_eq!(end, Ok(ControlFlow::Continue(())), "{stored}");
        assert_eq!(pages, pages_of(stored), "{stored}");
        assert_eq!(fs.calls(), vec!["query"; calls], "{stored}");
    }

    let fs = FakeFirestore::with_all(users(5));
    let end = scan(&fs, &all, two, |_| ControlFlow::Break("closed")).await;
    assert_eq!(end, Ok(ControlFlow::Break("closed")));
    assert_eq!(fs.calls(), ["query"]);

    let fs = FakeFirestore::with_all(users(5)).failing_from_query_call(2);
    let (pages, end) = read(&fs).await;
    assert_eq!(pages, pages_of(2));
    assert_eq!(
        end,
        Err(AppError::Gateway(GatewayError::PermissionDenied(
            "fake: refused query call 2".to_owned()
        )))
    );
}

#[tokio::test]
async fn a_resumed_scan_starts_after_the_given_document() {
    let user = |i: usize| doc(&format!("users/u{i}"));
    let five = || FakeFirestore::with_all((1..=5).map(user));
    let two = Limit::from(NonZeroU32::new(2).unwrap());
    let read = async |fs: &FakeFirestore, q: &Query, after: &str| {
        let mut pages = Vec::new();
        let end = scan_from(fs, q, Some(&path(after)), two, |page| {
            pages.push(page);
            ControlFlow::<Infallible>::Continue(())
        })
        .await;
        (pages, end)
    };
    let all = users_query(vec![], vec![]);

    for (after, expected, calls) in [
        (
            "users/u2",
            vec![vec![user(3), user(4)], vec![user(5)]],
            &["get", "query", "query"][..],
        ),
        ("users/u5", vec![], &["get", "query"]),
    ] {
        let fs = five();
        let (pages, end) = read(&fs, &all, after).await;
        assert_eq!(end, Ok(ControlFlow::Continue(())), "{after}");
        assert_eq!(pages, expected, "{after}");
        assert_eq!(fs.calls(), calls, "{after}");
    }

    let fs = five();
    let (pages, end) = read(&fs, &all, "users/u9").await;
    assert_eq!(end, Err(AppError::NotFound(path("users/u9"))));
    assert_eq!(pages, Vec::<Vec<Document>>::new());
    assert_eq!(fs.calls(), ["get"]);

    let fs = five();
    let (pages, end) = read(&fs, &users_query(vec![], vec![order("age")]), "users/u2").await;
    assert!(
        matches!(&end, Err(AppError::Input(m)) if m.contains("users/u2")),
        "{end:?}"
    );
    assert_eq!(pages, Vec::<Vec<Document>>::new());
    assert_eq!(fs.calls(), ["get"]);

    let resume = || Request::Resume {
        query: all.clone(),
        after: path("users/u2"),
    };
    let r = exec(&ctx_read_only(), &five(), resume()).await;
    assert_eq!(
        r,
        Ok(Output::Documents {
            docs: vec![user(3), user(4), user(5)],
            select: None
        })
    );

    let authorized = authorize(&ctx_read_only(), resume()).unwrap();
    assert_eq!(authorized.scan(), Some((&all, Some(&path("users/u2")))));
}

#[tokio::test]
async fn a_preview_reads_once_and_writes_nothing() {
    let read_at = doc("users/u1").update_time;
    let unchanged = Guard::UnchangedSince(read_at);
    let previewed = |p: &str, read, outcome| {
        Ok(Output::Preview(Box::new(Preview {
            target: default_target(),
            path: path(p),
            read,
            outcome,
        })))
    };
    let adds = |field: &str, value: Value, guarded| {
        Ok(Planned {
            changes: vec![Change {
                field: field.parse().unwrap(),
                before: None,
                after: Some(value),
            }],
            guarded,
        })
    };
    for ctx in [ctx_read_only(), ctx_writable()] {
        let preview = async |w: Write| {
            let fs = FakeFirestore::with(doc("users/u1"));
            let out = exec(&ctx, &fs, Request::Preview(w)).await;
            assert_eq!(fs.calls(), ["get"]);
            assert_eq!(fs.stored(&path("users/u1")), Some(doc("users/u1")));
            out
        };

        assert_eq!(
            preview(update("users/u1", Guard::None)).await,
            previewed(
                "users/u1",
                Some(read_at),
                adds("age", Value::Int(7), update("users/u1", unchanged))
            )
        );
        for (w, p, read, refusal, code) in [
            (
                delete("users/ghost"),
                "users/ghost",
                None,
                GatewayError::NotFound(path("users/ghost")),
                3,
            ),
            (
                set("users/u1", SetMode::Create),
                "users/u1",
                Some(read_at),
                GatewayError::AlreadyExists(path("users/u1")),
                4,
            ),
            (
                delete_guarded("users/u1", stale()),
                "users/u1",
                Some(read_at),
                GatewayError::PreconditionFailed(path("users/u1")),
                5,
            ),
        ] {
            assert_eq!(preview(w).await, previewed(p, read, Err(refusal.clone())));
            assert_eq!(exit_code_value(&AppError::Gateway(refusal)), code);
        }
        assert_eq!(
            preview(set("users/new", SetMode::Overwrite(Guard::None))).await,
            previewed(
                "users/new",
                None,
                adds("name", "Bob".into(), set("users/new", SetMode::Create))
            )
        );
    }
}

#[tokio::test]
async fn missing_index_carries_advice() {
    let fs = FakeFirestore::default().without_index();
    let q = users_query(vec![eq("name", "Ann")], vec![order("age")]);
    let r = exec(&ctx_read_only(), &fs, Request::Query(q)).await;
    assert!(
        matches!(
            &r,
            Err(AppError::MissingIndex {
                advice: Some(IndexAdvice::Composite(_)),
                console_url: Some(_),
            })
        ),
        "{r:?}"
    );
}

#[tokio::test]
async fn aggregate_missing_index_carries_advice() {
    let fs = FakeFirestore::default().without_index();
    let q = AggregateQuery {
        query: users_query(vec![eq("name", "Ann")], vec![order("age")]),
        aggregations: NonEmptyVec::try_from(vec![Aggregation::Count]).unwrap(),
    };
    let r = exec(&ctx_read_only(), &fs, Request::Aggregate(q)).await;
    assert!(matches!(
        r,
        Err(AppError::MissingIndex {
            advice: Some(_),
            ..
        })
    ));
}

#[tokio::test]
async fn aggregate_advice_is_only_for_a_plain_count() {
    let fs = FakeFirestore::default().without_index();
    let run_with = |aggregations: Vec<Aggregation>| {
        let fs = &fs;
        async move {
            let q = AggregateQuery {
                query: users_query(vec![eq("name", "Ann")], vec![order("age")]),
                aggregations: NonEmptyVec::try_from(aggregations).unwrap(),
            };
            exec(&ctx_read_only(), fs, Request::Aggregate(q)).await
        }
    };
    for aggregation in [
        Aggregation::Sum("total".parse().unwrap()),
        Aggregation::Avg("total".parse().unwrap()),
    ] {
        let r = run_with(vec![Aggregation::Count, aggregation]).await;
        assert!(
            matches!(
                &r,
                Err(AppError::MissingIndex {
                    advice: None,
                    console_url: Some(_),
                })
            ),
            "{r:?}"
        );
    }
}

#[tokio::test]
async fn collections_lists_root_collections() {
    let fs = FakeFirestore::with(doc("users/u1"));
    let r = exec(&ctx_read_only(), &fs, Request::Collections(None)).await;
    assert_eq!(r, Ok(Output::Collections(vec!["users".parse().unwrap()])));
}

#[tokio::test]
async fn indexes_request_reaches_list_indexes() {
    let fs = FakeFirestore::default();
    let r = exec(
        &ctx_read_only(),
        &fs,
        Request::Indexes("users".parse().unwrap()),
    )
    .await;
    assert_eq!(r, Ok(Output::Indexes(vec![])));
    assert_eq!(fs.calls(), ["list_indexes"]);
}

#[tokio::test]
async fn databases_request_reaches_list_databases() {
    let fs = FakeFirestore::default();
    let r = exec(&ctx_read_only(), &fs, Request::Databases).await;
    assert_eq!(r, Ok(Output::Databases(vec!["d".parse().unwrap()])));
    assert_eq!(fs.calls(), ["list_databases"]);
}

#[tokio::test]
async fn describe_reads_one_sample_of_the_first_documents_by_id() {
    let collection: CollectionPath = "users".parse().unwrap();
    let sample = Limit::from(NonZeroU32::new(2).unwrap());
    let scope = Scope::Collection(collection.clone());
    assert_eq!(
        sample_query(scope.clone(), sample),
        Query {
            scope,
            filters: Vec::new(),
            order: Vec::new(),
            limit: Some(sample),
            offset: 0,
            select: None,
        }
    );

    let aged = |p: &str, age: Value| Document {
        data: Fields::from([("age".to_owned(), age)]),
        ..doc(p)
    };
    let u1 = aged("users/u1", Value::Int(1));
    let u2 = aged("users/u2", "x".into());
    let fs = FakeFirestore::with_all([
        aged("users/u3", Value::Int(3)),
        u1.clone(),
        u2.clone(),
        doc("shops/s1"),
    ]);
    let request = Request::Describe {
        collection: collection.clone(),
        sample,
    };
    let r = exec(&ctx_read_only(), &fs, request.clone()).await;
    assert_eq!(
        r,
        Ok(Output::Described {
            collection,
            sample,
            shape: CollectionShape::of(&[u1, u2]),
        })
    );
    assert_eq!(fs.calls(), ["query"]);
    let authorized = authorize(&ctx_read_only(), request).unwrap();
    assert!(authorized.names_database());
    assert!(authorized.scan().is_none());
}

#[test]
fn only_the_databases_request_names_no_database() {
    let names = |ctx: &Context, req: Request| authorize(ctx, req).unwrap().names_database();
    let read_only = ctx_read_only();
    assert!(!names(&read_only, Request::Databases));
    let query = users_query(Vec::new(), Vec::new());
    let count = AggregateQuery {
        query: query.clone(),
        aggregations: NonEmptyVec::try_from(vec![Aggregation::Count]).unwrap(),
    };
    for req in [
        Request::Get(path("users/u1")),
        Request::Query(query.clone()),
        Request::Resume {
            query,
            after: path("users/u1"),
        },
        Request::Aggregate(count),
        Request::Collections(None),
        Request::Indexes("users".parse().unwrap()),
        Request::Preview(delete("users/u1")),
    ] {
        assert!(names(&read_only, req.clone()), "{req:?}");
    }
    // A write never goes over the connection without a database.
    assert!(names(&ctx_writable(), Request::Write(delete("users/u1"))));
}

#[test]
fn exit_codes() {
    let p = || path("users/u1");
    let gw = |e: GatewayError| exit_code_value(&AppError::Gateway(e));
    assert_eq!(exit_code_value(&AppError::WritesDisabled(denied())), 6);
    assert_eq!(gw(GatewayError::Auth("x".into())), 8);
    assert_eq!(gw(GatewayError::PermissionDenied("x".into())), 8);
    assert_eq!(gw(GatewayError::NotFound(p())), 3);
    assert_eq!(gw(GatewayError::ResourceNotFound("db".into())), 1);
    assert_eq!(exit_code_value(&AppError::NotFound(p())), 3);
    assert_eq!(gw(GatewayError::AlreadyExists(p())), 4);
    assert_eq!(gw(GatewayError::PreconditionFailed(p())), 5);
    assert_eq!(gw(GatewayError::MissingIndex { console_url: None }), 7);
    assert_eq!(
        exit_code_value(&AppError::MissingIndex {
            advice: None,
            console_url: None
        }),
        7
    );
    assert_eq!(gw(GatewayError::Timeout(CallDeadline::default())), 1);
    assert_eq!(gw(GatewayError::Other("x".into())), 1);
    assert_eq!(exit_code_value(&AppError::Input("x".into())), 2);
    assert_eq!(
        exit_code_value(&AppError::Policy(PolicyError::Wildcard("*".into()))),
        1
    );
}

#[test]
fn exit_code_wraps_the_value_as_process_exit_code() {
    let e = AppError::WritesDisabled(denied());
    assert_eq!(exit_code(&e), ExitCode::from(6));
}
