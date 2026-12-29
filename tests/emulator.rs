//! Each test uses its own `demo-` project, cleared first so the suite can be re-run, and refuses to
//! run unless `FIRESTORE_EMULATOR_HOST` names a local address: these tests write, and must never
//! reach a real project.

#![expect(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code fails by panicking"
)]

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use pretty_assertions::assert_eq;
use serde_json::{Value as Json, json};

struct Emulator {
    project: String,
}

fn is_local(host: &str) -> bool {
    ["localhost:", "127.0.0.1:", "[::1]:"].iter().any(|prefix| {
        host.strip_prefix(prefix)
            .is_some_and(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
    })
}

fn clear_project(host: &str, project: &str) {
    let request = format!(
        "DELETE /emulator/v1/projects/{project}/databases/(default)/documents HTTP/1.1\r\n\
         Host: {host}\r\nConnection: close\r\n\r\n"
    );
    let mut stream = TcpStream::connect(host).expect("emulator is reachable");
    // A hung emulator must fail the test, not hang the suite.
    let timeout = Some(Duration::from_secs(10));
    stream.set_read_timeout(timeout).expect("set read timeout");
    stream
        .set_write_timeout(timeout)
        .expect("set write timeout");
    stream
        .write_all(request.as_bytes())
        .expect("send clear request");
    // The emulator keeps the connection open, so stop at the end of the headers.
    let mut response = Vec::new();
    let mut chunk = [0_u8; 512];
    while !response.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).expect("read clear response");
        assert!(n > 0, "emulator closed the connection clearing {project}");
        response.extend_from_slice(&chunk[..n]);
    }
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "clearing {project} failed: {response}"
    );
}

impl Emulator {
    fn project(name: &str) -> Self {
        let host = std::env::var("FIRESTORE_EMULATOR_HOST").unwrap_or_default();
        assert!(
            is_local(&host),
            "FIRESTORE_EMULATOR_HOST must be a local host:port (got {host:?}); run these \
             tests through `firebase emulators:exec`"
        );
        let project = format!("demo-firectl-{name}");
        clear_project(&host, &project);
        Self { project }
    }

    fn firectl(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("firectl").expect("firectl binary builds");
        cmd.env_remove("FIRECTL_DATABASE")
            .env_remove("FIRECTL_TIMEOUT")
            .env_remove("FIRECTL_COMPLETE")
            .env("XDG_CACHE_HOME", "/dev/null/firectl-test-cache")
            .env("FIRECTL_PROJECT", &self.project)
            .env("FIRECTL_WRITABLE", format!("{}/(default)", self.project))
            .args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.firectl(args).assert().success().get_output().clone();
        String::from_utf8(out.stdout).expect("utf-8 output")
    }

    fn ok_with_stdin(&self, args: &[&str], stdin: &str) -> String {
        let out = self
            .firectl(args)
            .write_stdin(stdin)
            .assert()
            .success()
            .get_output()
            .clone();
        String::from_utf8(out.stdout).expect("utf-8 output")
    }

    fn fails_with(&self, args: &[&str], code: i32) {
        self.firectl(args).assert().code(code);
    }

    fn json(&self, args: &[&str]) -> Json {
        let text = self.ok(args);
        assert_eq!(
            text.lines().count(),
            1,
            "expected exactly one line of JSON, got: {text}"
        );
        parse(&text)
    }

    fn records(&self, args: &[&str]) -> Vec<Json> {
        records(&self.ok(args))
    }

    fn create(&self, path: &str, data: &Json) {
        self.ok(&["set", path, "--data", &data.to_string()]);
    }

    /// Completes the last word, as bash asks for it.
    fn candidates(&self, words: &[&str]) -> Vec<String> {
        let out = self
            .firectl(&[])
            .env("FIRECTL_COMPLETE", "bash")
            .env("_CLAP_COMPLETE_INDEX", (words.len() - 1).to_string())
            .env("_CLAP_IFS", "\n")
            .env("_FIRECTL_COMP_LINE", words.join(" "))
            .arg("--")
            .args(words)
            .assert()
            .success()
            .stderr("")
            .get_output()
            .clone();
        String::from_utf8(out.stdout)
            .expect("utf-8 output")
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn parse(text: &str) -> Json {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

fn records(text: &str) -> Vec<Json> {
    text.lines().map(parse).collect()
}

fn names(records: &[Json]) -> Vec<&str> {
    records
        .iter()
        .map(|v| v.as_str().expect("a string"))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn paths(docs: &[Json]) -> Vec<&str> {
    docs.iter()
        .map(|d| d["_path"].as_str().expect("_path"))
        .collect()
}

#[test]
fn is_local_accepts_only_loopback() {
    assert!(is_local("localhost:8080"));
    assert!(is_local("127.0.0.1:8080"));
    assert!(is_local("[::1]:8080"));
    assert!(!is_local("firestore.googleapis.com:443"));
    assert!(!is_local("localhost.example.com:8080"));
    assert!(!is_local("localhost:"));
    assert!(!is_local("localhost:80/x"));
    assert!(!is_local("127.0.0.1:80.evil.com:8080"));
    assert!(!is_local(""));
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn typed_document_survives_get_then_set_overwrite() {
    let emu = Emulator::project("roundtrip");
    let input = json!({
            "name": "widget",
            "count": 7,
            "ratio": {"$double": 1.0},
            "tiny": {"$double": 0.1},
            "when": {"$ts": "2026-01-05T10:00:00.123456Z"},
            "owner": {"$ref": "users/u1"},
            "blob": {"$bytes": "aGk="},
            "place": {"$geo": {"lat": 1.5, "lng": -2.0}},
            "nothing": null,
            "flag": true,
            "nested": {"a": {"b": [1, {"$double": 2.0}, "x"]}},
            "escaped": {"$map": {"$odd": 1}},
            "tags": ["a", "b", {"$ref": "users/u2"}],
    });
    emu.create("things/t1", &input);

    let first_text = emu.ok(&["get", "things/t1"]);
    let first = parse(&first_text);
    assert_eq!(first["_path"], "things/t1");
    assert_eq!(first["data"], input);
    let data = &first["data"];
    assert_eq!(data["count"], 7);
    assert_eq!(data["ratio"], json!({"$double": 1.0}));
    assert_eq!(data["when"], json!({"$ts": "2026-01-05T10:00:00.123456Z"}));
    assert_eq!(data["owner"], json!({"$ref": "users/u1"}));
    assert_eq!(data["blob"], json!({"$bytes": "aGk="}));
    assert_eq!(data["place"], json!({"$geo": {"lat": 1.5, "lng": -2.0}}));
    assert_eq!(data["nested"]["a"]["b"][1], json!({"$double": 2.0}));
    assert_eq!(data["escaped"], json!({"$map": {"$odd": 1}}));
    assert_eq!(first_text.trim_end().lines().count(), 1);

    emu.ok_with_stdin(
        &["set", "things/t1", "--overwrite", "--data", "-"],
        &first_text,
    );

    let second = emu.json(&["get", "things/t1"]);
    assert_eq!(second["data"], first["data"]);
    assert_eq!(second["_path"], first["_path"]);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn set_without_overwrite_conflicts_when_the_document_exists() {
    let emu = Emulator::project("exists");
    emu.create("users/u1", &json!({"n": 1}));
    emu.fails_with(&["set", "users/u1", "--data", r#"{"n": 2}"#], 4);
    assert_eq!(emu.json(&["get", "users/u1"])["data"], json!({"n": 1}));
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn missing_documents_exit_with_not_found() {
    let emu = Emulator::project("missing");
    emu.fails_with(&["get", "users/ghost"], 3);
    emu.fails_with(&["delete", "users/ghost"], 3);
    emu.fails_with(&["update", "users/ghost", "--set", "n=1"], 3);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn delete_removes_an_existing_document() {
    let emu = Emulator::project("delete");
    emu.create("users/u1", &json!({"n": 1}));
    emu.ok(&["delete", "users/u1"]);
    emu.fails_with(&["get", "users/u1"], 3);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn guarded_writes_fail_with_precondition_failed_when_stale() {
    let emu = Emulator::project("guard");
    emu.create("users/u1", &json!({"n": 1}));
    let old = emu.json(&["get", "users/u1"])["_updateTime"]
        .as_str()
        .expect("_updateTime")
        .to_owned();

    emu.ok(&["update", "users/u1", "--set", "n=2"]);
    let current = emu.json(&["get", "users/u1"])["_updateTime"]
        .as_str()
        .expect("_updateTime")
        .to_owned();
    assert_ne!(old, current);

    emu.fails_with(
        &[
            "set",
            "users/u1",
            "--overwrite",
            "--data",
            r#"{"n": 3}"#,
            "--if-unchanged-since",
            &old,
        ],
        5,
    );
    emu.fails_with(
        &[
            "update",
            "users/u1",
            "--set",
            "n=3",
            "--if-unchanged-since",
            &old,
        ],
        5,
    );
    emu.fails_with(&["delete", "users/u1", "--if-unchanged-since", &old], 5);
    assert_eq!(emu.json(&["get", "users/u1"])["data"], json!({"n": 2}));

    emu.ok(&[
        "update",
        "users/u1",
        "--set",
        "n=4",
        "--if-unchanged-since",
        &current,
    ]);
    assert_eq!(emu.json(&["get", "users/u1"])["data"], json!({"n": 4}));
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn guarded_write_on_a_missing_document_is_a_precondition_failure() {
    let emu = Emulator::project("guard-missing");
    emu.fails_with(
        &[
            "set",
            "users/ghost",
            "--overwrite",
            "--data",
            r#"{"n": 1}"#,
            "--if-unchanged-since",
            "2026-01-05T10:00:00Z",
        ],
        5,
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn update_applies_set_array_union_and_array_remove() {
    let emu = Emulator::project("update");
    emu.create("users/u1", &json!({"n": 1, "tags": ["a", "b"]}));
    emu.ok(&[
        "update",
        "users/u1",
        "--set",
        "n=2",
        "--set",
        "tags+=[b, c]",
        "--set",
        "address.city=\"Oslo\"",
    ]);
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"],
        json!({"n": 2, "tags": ["a", "b", "c"], "address": {"city": "Oslo"}})
    );
    emu.ok(&["update", "users/u1", "--set", "tags-=a"]);
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"]["tags"],
        json!(["b", "c"])
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn query_filters_orders_and_limits() {
    let emu = Emulator::project("query");
    for (id, city, age) in [
        ("u1", "Tokyo", 31),
        ("u2", "Tokyo", 25),
        ("u3", "Oslo", 40),
        ("u4", "Tokyo", 52),
        ("u5", "Tokyo", 19),
    ] {
        emu.create(&format!("users/{id}"), &json!({"city": city, "age": age}));
    }

    let found = emu.records(&[
        "query",
        "users",
        "--where",
        r#"city == "Tokyo""#,
        "--order-by",
        "age:desc",
        "--limit",
        "3",
    ]);
    assert_eq!(paths(&found), ["users/u4", "users/u1", "users/u2"]);

    let range = emu.records(&[
        "query",
        "users",
        "--where",
        "age >= 25",
        "--where",
        "age < 50",
        "--order-by",
        "age",
        "--select",
        "age",
    ]);
    assert_eq!(paths(&range), ["users/u2", "users/u1", "users/u3"]);
    assert_eq!(range[0]["data"], json!({"age": 25}));

    let skipped = emu.records(&["query", "users", "--order-by", "age", "--offset", "3"]);
    assert_eq!(paths(&skipped), ["users/u3", "users/u4"]);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn query_prints_one_document_per_line_as_jsonl() {
    let emu = Emulator::project("jsonl");
    emu.create("users/u1", &json!({"n": 1}));
    emu.create("users/u2", &json!({"n": 2}));
    let out = emu.ok(&["query", "users", "--order-by", "n"]);
    let lines: Vec<Json> = out.lines().map(parse).collect();
    assert_eq!(
        lines.iter().map(|d| d["_path"].clone()).collect::<Vec<_>>(),
        [json!("users/u1"), json!("users/u2")]
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn query_format_json_prints_one_array() {
    let emu = Emulator::project("json-array");
    emu.create("users/u1", &json!({"n": 1}));
    emu.create("users/u2", &json!({"n": 2}));
    let out = emu.ok(&["query", "users", "--order-by", "n", "--format", "json"]);
    assert_eq!(out.lines().count(), 1, "one line: {out}");
    let docs = parse(&out);
    let docs = docs.as_array().expect("one JSON array");
    assert_eq!(paths(docs), ["users/u1", "users/u2"]);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn count_sum_and_avg_are_computed_on_the_server() {
    let emu = Emulator::project("count");
    for n in 1..=4 {
        emu.create(&format!("nums/n{n}"), &json!({"n": n, "even": n % 2 == 0}));
    }

    assert_eq!(emu.json(&["count", "nums"]), json!({"count": 4}));
    assert_eq!(
        emu.json(&["count", "nums", "--where", "even == true"]),
        json!({"count": 2})
    );
    let all = emu.json(&["count", "nums", "--sum", "n", "--avg", "n"]);
    assert_eq!(all["count"], 4);
    assert_eq!(all["sum_n"], 10);
    assert_eq!(all["avg_n"], json!({"$double": 2.5}));
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn collection_group_query_reads_every_depth() {
    let emu = Emulator::project("group");
    emu.create("shops/s1/orders/o1", &json!({"total": 10}));
    emu.create("shops/s2/orders/o2", &json!({"total": 20}));
    emu.create("shops/s2/stalls/x1/orders/o3", &json!({"total": 30}));
    emu.create("orders/o4", &json!({"total": 40}));
    emu.create("shops/s1/invoices/i1", &json!({"total": 99}));

    let all = emu.records(&["query", "--group", "orders", "--order-by", "total"]);
    assert_eq!(
        paths(&all),
        [
            "shops/s1/orders/o1",
            "shops/s2/orders/o2",
            "shops/s2/stalls/x1/orders/o3",
            "orders/o4"
        ]
    );

    let below = emu.records(&["query", "--group", "orders", "shops/s2"]);
    assert_eq!(
        paths(&below),
        ["shops/s2/orders/o2", "shops/s2/stalls/x1/orders/o3"]
    );

    assert_eq!(
        emu.json(&["count", "--group", "orders", "--where", "total > 15"]),
        json!({"count": 3})
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn collections_lists_root_and_subcollections() {
    let emu = Emulator::project("collections");
    emu.create("users/u1", &json!({"n": 1}));
    emu.create("users/u1/orders/o1", &json!({"n": 1}));
    emu.create("users/u1/notes/n1", &json!({"n": 1}));
    emu.create("teams/t1", &json!({"n": 1}));

    assert_eq!(
        names(&emu.records(&["collections", "users/u1"])),
        ["notes", "orders"]
    );
    assert_eq!(names(&emu.records(&["collections"])), ["teams", "users"]);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn paths_complete_from_the_emulator() {
    let emu = Emulator::project("complete-paths");
    emu.create("users/u1", &json!({"n": 1}));
    // `users/u2` exists only as the parent of its subcollection.
    emu.create("users/u2/orders/o1", &json!({"n": 1}));
    let items: Vec<String> = (1..=21).map(|i| format!("items/i{i:02}")).collect();
    for item in &items {
        emu.create(item, &json!({"n": 1}));
    }
    let offered = |command, typed| emu.candidates(&["firectl", command, typed]);

    assert_eq!(offered("get", "u"), ["users/"]);
    assert_eq!(offered("get", "users/"), ["users/u1", "users/u2"]);
    assert_eq!(offered("get", "users/u2/"), ["users/u2/orders/"]);
    assert_eq!(offered("query", "users/u2/"), ["users/u2/orders"]);
    assert_eq!(offered("get", "items/"), items[..20].to_vec());
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn writes_are_refused_without_a_matching_writable_entry() {
    let emu = Emulator::project("readonly");
    emu.firectl(&["set", "users/u1", "--data", r#"{"n": 1}"#])
        .env_remove("FIRECTL_WRITABLE")
        .assert()
        .code(6);
    emu.firectl(&["set", "users/u1", "--data", r#"{"n": 1}"#])
        .env("FIRECTL_WRITABLE", "(default)")
        .assert()
        .code(1);
    emu.fails_with(&["get", "users/u1"], 3);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn a_writable_entry_for_another_project_does_not_allow_writes() {
    let emu = Emulator::project("other-proj");
    emu.firectl(&["set", "users/u1", "--data", r#"{"n": 1}"#])
        .env("FIRECTL_WRITABLE", "other-proj/(default)")
        .assert()
        .code(6);
    emu.fails_with(&["get", "users/u1"], 3);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn set_merge_combines_nested_maps_field_by_field() {
    let emu = Emulator::project("merge");
    emu.create(
        "users/u1",
        &json!({"address": {"city": "Y", "zip": "1"}, "n": 1}),
    );
    emu.ok(&[
        "set",
        "users/u1",
        "--merge",
        "--data",
        r#"{"address": {"city": "X"}}"#,
    ]);
    let merged = emu.json(&["get", "users/u1"]);
    assert_eq!(
        merged["data"],
        json!({"address": {"city": "X", "zip": "1"}, "n": 1})
    );

    let stale = merged["_updateTime"]
        .as_str()
        .expect("_updateTime")
        .to_owned();
    emu.ok(&["update", "users/u1", "--set", "n=2"]);
    emu.fails_with(
        &[
            "set",
            "users/u1",
            "--merge",
            "--data",
            r#"{"n": 3}"#,
            "--if-unchanged-since",
            &stale,
        ],
        5,
    );
    assert_eq!(emu.json(&["get", "users/u1"])["data"]["n"], 2);
    let fresh = emu.json(&["get", "users/u1"])["_updateTime"]
        .as_str()
        .expect("_updateTime")
        .to_owned();
    emu.ok(&[
        "set",
        "users/u1",
        "--merge",
        "--data",
        r#"{"n": 3}"#,
        "--if-unchanged-since",
        &fresh,
    ]);
    assert_eq!(emu.json(&["get", "users/u1"])["data"]["n"], 3);
}

fn update_time(emu: &Emulator, path: &str) -> String {
    emu.json(&["get", path])["_updateTime"]
        .as_str()
        .expect("_updateTime")
        .to_owned()
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn writing_back_a_stale_document_fails_unless_forced() {
    let emu = Emulator::project("stale-input");
    emu.create("users/u1", &json!({"n": 1, "m": 1}));
    let read = emu.ok(&["get", "users/u1"]);
    emu.ok(&["update", "users/u1", "--set", "n=2"]);
    let edited = read.replace(r#""n":1"#, r#""n":9"#);
    assert_ne!(edited, read);

    for mode in ["--overwrite", "--merge"] {
        emu.firectl(&["set", "users/u1", mode, "--data", "-"])
            .write_stdin(edited.clone())
            .assert()
            .code(5);
    }
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"],
        json!({"n": 2, "m": 1})
    );

    emu.ok_with_stdin(
        &["set", "users/u1", "--overwrite", "--force", "--data", "-"],
        &edited,
    );
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"],
        json!({"n": 9, "m": 1})
    );

    let fresh = emu.ok(&["get", "users/u1"]);
    emu.ok_with_stdin(&["set", "users/u1", "--merge", "--data", "-"], &fresh);

    let current = update_time(&emu, "users/u1");
    emu.firectl(&[
        "set",
        "users/u1",
        "--overwrite",
        "--data",
        "-",
        "--if-unchanged-since",
        "2020-01-01T00:00:00Z",
    ])
    .write_stdin(fresh.clone())
    .assert()
    .code(5);
    emu.ok_with_stdin(
        &[
            "set",
            "users/u1",
            "--overwrite",
            "--data",
            "-",
            "--if-unchanged-since",
            &current,
        ],
        &fresh,
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn plain_output_cannot_be_set_back() {
    let emu = Emulator::project("plain-guard");
    emu.create(
        "users/u1",
        &json!({"when": {"$ts": "2026-01-05T10:00:00Z"}}),
    );
    let plain = emu.ok(&["get", "users/u1", "--plain"]);
    assert_eq!(parse(&plain)["_plain"], json!(true));
    for mode in ["--overwrite", "--merge"] {
        emu.firectl(&["set", "users/u1", mode, "--data", "-"])
            .write_stdin(plain.clone())
            .assert()
            .code(2);
    }
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"]["when"],
        json!({"$ts": "2026-01-05T10:00:00Z"})
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn a_select_projection_can_be_merged_but_not_overwritten() {
    let emu = Emulator::project("select-guard");
    emu.create("users/u1", &json!({"a": 1, "b": 2, "c": 3}));
    let projected = emu.records(&["query", "users", "--select", "a,b"]);
    assert_eq!(projected[0]["_select"], json!(["a", "b"]));
    assert_eq!(projected[0]["data"], json!({"a": 1, "b": 2}));

    let doc = projected[0].to_string().replace(r#""a":1"#, r#""a":10"#);
    emu.firectl(&["set", "users/u1", "--overwrite", "--data", "-"])
        .write_stdin(doc.clone())
        .assert()
        .code(2);
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"],
        json!({"a": 1, "b": 2, "c": 3})
    );

    emu.ok_with_stdin(&["set", "users/u1", "--merge", "--data", "-"], &doc);
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"],
        json!({"a": 10, "b": 2, "c": 3})
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn a_field_named_data_is_data_not_an_envelope() {
    let emu = Emulator::project("field-data");
    emu.create("users/u1", &json!({"data": {"n": 1}}));
    assert_eq!(
        emu.json(&["get", "users/u1"])["data"],
        json!({"data": {"n": 1}})
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn a_query_stopping_at_the_default_limit_says_so_on_stderr() {
    let emu = Emulator::project("truncation");
    for i in 0..100 {
        emu.create(&format!("nums/n{i:03}"), &json!({"i": i}));
    }
    let note = "note: showing the first 100 documents; use --limit N or --all\n";
    let run = |args: &[&str]| {
        let out = emu.firectl(args).assert().success().get_output().clone();
        (
            String::from_utf8(out.stdout).expect("utf-8 stdout"),
            String::from_utf8(out.stderr).expect("utf-8 stderr"),
        )
    };
    let (stdout, stderr) = run(&["query", "nums"]);
    assert_eq!(stderr, note);
    assert_eq!(records(&stdout).len(), 100);
    for args in [
        &["query", "nums", "--limit", "100"][..],
        &["query", "nums", "--all"],
        &["query", "nums", "--limit", "5"],
    ] {
        assert_eq!(run(args).1, "", "{args:?}");
    }
    emu.create("nums/extra", &json!({"i": 100}));
    assert_eq!(run(&["query", "nums"]).1, note);
    assert_eq!(records(&run(&["query", "nums", "--all"]).0).len(), 101);
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn describe_reports_each_field_of_a_sample_from_the_emulator() {
    let emu = Emulator::project("describe");
    emu.create("users/u1", &json!({"age": 30, "address": {"city": "Oslo"}}));
    emu.create("users/u2", &json!({"age": "31"}));
    emu.create("users/u3", &json!({"name": "Ann"}));
    let run = |args: &[&str]| {
        let out = emu.firectl(args).assert().success().get_output().clone();
        (
            String::from_utf8(out.stdout).expect("utf-8 stdout"),
            String::from_utf8(out.stderr).expect("utf-8 stderr"),
        )
    };
    let fields = |records: &[Json]| {
        records
            .iter()
            .map(|r| r["field"].as_str().expect("a field").to_owned())
            .collect::<Vec<_>>()
    };

    let (stdout, stderr) = run(&["describe", "users"]);
    assert_eq!(
        stderr,
        "note: sampled all 3 documents of users (fewer than --sample 100)\n"
    );
    let all = records(&stdout);
    assert_eq!(fields(&all), ["address", "address.city", "age", "name"]);
    assert_eq!(
        all[2],
        json!({"field": "age", "mixed": true, "present": 2, "sampled": 3,
               "types": {"int": 1, "string": 1}})
    );

    let (stdout, stderr) = run(&["describe", "users", "--sample", "2"]);
    assert_eq!(
        stderr,
        "note: sampled the first 2 documents of users by document id; Firestore has no random sample\n"
    );
    let two = records(&stdout);
    assert_eq!(fields(&two), ["address", "address.city", "age"]);
    assert!(two.iter().all(|r| r["sampled"] == 2), "{stdout}");

    let (stdout, stderr) = run(&["describe", "users", "--format", "table"]);
    assert_eq!(stderr, "");
    assert_eq!(
        stdout.lines().next(),
        Some("sampled all 3 documents of users (fewer than --sample 100)")
    );

    let (stdout, stderr) = run(&["describe", "nothing_here"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, "note: nothing_here has no documents\n");
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn query_all_streams_every_document_once_and_stops_for_a_closed_reader() {
    let emu = Emulator::project("scan");
    // Padded so that the whole result is larger than a pipe holds.
    let pad = "x".repeat(4096);
    for i in 0..24 {
        let tag = if i % 2 == 0 { "a" } else { "b" };
        let mut data = json!({"n": i, "tag": tag, "pad": pad});
        match i % 3 {
            0 => data["a"] = json!({"b": i}),
            1 => data["a"] = json!({"c": i}),
            _ => {}
        }
        emu.create(&format!("items/i{i:02}"), &data);
    }
    for path in ["shops/s1/orders/o1", "shops/s2/orders/o1", "orders/o1"] {
        emu.create(path, &json!({"n": 1}));
    }

    let queries: [&[&str]; 8] = [
        &["items"],
        &["items", "--order-by", "n:desc"],
        &["items", "--where", "n >= 3"],
        &["items", "--order-by", "n", "--select", "tag"],
        &["items", "--order-by", "n", "--select", "a.b"],
        &["items", "--order-by", "n", "--offset", "7"],
        &["items", "--order-by", "n:desc", "--format", "json"],
        &["--group", "orders"],
    ];
    for query in queries {
        let run = |tail: &[&str]| emu.ok(&[&["query"], query, tail].concat());
        let one_call = run(&["--limit", "1000"]);
        assert!(one_call.contains("_path"), "{query:?}: {one_call}");
        assert_eq!(run(&["--all", "--page-size", "2"]), one_call, "{query:?}");
    }

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("firectl"))
        .env("FIRECTL_PROJECT", &emu.project)
        .env("XDG_CACHE_HOME", "/dev/null/firectl-test-cache")
        .env_remove("FIRECTL_DATABASE")
        .env_remove("FIRECTL_TIMEOUT")
        .env_remove("FIRECTL_COMPLETE")
        .args(["query", "items", "--all", "--page-size", "2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn firectl");
    let mut first = String::new();
    // The reader is a temporary, so the pipe closes after the first line.
    BufReader::new(child.stdout.take().expect("piped stdout"))
        .read_line(&mut first)
        .expect("read the first line");
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().expect("poll firectl").is_none() {
        if Instant::now() > deadline {
            child.kill().expect("kill firectl");
            panic!("still running 10 s after its reader closed");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().expect("firectl output");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(parse(&first)["_path"], "items/i00");
}

/// Resumes each query shape at its first, a middle and its last document.
fn assert_every_shape_resumes(emu: &Emulator) {
    let shapes: [&[&str]; 10] = [
        &["items"],
        &["items", "--order-by", "n:desc"],
        &["items", "--where", "n >= 3"],
        &["items", "--order-by", "tag"],
        &["items", "--order-by", "tag:desc", "--order-by", "n"],
        &["items", "--where", "tag != a", "--order-by", "n:desc"],
        &["items", "--where", "n > 1", "--where", "n < 9"],
        &["items", "--where", "tag in [a, b]", "--order-by", "n"],
        &["items", "--order-by", "n", "--select", "tag"],
        &["--group", "orders"],
    ];
    let run = |shape: &[&str], tail: &[&str]| emu.ok(&[&["query"], shape, tail].concat());
    // Every shape pages like one call before any resume is compared with it.
    let results = shapes.map(|shape| {
        let one_call = run(shape, &["--limit", "1000"]);
        assert!(one_call.contains("_path"), "{shape:?}: {one_call}");
        let paged = run(shape, &["--all", "--page-size", "2"]);
        assert_eq!(paged, one_call, "{shape:?}");
        (shape, one_call)
    });
    for (shape, one_call) in results {
        let lines: Vec<&str> = one_call.split_inclusive('\n').collect();
        for k in [0, lines.len() / 2, lines.len() - 1] {
            let printed = parse(lines[k]);
            let start = printed["_path"].as_str().expect("_path");
            let resumed = run(
                shape,
                &["--all", "--page-size", "2", "--start-after", start],
            );
            assert_eq!(resumed, lines[k + 1..].concat(), "{shape:?} after {start}");
        }
    }
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn query_all_start_after_resumes_where_a_scan_stopped() {
    let emu = Emulator::project("resume");
    let tags = ["a", "b", "c"];
    for i in 0..12 {
        let mut data = json!({"n": i, "tag": tags[i % 3]});
        if i % 2 == 0 {
            data["a"] = json!({"b": i});
        }
        emu.create(&format!("items/i{i:02}"), &data);
    }
    for path in ["shops/s1/orders/o1", "shops/s2/orders/o1", "orders/o1"] {
        emu.create(path, &json!({"n": 1}));
    }
    assert_every_shape_resumes(&emu);

    let offset = emu.records(&[
        "query",
        "items",
        "--order-by",
        "n",
        "--all",
        "--start-after",
        "items/i03",
        "--offset",
        "2",
    ]);
    assert_eq!(
        paths(&offset),
        [
            "items/i06",
            "items/i07",
            "items/i08",
            "items/i09",
            "items/i10",
            "items/i11"
        ]
    );

    // A start document the filters leave out: only its position counts.
    let later = emu.records(&[
        "query",
        "items",
        "--where",
        "n >= 6",
        "--all",
        "--page-size",
        "2",
        "--start-after",
        "items/i02",
    ]);
    assert_eq!(
        paths(&later),
        [
            "items/i06",
            "items/i07",
            "items/i08",
            "items/i09",
            "items/i10",
            "items/i11"
        ]
    );
    let tagged = emu.records(&[
        "query",
        "items",
        "--where",
        "tag == a",
        "--all",
        "--start-after",
        "items/i04",
    ]);
    assert_eq!(paths(&tagged), ["items/i06", "items/i09"]);

    emu.fails_with(&["query", "items", "--all", "--start-after", "items/zz"], 3);
    emu.fails_with(
        &[
            "query",
            "items",
            "--order-by",
            "a.b",
            "--all",
            "--start-after",
            "items/i01",
        ],
        2,
    );
    emu.fails_with(
        &["query", "items", "--all", "--start-after", "orders/o1"],
        2,
    );
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn references_into_another_database_roundtrip() {
    let emu = Emulator::project("foreign-ref");
    let foreign = "projects/some-other-project/databases/(default)/documents/users/u9";
    emu.create(
        "things/t1",
        &json!({"mine": {"$ref": "users/u1"}, "theirs": {"$ref": foreign}}),
    );
    let read = emu.json(&["get", "things/t1"]);
    assert_eq!(read["data"]["mine"], json!({"$ref": "users/u1"}));
    assert_eq!(read["data"]["theirs"], json!({"$ref": foreign}));
    let plain = emu.json(&["get", "things/t1", "--plain"]);
    assert_eq!(plain["data"]["theirs"], json!(foreign));
    emu.ok_with_stdin(
        &["set", "things/t1", "--overwrite", "--data", "-"],
        &read.to_string(),
    );
    assert_eq!(emu.json(&["get", "things/t1"])["data"], read["data"]);
}

const STALE: &str = "2000-01-01T00:00:00Z";
// Stands for what `get` printed before the document changed again.
const STALE_DOCUMENT: &str = "STALE_DOCUMENT";

struct Previewed {
    verb: &'static str,
    seed: Option<&'static str>,
    flags: &'static [&'static str],
    exit: i32,
    changes: usize,
}

fn previewed(
    verb: &'static str,
    seed: Option<&'static str>,
    flags: &'static [&'static str],
    (exit, changes): (i32, usize),
) -> Previewed {
    Previewed {
        verb,
        seed,
        flags,
        exit,
        changes,
    }
}

fn previewed_writes() -> Vec<Previewed> {
    let one = Some(r#"{"n": 1}"#);
    vec![
        previewed(
            "update",
            Some(r#"{"plan": "free", "tags": ["a"]}"#),
            &["--set", "plan=pro", "--set", "tags+=beta"],
            (0, 2),
        ),
        previewed("update", None, &["--set", "plan=pro"], (3, 0)),
        previewed(
            "update",
            one,
            &["--set", "n=2", "--if-unchanged-since", STALE],
            (5, 0),
        ),
        previewed("update", Some(r#"{"a": "s"}"#), &["--set", "a.b=1"], (0, 1)),
        previewed(
            "update",
            Some(r#"{"tags": [1]}"#),
            &["--set", "tags+=1.0"],
            (0, 0),
        ),
        previewed("update", Some(r#"{"n": 5}"#), &["--set", "n-=5"], (0, 1)),
        previewed("update", one, &["--set", "tags+=x"], (0, 1)),
        previewed(
            "set",
            None,
            &["--data", r#"{"name": "it's a test", "n": 1}"#],
            (0, 2),
        ),
        previewed("set", one, &["--data", r#"{"n": 2}"#], (4, 0)),
        previewed(
            "set",
            Some(r#"{"a": 1, "b": 2}"#),
            &["--overwrite", "--data", r#"{"a": 1}"#],
            (0, 1),
        ),
        previewed(
            "set",
            None,
            &["--overwrite", "--data", r#"{"a": 1}"#],
            (0, 1),
        ),
        previewed("set", None, &["--merge", "--data", r#"{"a": 1}"#], (0, 1)),
        previewed(
            "set",
            Some(r#"{"a": {"x": 1, "y": 2}, "b": 1}"#),
            &["--merge", "--data", r#"{"a": {"x": 9, "z": {}}}"#],
            (0, 2),
        ),
        previewed(
            "set",
            Some(r#"{"a": "s"}"#),
            &["--merge", "--data", r#"{"a": {"x": 1}}"#],
            (0, 1),
        ),
        previewed(
            "set",
            one,
            &["--overwrite", "--data", STALE_DOCUMENT],
            (5, 0),
        ),
        previewed("delete", one, &[], (0, 1)),
        previewed("delete", None, &[], (3, 0)),
        previewed("delete", one, &["--if-unchanged-since", STALE], (5, 0)),
    ]
}

/// Seeds the document at `path` and gives the arguments of the case's write to it.
fn seeded(emu: &Emulator, path: &str, case: &Previewed) -> Vec<String> {
    if let Some(seed) = case.seed {
        emu.ok(&["set", path, "--data", seed]);
    }
    let stale = case.flags.contains(&STALE_DOCUMENT).then(|| {
        let read = emu.ok(&["get", path]);
        emu.ok(&["update", path, "--set", "touched=true"]);
        read
    });
    [case.verb, path]
        .into_iter()
        .chain(case.flags.iter().copied())
        .map(|word| match &stale {
            Some(read) if word == STALE_DOCUMENT => read.clone(),
            Some(_) | None => word.to_owned(),
        })
        .collect()
}

fn exit_and_stdout(cmd: &mut Command) -> (i32, String) {
    let out = cmd.output().expect("the command runs");
    (
        out.status.code().expect("an exit code"),
        String::from_utf8(out.stdout).expect("utf-8 output"),
    )
}

/// The preview of `args`, run without write access.
fn preview_of(emu: &Emulator, args: &[&str]) -> (i32, Json) {
    let (code, out) = exit_and_stdout(
        emu.firectl(args)
            .args(["--dry-run", "--format", "json"])
            .env_remove("FIRECTL_WRITABLE"),
    );
    (code, parse(&out))
}

/// `data` of the document, `None` when there is none.
fn data_of(emu: &Emulator, path: &str) -> Option<Json> {
    let (code, out) = exit_and_stdout(&mut emu.firectl(&["get", path]));
    if code == 0 {
        Some(parse(&out)["data"].clone())
    } else {
        assert_eq!(code, 3, "get {path}");
        None
    }
}

/// `data` after the preview's changes: each `field` set to its `after`, or removed without one.
fn changed(data: Json, changes: &Json) -> Json {
    changes
        .as_array()
        .expect("changes")
        .iter()
        .fold(data, |data, change| {
            let field = change["field"].as_str().expect("field");
            let segments: Vec<&str> = field.split('.').collect();
            with_field(data, &segments, change.get("after"))
        })
}

fn with_field(mut data: Json, segments: &[&str], after: Option<&Json>) -> Json {
    let (key, rest) = segments.split_first().expect("a segment");
    let map = data.as_object_mut().expect("a map");
    let value = if rest.is_empty() {
        after.cloned()
    } else {
        let below = map.remove(*key).unwrap_or_else(|| json!({}));
        Some(with_field(below, rest, after))
    };
    match value {
        Some(value) => map.insert((*key).to_owned(), value),
        None => map.remove(*key),
    };
    data
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn dry_run_predicts_the_exit_code_and_the_changes_of_the_real_write() {
    let emu = Emulator::project("dry-run");
    for (i, case) in previewed_writes().iter().enumerate() {
        let path = format!("cases/c{i}");
        let args = seeded(&emu, &path, case);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let before = data_of(&emu, &path);

        let (code, preview) = preview_of(&emu, &args);
        assert_eq!(preview["exit"], code, "{args:?}: {preview}");
        assert_eq!(code, case.exit, "{args:?}: {preview}");
        let changes = preview["changes"].as_array().expect("changes");
        assert_eq!(changes.len(), case.changes, "{args:?}: {preview}");
        assert_eq!(data_of(&emu, &path), before, "{args:?} wrote");

        let (real, _) = exit_and_stdout(&mut emu.firectl(&args));
        assert_eq!(real, code, "{args:?}: {preview}");
        if real == 0 {
            let after = data_of(&emu, &path);
            assert_eq!(after.is_none(), case.verb == "delete", "{args:?}");
            assert_eq!(
                after.unwrap_or_else(|| json!({})),
                changed(before.unwrap_or_else(|| json!({})), &preview["changes"]),
                "{args:?}: {preview}"
            );
        }
    }
}

/// `sh` with the built firectl on its `PATH` and writes enabled.
fn shell(emu: &Emulator) -> Command {
    let binary = assert_cmd::cargo::cargo_bin("firectl");
    let search = std::env::var_os("PATH").unwrap_or_default();
    let search = std::env::join_paths(
        binary
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .chain(std::env::split_paths(&search)),
    )
    .expect("a PATH");
    let mut sh = Command::new("sh");
    sh.env_remove("FIRECTL_TIMEOUT")
        .env("XDG_CACHE_HOME", "/dev/null/firectl-test-cache")
        .env("PATH", &search)
        .env("FIRECTL_WRITABLE", format!("{}/(default)", emu.project));
    sh
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn the_guarded_command_of_a_large_document_runs() {
    let emu = Emulator::project("dry-run-large");
    // Over the 128 KiB Linux allows one argument, with what a shell could expand.
    let blob = format!("{} it's $HOME `id` \\ \u{7f}\u{9b}", "x".repeat(200_000));
    let data = json!({ "blob": blob });
    let preview = |format: &[&str]| {
        let (code, out) = exit_and_stdout(
            emu.firectl(&["set", "big/b1", "--data", "-", "--dry-run"])
                .args(format)
                .env_remove("FIRECTL_WRITABLE")
                .write_stdin(data.to_string()),
        );
        assert_eq!(code, 0);
        out
    };
    let object = parse(&preview(&["--format", "json"]));
    let command = object["command"].as_str().expect("command");
    // The text a person copies holds the same command, unchanged.
    let printed = format!("To apply exactly this:\n  {command}\n");
    assert!(preview(&[]).ends_with(&printed), "the text differs");

    // On stdin, as a person pastes it into a shell.
    let (code, _) = exit_and_stdout(shell(&emu).write_stdin(command));
    assert_eq!(code, 0, "command of {} bytes", command.len());
    assert!(data_of(&emu, "big/b1") == Some(data), "other data written");
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn the_guarded_command_applies_exactly_the_previewed_change() {
    let emu = Emulator::project("dry-run-apply");
    let run = |command: &str| exit_and_stdout(shell(&emu).args(["-c", command])).0;
    for (i, case) in previewed_writes()
        .iter()
        .enumerate()
        .filter(|(_, case)| case.exit == 0)
    {
        let (path, twin) = (format!("cases/c{i}"), format!("twins/c{i}"));
        let args = seeded(&emu, &path, case);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, preview) = preview_of(&emu, &args);
        assert_eq!(code, 0, "{args:?}: {preview}");
        let command = preview["command"].as_str().expect("command");

        let real = seeded(&emu, &twin, case);
        emu.ok(&real.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(run(command), 0, "{command}");
        assert_eq!(data_of(&emu, &path), data_of(&emu, &twin), "{command}");

        // A write that changes nothing keeps `_updateTime`, so its guard still holds.
        let again = if case.changes == 0 {
            0
        } else if case.seed.is_none() {
            4
        } else {
            5
        };
        assert_eq!(run(command), again, "again: {command}");
    }
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn dry_run_diff_follows_firestore_microsecond_timestamps() {
    let emu = Emulator::project("dry-run-micros");
    let seed = r#"{"t": {"$ts": "2026-01-01T00:00:00.123456Z"},
                   "l": [{"$ts": "2026-01-01T00:00:00.123456Z"}]}"#;
    // Before 1970, where rounding down and toward zero differ.
    let nested = r#"{"m": {"l": [{"at": {"$ts": "1969-12-31T23:59:59.999999999Z"}}]}}"#;
    for (i, (verb, flags, changes)) in [
        (
            "update",
            ["--set", "t=ts:2026-01-01T00:00:00.123456789Z"].as_slice(),
            0,
        ),
        (
            "update",
            &["--set", "l+=ts:2026-01-01T00:00:00.123456789Z"],
            0,
        ),
        (
            "update",
            &[
                "--set",
                "l+=[ts:2026-01-02T00:00:00.000000001Z, ts:2026-01-02T00:00:00.000000002Z]",
            ],
            1,
        ),
        (
            "update",
            &["--set", "l-=ts:2026-01-01T00:00:00.123456789Z"],
            1,
        ),
        ("set", &["--merge", "--data", nested], 1),
    ]
    .into_iter()
    .enumerate()
    {
        let path = format!("c/d{i}");
        emu.ok(&["set", &path, "--data", seed]);
        let write: Vec<&str> = [verb, &path]
            .into_iter()
            .chain(flags.iter().copied())
            .collect();
        let before = data_of(&emu, &path).expect("seeded");
        let (code, preview) = preview_of(&emu, &write);
        assert_eq!(code, 0, "{preview}");
        let listed = preview["changes"].as_array().expect("changes").len();
        emu.ok(&write);
        assert_eq!(
            data_of(&emu, &path),
            Some(changed(before, &preview["changes"])),
            "Firestore keeps microseconds: {preview}"
        );
        assert_eq!(listed, changes, "{preview}");
    }
}

#[test]
#[ignore = "needs FIRESTORE_EMULATOR_HOST"]
fn dry_run_needs_no_write_access_and_writes_nothing() {
    let emu = Emulator::project("dry-run-access");
    emu.create("users/u1", &json!({"n": 0}));
    let before = emu.json(&["get", "users/u1"]);
    let grant = format!("{}/(default)", emu.project);
    // `*` is a malformed write list: it stops writes, not previews.
    for writable in [None, Some("*"), Some(grant.as_str())] {
        for args in [
            &["set", "users/u1", "--overwrite", "--data", "-"][..],
            &["update", "users/u1", "--set", "n=1"],
            &["delete", "users/u1"],
        ] {
            let mut cmd = emu.firectl(args);
            cmd.arg("--dry-run").write_stdin(r#"{"a": 1}"#);
            match writable {
                Some(list) => cmd.env("FIRECTL_WRITABLE", list),
                None => cmd.env_remove("FIRECTL_WRITABLE"),
            };
            let out = cmd.output().expect("firectl runs");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{writable:?} {args:?}: {stderr}"
            );
            assert!(stdout.contains("would succeed"), "{stdout}");
            for text in [&stdout, &stderr] {
                assert!(
                    !text.contains("writes are disabled") && !text.contains("FIRECTL_WRITABLE"),
                    "{text}"
                );
            }
            assert_eq!(
                emu.json(&["get", "users/u1"]),
                before,
                "{writable:?} {args:?}"
            );
        }
    }
}
