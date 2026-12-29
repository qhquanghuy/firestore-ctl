//! Pure: no I/O, no environment; `main` prints the returned strings.

use std::cmp::Reverse;
use std::fmt::{Display, Write as _};
use std::iter;
use std::slice;

use comfy_table::{ContentArrangement, Table, presets};
use itertools::Itertools as _;
use serde_json::{Map, Value as Json, json};

use crate::app::{AppError, Output, Preview};
use crate::codec::{mark_selected, plain_json, typed_json};
use crate::domain::{
    Aggregation, Change, CollectionPath, CollectionShape, DbTarget, Document, FieldPath,
    FieldShape, IndexAdvice, Limit, Value,
};
use crate::exit::exit_code_value;
use crate::port::{AggregateResult, GatewayError, IndexInfo, Written};

const MISSING_CELL: &str = "—";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Table,
    Json,
    Jsonl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Pretty,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typing {
    Typed,
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOpts {
    pub format: Format,
    pub layout: Layout,
    pub typing: Typing,
}

impl RenderOpts {
    #[must_use]
    pub fn resolve(
        is_tty: bool,
        format: Option<Format>,
        layout: Option<Layout>,
        typing: Typing,
        default: Format,
    ) -> Self {
        let format = format.unwrap_or(default);
        let layout = match (format, layout) {
            (Format::Jsonl, _) => Layout::Compact,
            (_, Some(layout)) => layout,
            (_, None) if is_tty => Layout::Pretty,
            (_, None) => Layout::Compact,
        };
        Self {
            format,
            layout,
            typing,
        }
    }
}

#[must_use]
pub fn render(o: &Output, opts: &RenderOpts) -> String {
    render_with(o, None, opts)
}

/// [`render`] with the words of the command a preview offers.
#[must_use]
pub fn render_with(o: &Output, command: Option<&[String]>, opts: &RenderOpts) -> String {
    match opts.format {
        Format::Table => match o {
            Output::Document(d) => table_text(&documents_grid(slice::from_ref(d))),
            Output::Documents { docs, .. } => table_text(&documents_grid(docs)),
            Output::Aggregate(r) => table_text(&entries_grid(&aggregate_entries(r, Typing::Plain))),
            Output::Collections(cs) => table_text(&Grid {
                header: vec!["collection".to_owned()],
                rows: cs.iter().map(|c| vec![c.to_string()]).collect(),
            }),
            Output::Indexes(is) => table_text(&indexes_grid(is)),
            Output::Databases(ds) => table_text(&Grid {
                header: vec!["database".to_owned()],
                rows: ds.iter().map(|d| vec![d.to_string()]).collect(),
            }),
            Output::Described {
                collection,
                sample,
                shape,
            } => {
                let mut out = line(&sampling_statement(collection, *sample, shape.sampled));
                out.push_str(&table_text(&shape_grid(shape)));
                out
            }
            Output::Written { path, result } => {
                table_text(&entries_grid(&written_entries(&path.to_string(), *result)))
            }
            Output::Preview(p) => preview_text(p, command, opts.typing),
        },
        Format::Json => {
            let json = match shape(o, command, opts.typing) {
                Shape::One(j) => j,
                Shape::Many(js) => Json::Array(js),
            };
            line(&json_text(&json, opts.layout))
        }
        Format::Jsonl => shape(o, command, opts.typing)
            .records()
            .into_iter()
            .map(|j| line(&json_text(&j, Layout::Compact)))
            .collect(),
    }
}

/// The statement is not a record, so jsonl and json leave it to stderr.
#[must_use]
pub fn sampling_note(o: &Output, opts: &RenderOpts) -> Option<String> {
    let Output::Described {
        collection,
        sample,
        shape,
    } = o
    else {
        return None;
    };
    match opts.format {
        Format::Jsonl | Format::Json => {
            let statement = sampling_statement(collection, *sample, shape.sampled);
            Some(format!("note: {statement}\n"))
        }
        Format::Table => None,
    }
}

fn sampling_statement(collection: &CollectionPath, sample: Limit, sampled: usize) -> String {
    let asked = sample.get();
    let statement = if sampled == 0 {
        format!("{collection} has no documents")
    } else if usize::try_from(asked).is_ok_and(|asked| sampled >= asked) {
        format!(
            "sampled the first {sampled} documents of {collection} by document id; Firestore has no random sample"
        )
    } else {
        format!("sampled all {sampled} documents of {collection} (fewer than --sample {asked})")
    };
    escape_controls(&statement)
}

/// Rounded to the nearest percent, but a minority is never 0% and never looks like all.
fn percent(count: usize, of: usize) -> String {
    let nearest = (count * 200 + of).checked_div(of * 2).unwrap_or(0);
    let shown = if 0 < count && count < of {
        nearest.clamp(1, 99)
    } else {
        nearest
    };
    format!("{shown}%")
}

/// [`render`] for documents that arrive page by page: the pages and the end, joined, are the same
/// text. jsonl and json keep no document; a table needs every column before its first line.
#[derive(Debug)]
pub struct DocStream {
    opts: RenderOpts,
    select: Option<Vec<FieldPath>>,
    state: Streamed,
}

#[derive(Debug)]
enum Streamed {
    Table(Vec<Document>),
    Json { opened: bool },
    Jsonl,
}

impl DocStream {
    #[must_use]
    pub fn new(opts: RenderOpts, select: Option<Vec<FieldPath>>) -> Self {
        let state = match opts.format {
            Format::Table => Streamed::Table(Vec::new()),
            Format::Json => Streamed::Json { opened: false },
            Format::Jsonl => Streamed::Jsonl,
        };
        Self {
            opts,
            select,
            state,
        }
    }

    #[must_use]
    pub fn page(&mut self, docs: &[Document]) -> String {
        let (typing, layout) = (self.opts.typing, self.opts.layout);
        let select = self.select.as_deref();
        let records = docs.iter().map(|d| document_json(d, typing, select));
        match &mut self.state {
            Streamed::Table(kept) => {
                kept.extend_from_slice(docs);
                String::new()
            }
            Streamed::Jsonl => records
                .map(|j| line(&json_text(&j, Layout::Compact)))
                .collect(),
            Streamed::Json { opened } => records.fold(String::new(), |mut out, j| {
                out.push(if *opened { ',' } else { '[' });
                *opened = true;
                match layout {
                    Layout::Pretty => {
                        out.push_str("\n  ");
                        out.push_str(&json_text(&j, layout).replace('\n', "\n  "));
                    }
                    Layout::Compact => out.push_str(&json_text(&j, layout)),
                }
                out
            }),
        }
    }

    #[must_use]
    pub fn end(self) -> String {
        match self.state {
            Streamed::Table(docs) => table_text(&documents_grid(&docs)),
            Streamed::Json { opened } => line(match (opened, self.opts.layout) {
                (false, _) => "[]",
                (true, Layout::Pretty) => "\n]",
                (true, Layout::Compact) => "]",
            }),
            Streamed::Jsonl => String::new(),
        }
    }
}

fn json_text(json: &Json, layout: Layout) -> String {
    escape_json_controls(&match layout {
        Layout::Pretty => format!("{json:#}"),
        Layout::Compact => json.to_string(),
    })
}

// serde_json escapes C0 but writes DEL and C1 raw. Outside strings the only raw control is the
// pretty layout's newline, so any other control is inside a string, where `\uXXXX` keeps the value.
fn escape_json_controls(text: &str) -> String {
    text.chars()
        .fold(String::with_capacity(text.len()), |mut out, c| {
            if c != '\n' && c.is_control() {
                write!(out, "\\u{:04x}", u32::from(c)).ok();
            } else {
                out.push(c);
            }
            out
        })
}

fn line(text: &(impl Display + ?Sized)) -> String {
    let mut out = text.to_string();
    out.push('\n');
    out
}

/// Every variant is listed, so a new one forces a decision here. Messages can carry server or
/// stored text, so control characters are shown as escape sequences, as in tables.
#[must_use]
pub fn render_error(e: &AppError, t: &DbTarget) -> String {
    let message = e.to_string();
    let lines: Vec<String> = match e {
        AppError::MissingIndex {
            advice,
            console_url,
        } => index_help(message, advice.as_ref(), t, console_url.as_ref()),
        AppError::Gateway(GatewayError::MissingIndex { console_url }) => {
            index_help(message, None, t, console_url.as_ref())
        }
        AppError::Gateway(GatewayError::PermissionDenied(_)) => vec![
            message,
            format!(
                "the signed-in account lacks Firestore permission on {}/{} (check its IAM roles on the project)",
                t.project, t.database
            ),
        ],
        AppError::Gateway(GatewayError::Auth(_)) => vec![
            message,
            "run: gcloud auth application-default login".to_owned(),
        ],
        AppError::Gateway(
            GatewayError::NotFound(_)
            | GatewayError::AlreadyExists(_)
            | GatewayError::PreconditionFailed(_)
            | GatewayError::ResourceNotFound(_)
            | GatewayError::Timeout(_)
            | GatewayError::Other(_),
        )
        | AppError::WritesDisabled(_)
        | AppError::Policy(_)
        | AppError::NotFound(_)
        | AppError::Input(_) => vec![message],
    };
    lines
        .into_iter()
        .map(|text| line(&escape_controls(&text)))
        .collect()
}

/// A single-field index gets a description, not a command: `gcloud ... fields update --index`
/// would replace the field's other indexes.
fn index_help(
    message: String,
    advice: Option<&IndexAdvice>,
    t: &DbTarget,
    url: Option<&String>,
) -> Vec<String> {
    let command = advice.and_then(|a| a.gcloud_command(t));
    let open = if command.is_some() {
        "or open:"
    } else {
        "open:"
    };
    iter::once(message)
        .chain(
            command
                .into_iter()
                .flat_map(|c| ["create the index with:".to_owned(), c]),
        )
        .chain(match advice {
            Some(IndexAdvice::SingleField {
                collection_group,
                field,
            }) => vec![
                format!(
                    "needed: a single-field index on `{}` ({}) with collection-group scope on `{collection_group}`",
                    field.field,
                    field.mode.as_str()
                ),
                "create it in the console (Firestore > Indexes > Single field), via the link below when there is one. \
                 `gcloud firestore indexes fields update --index` replaces the field's existing indexes, so no command is suggested."
                    .to_owned(),
            ],
            Some(IndexAdvice::Composite(_)) | None => Vec::new(),
        })
        .chain(url.into_iter().flat_map(|u| [open.to_owned(), u.clone()]))
        .collect()
}

enum Shape {
    One(Json),
    Many(Vec<Json>),
}

impl Shape {
    fn records(self) -> Vec<Json> {
        match self {
            Self::One(j) => vec![j],
            Self::Many(js) => js,
        }
    }
}

fn preview_text(p: &Preview, command: Option<&[String]>, typing: Typing) -> String {
    let read = p.read.map_or_else(
        || "does not exist".to_owned(),
        |t| format!("last written {t}"),
    );
    let body = match &p.outcome {
        Ok(planned) => {
            let changes = if planned.changes.is_empty() {
                vec!["no field changes".to_owned()]
            } else {
                planned
                    .changes
                    .iter()
                    .map(|c| change_line(c, typing))
                    .collect()
            };
            let verdict = match command {
                // Only the first line is indented: a here-document ends at column 0.
                Some(words) => iter::once("would succeed (exit 0). To apply exactly this:")
                    .chain(format!("  {}", shell_command(words)).split('\n'))
                    .map(str::to_owned)
                    .collect(),
                None => vec!["would succeed (exit 0)".to_owned()],
            };
            [changes, verdict].concat()
        }
        Err(e) => vec![format!("would fail (exit {}): {e}", predicted_exit(e))],
    };
    iter::once(format!("{} ({read})", p.path))
        .chain(body)
        .map(|text| line(&escape_controls(&text)))
        .collect()
}

fn change_line(c: &Change, typing: Typing) -> String {
    let sign = match (&c.before, &c.after) {
        (Some(_), Some(_)) => '~',
        (None, Some(_)) => '+',
        (Some(_) | None, None) => '-',
    };
    let values = c
        .before
        .iter()
        .chain(&c.after)
        .map(|v| json_text(&value_json(v, typing), Layout::Compact))
        .join(" → ");
    format!("{sign} {}: {values}", c.field)
}

fn preview_json(p: &Preview, command: Option<&[String]>, typing: Typing) -> Json {
    let (changes, outcome, exit, last) = match &p.outcome {
        Ok(planned) => (
            planned
                .changes
                .iter()
                .map(|c| change_json(c, typing))
                .collect(),
            "would succeed",
            0,
            command.map(|words| ("command", shell_command(words))),
        ),
        Err(e) => (
            Vec::new(),
            "would fail",
            predicted_exit(e),
            Some(("error", e.to_string())),
        ),
    };
    let read = p.read.map_or(Json::Null, |t| Json::String(t.to_string()));
    object(
        [
            ("_path", Json::String(p.path.to_string())),
            ("_updateTime", read),
            ("changes", Json::Array(changes)),
            ("outcome", Json::from(outcome)),
            ("exit", Json::from(exit)),
        ]
        .into_iter()
        .chain(last.map(|(key, text)| (key, Json::String(text))))
        .map(|(key, value)| (key.to_owned(), value))
        .collect(),
    )
}

fn change_json(c: &Change, typing: Typing) -> Json {
    let sides = [("before", &c.before), ("after", &c.after)]
        .into_iter()
        .filter_map(|(key, v)| v.as_ref().map(|v| (key.to_owned(), value_json(v, typing))));
    object(
        iter::once(("field".to_owned(), Json::String(c.field.to_string())))
            .chain(sides)
            .collect(),
    )
}

fn predicted_exit(e: &GatewayError) -> u8 {
    exit_code_value(&AppError::Gateway(e.clone()))
}

fn value_json(v: &Value, typing: Typing) -> Json {
    match typing {
        Typing::Typed => typed_json::value_to_json(v),
        Typing::Plain => plain_json::value_to_json(v),
    }
}

// Linux refuses one argument of this many bytes or more (`MAX_ARG_STRLEN`).
const ARG_LIMIT: usize = 128 * 1024;

/// The words as a shell command. A `--data` too long for one argument is read from stdin instead,
/// through a quoted here-document.
fn shell_command(words: &[String]) -> String {
    let long_flag = words
        .iter()
        .tuple_windows()
        .position(|(flag, data)| flag == "--data" && data.len() >= ARG_LIMIT);
    let long_data = long_flag.map(|flag| flag + 1);
    let line = words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            if long_data == Some(i) {
                "-".to_owned()
            } else {
                shell_word(w)
            }
        })
        .join(" ");
    match long_data.and_then(|i| words.get(i)) {
        // One line of JSON, so it cannot end the here-document early. It holds DEL and C1 raw.
        Some(data) => format!("{line} <<'EOF'\n{}\nEOF", escape_json_controls(data)),
        None => line,
    }
}

/// Quoted for bash and zsh: a control character needs `$'...'`, which a POSIX `sh` does not read.
fn shell_word(w: &str) -> String {
    let bare = !w.is_empty()
        && !w.starts_with(['=', '~'])
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:=+,@%-".contains(c));
    if bare {
        w.to_owned()
    } else if w.chars().any(char::is_control) {
        let body = w.chars().fold(String::new(), |mut out, c| {
            if c.is_control() {
                write!(out, "\\u{:04x}", u32::from(c)).ok();
            } else {
                if matches!(c, '\\' | '\'') {
                    out.push('\\');
                }
                out.push(c);
            }
            out
        });
        format!("$'{body}'")
    } else {
        format!("'{}'", w.replace('\'', r"'\''"))
    }
}

fn shape(o: &Output, command: Option<&[String]>, typing: Typing) -> Shape {
    match o {
        Output::Document(d) => Shape::One(document_json(d, typing, None)),
        Output::Documents { docs, select } => Shape::Many(
            docs.iter()
                .map(|d| document_json(d, typing, select.as_deref()))
                .collect(),
        ),
        Output::Aggregate(r) => Shape::One(object(aggregate_entries(r, typing))),
        Output::Collections(cs) => {
            Shape::Many(cs.iter().map(|c| Json::String(c.to_string())).collect())
        }
        Output::Indexes(is) => Shape::Many(is.iter().map(index_json).collect()),
        Output::Databases(ds) => {
            Shape::Many(ds.iter().map(|d| Json::String(d.to_string())).collect())
        }
        Output::Described { shape, .. } => Shape::Many(
            shape
                .fields
                .iter()
                .map(|(path, field)| field_json(path, field, shape.sampled))
                .collect(),
        ),
        Output::Written { path, result } => {
            Shape::One(object(written_entries(&path.to_string(), *result)))
        }
        Output::Preview(p) => Shape::One(preview_json(p, command, typing)),
    }
}

fn document_json(d: &Document, typing: Typing, select: Option<&[FieldPath]>) -> Json {
    let json = match typing {
        Typing::Typed => typed_json::document_to_json(d),
        Typing::Plain => plain_json::document_to_json(d),
    };
    match select {
        Some(fields) => mark_selected(json, fields),
        None => json,
    }
}

fn object(entries: Vec<(String, Json)>) -> Json {
    Json::Object(entries.into_iter().collect::<Map<_, _>>())
}

fn aggregate_entries(r: &AggregateResult, typing: Typing) -> Vec<(String, Json)> {
    r.entries()
        .map(|(aggregation, value)| {
            let key = match aggregation {
                Aggregation::Count => "count".to_owned(),
                Aggregation::Sum(f) => format!("sum_{}", f.segments().join(".")),
                Aggregation::Avg(f) => format!("avg_{}", f.segments().join(".")),
            };
            (key, value_json(value, typing))
        })
        .collect()
}

fn written_entries(path: &str, result: Written) -> Vec<(String, Json)> {
    let outcome = match result {
        Written::Updated(t) => ("_updateTime".to_owned(), Json::String(t.to_string())),
        Written::Deleted => ("deleted".to_owned(), Json::Bool(true)),
    };
    vec![("_path".to_owned(), Json::String(path.to_owned())), outcome]
}

fn index_json(i: &IndexInfo) -> Json {
    json!({
        "collectionGroup": i.spec.collection_group.to_string(),
        "queryScope": i.spec.scope.as_str(),
        "fields": i.spec.fields.iter().map(|f| json!({
            "field": f.field.to_firestore(),
            "mode": f.mode.as_str(),
        })).collect::<Vec<_>>(),
        "state": i.state.as_str(),
    })
}

fn field_json(path: &FieldPath, field: &FieldShape, sampled: usize) -> Json {
    let types = field
        .types
        .iter()
        .map(|(kind, count)| (kind.as_str().to_owned(), Json::from(*count)))
        .collect();
    json!({
        "field": path.to_firestore(),
        "mixed": field.mixed(),
        "present": field.present(),
        "sampled": sampled,
        "types": object(types),
    })
}

struct Grid {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn shape_grid(shape: &CollectionShape) -> Grid {
    Grid {
        header: ["field", "types", "presence", "mixed"]
            .map(str::to_owned)
            .to_vec(),
        rows: shape
            .fields
            .iter()
            .map(|(path, field)| {
                // A stable sort, so equal counts stay in `ValueType` order.
                let types = field
                    .types
                    .iter()
                    .sorted_by_key(|(_, count)| Reverse(**count))
                    .map(|(kind, count)| {
                        format!("{} {}", kind.as_str(), percent(*count, field.present()))
                    })
                    .join(", ");
                vec![
                    path.to_firestore(),
                    types,
                    percent(field.present(), shape.sampled),
                    if field.mixed() { "mixed" } else { "" }.to_owned(),
                ]
            })
            .collect(),
    }
}

fn indexes_grid(is: &[IndexInfo]) -> Grid {
    Grid {
        header: ["collectionGroup", "queryScope", "fields", "state"]
            .map(str::to_owned)
            .to_vec(),
        rows: is
            .iter()
            .map(|i| {
                vec![
                    i.spec.collection_group.to_string(),
                    i.spec.scope.as_str().to_owned(),
                    i.spec
                        .fields
                        .iter()
                        .map(|f| format!("{} {}", f.field.to_firestore(), f.mode.as_str()))
                        .join(", "),
                    i.state.as_str().to_owned(),
                ]
            })
            .collect(),
    }
}

fn documents_grid(ds: &[Document]) -> Grid {
    let columns: Vec<&String> = ds.iter().flat_map(|d| d.data.keys()).unique().collect();
    Grid {
        header: ["_path", "_updateTime"]
            .map(str::to_owned)
            .into_iter()
            .chain(columns.iter().map(|c| (*c).clone()))
            .collect(),
        rows: ds
            .iter()
            .map(|d| {
                [d.path.to_string(), d.update_time.to_string()]
                    .into_iter()
                    .chain(columns.iter().map(|c| {
                        d.data.get(*c).map_or_else(
                            || MISSING_CELL.to_owned(),
                            |v| cell(&plain_json::value_to_json(v)),
                        )
                    }))
                    .collect()
            })
            .collect(),
    }
}

fn entries_grid(entries: &[(String, Json)]) -> Grid {
    Grid {
        header: entries.iter().map(|(k, _)| k.clone()).collect(),
        rows: vec![entries.iter().map(|(_, v)| cell(v)).collect()],
    }
}

fn cell(j: &Json) -> String {
    if let Json::String(s) = j {
        s.clone()
    } else {
        j.to_string()
    }
}

/// Stored data must not be able to move the cursor or restyle the terminal.
fn escape_controls(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '\n' => "\\n".chars().collect::<Vec<_>>(),
            '\r' => "\\r".chars().collect(),
            '\t' => "\\t".chars().collect(),
            c if c.is_control() => format!("\\u{{{:x}}}", u32::from(c)).chars().collect(),
            c => vec![c],
        })
        .collect()
}

fn table_text(g: &Grid) -> String {
    let mut table = Table::new();
    table
        .load_preset(presets::UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Disabled)
        .set_header(g.header.iter().map(|h| escape_controls(h)))
        .add_rows(
            g.rows
                .iter()
                .map(|row| row.iter().map(|c| escape_controls(c)).collect::<Vec<_>>()),
        );
    format!("{table}\n")
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::app::Planned;
    use crate::domain::arb;
    use crate::domain::{
        Aggregation, Change, DeleteDoc, Document, Fields, Filter, Guard, OrderBy, Query, Scope,
        Value, Write, required_index,
    };
    use crate::policy::WritePolicy;
    use crate::port::{AggregateResult, GatewayError, IndexInfo, IndexState, Written};
    use proptest::prelude::*;
    use serde_json::{Value as Json, json};

    fn doc(path: &str, data: &[(&str, Value)]) -> Document {
        Document {
            path: path.parse().unwrap(),
            update_time: "2026-01-05T10:00:00.123456789Z".parse().unwrap(),
            data: data
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect::<Fields>(),
        }
    }

    fn documents(docs: Vec<Document>) -> Output {
        Output::Documents { docs, select: None }
    }

    fn two_docs() -> Output {
        documents(vec![
            doc(
                "users/a",
                &[("name", "Ann".into()), ("score", Value::Double(1.5))],
            ),
            doc("users/b", &[("name", "Bob".into()), ("plan", "pro".into())]),
        ])
    }

    fn opts(format: Format, layout: Layout, typing: Typing) -> RenderOpts {
        RenderOpts {
            format,
            layout,
            typing,
        }
    }

    fn compact_json() -> RenderOpts {
        opts(Format::Json, Layout::Compact, Typing::Typed)
    }

    fn jsonl() -> RenderOpts {
        opts(Format::Jsonl, Layout::Compact, Typing::Typed)
    }

    fn table() -> RenderOpts {
        opts(Format::Table, Layout::Compact, Typing::Typed)
    }

    fn target() -> DbTarget {
        DbTarget {
            project: "p".parse().unwrap(),
            database: "d".parse().unwrap(),
        }
    }

    fn parse(s: &str) -> Json {
        serde_json::from_str(s).unwrap()
    }

    fn control_heavy_text() -> impl Strategy<Value = String> {
        let c = prop_oneof![
            3 => proptest::char::range('\0', '\u{9f}'),
            1 => any::<char>(),
            1 => proptest::sample::select(vec!['"', '\\', '\n', '\u{7f}', '\u{85}', '\u{9b}', '\u{2028}']),
        ];
        proptest::collection::vec(c, 0..=12).prop_map(String::from_iter)
    }

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn json_output_has_no_control_character_but_newline_and_parses_back(
            key in control_heavy_text(),
            text in control_heavy_text(),
        ) {
            let d = doc("users/a", &[(&key, text.as_str().into())]);
            let expected = document_json(&d, Typing::Typed, None);
            let o = Output::Document(d);
            for (format, layout) in [
                (Format::Json, Layout::Compact),
                (Format::Json, Layout::Pretty),
                (Format::Jsonl, Layout::Compact),
                (Format::Jsonl, Layout::Pretty),
            ] {
                let out = render(&o, &opts(format, layout, Typing::Typed));
                prop_assert!(
                    out.chars().all(|c| c == '\n' || !c.is_control()),
                    "{format:?} {layout:?} {out:?}"
                );
                let parsed: Result<Json, _> = serde_json::from_str(&out);
                let parsed = parsed.map_err(|e| format!("{e}: {out:?}"));
                prop_assert_eq!(parsed, Ok(expected.clone()));
            }
        }

        #[test]
        fn streamed_pages_concatenate_to_the_whole_render(
            docs in proptest::collection::vec(arb::document(), 0..=6),
            cuts in proptest::collection::vec(0_usize..=6, 0..=4),
            select in proptest::option::of(arb::field_path()),
        ) {
            let select = select.map(|field| vec![field]);
            let mut ends: Vec<usize> = cuts
                .into_iter()
                .map(|cut| cut.min(docs.len()))
                .chain([docs.len()])
                .collect();
            ends.sort_unstable();
            let pages: Vec<&[Document]> = ends
                .iter()
                .scan(0, |from, &to| Some(&docs[std::mem::replace(from, to)..to]))
                .collect();
            let streamed = |pages: &[&[Document]], opts, select| {
                let mut stream = DocStream::new(opts, select);
                let mut out: String = pages.iter().map(|page| stream.page(page)).collect();
                out.push_str(&stream.end());
                out
            };
            for ((format, layout), typing) in [Format::Table, Format::Json, Format::Jsonl]
                .into_iter()
                .cartesian_product([Layout::Pretty, Layout::Compact])
                .cartesian_product([Typing::Typed, Typing::Plain])
            {
                let opts = opts(format, layout, typing);
                let whole = Output::Documents {
                    docs: docs.clone(),
                    select: select.clone(),
                };
                prop_assert_eq!(
                    streamed(&pages, opts, select.clone()),
                    render(&whole, &opts),
                    "{:?}",
                    opts
                );
            }

            let (a, b) = (doc("users/a", &[]), doc("users/b", &[]));
            let two = [slice::from_ref(&a), slice::from_ref(&b)];
            prop_assert_eq!(
                streamed(&two, compact_json(), None),
                "[{\"_path\":\"users/a\",\"_updateTime\":\"2026-01-05T10:00:00.123456789Z\",\"data\":{}},\
                 {\"_path\":\"users/b\",\"_updateTime\":\"2026-01-05T10:00:00.123456789Z\",\"data\":{}}]\n"
            );
            prop_assert_eq!(streamed(&[], compact_json(), None), "[]\n");
        }
    }

    const READ_AT: &str = "2026-11-20T10:00:00.123456Z";

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| (*w).to_owned()).collect()
    }

    fn change(field: &str, before: Option<Value>, after: Option<Value>) -> Change {
        Change {
            field: field.parse().unwrap(),
            before,
            after,
        }
    }

    fn preview(path: &str, read: Option<&str>, outcome: Result<Planned, GatewayError>) -> Output {
        Output::Preview(Box::new(Preview {
            target: target(),
            path: path.parse().unwrap(),
            read: read.map(|t| t.parse().unwrap()),
            outcome,
        }))
    }

    // The renderer never reads the guarded write: any one does.
    fn planned(changes: Vec<Change>) -> Planned {
        Planned {
            changes,
            guarded: Write::Delete(DeleteDoc {
                path: "users/u1".parse().unwrap(),
                guard: Guard::None,
            }),
        }
    }

    fn updated() -> Output {
        let tags = |items: &[&str]| Value::Array(items.iter().map(|s| (*s).into()).collect());
        preview(
            "users/u1",
            Some(READ_AT),
            Ok(planned(vec![
                change("plan", Some("free".into()), Some("pro".into())),
                change("tags", Some(tags(&["a"])), Some(tags(&["a", "beta"]))),
                change("legacyId", Some("x9".into()), None),
            ])),
        )
    }

    fn update_words() -> Vec<String> {
        words(&[
            "firectl",
            "--project=p",
            "--database=d",
            "update",
            "users/u1",
            "--set",
            "plan=pro",
            "--set",
            "tags+=beta",
            "--if-unchanged-since",
            READ_AT,
        ])
    }

    fn created() -> Output {
        let joined = Value::Timestamp("2026-01-05T10:00:00Z".parse().unwrap());
        preview(
            "users/new",
            None,
            Ok(planned(vec![
                change("joined", None, Some(joined)),
                change("name", None, Some("Ann".into())),
            ])),
        )
    }

    fn unchanged() -> Output {
        preview("users/u1", Some(READ_AT), Ok(planned(Vec::new())))
    }

    fn refused() -> Output {
        let missing = GatewayError::NotFound("users/u1".parse().unwrap());
        preview("users/u1", None, Err(missing))
    }

    #[test]
    fn a_preview_renders_as_a_text_diff_or_one_json_object() {
        preview_texts();
        preview_objects();
        preview_hides_no_control_character();
        for (word, quoted) in [
            ("plan=pro", "plan=pro"),
            ("(default)", "'(default)'"),
            ("it's", r"'it'\''s'"),
            ("=x", "'=x'"),
            ("", "''"),
            ("\u{1b}", r"$'\u001b'"),
            ("a'\\\n", r"$'a\'\\\u000a'"),
        ] {
            assert_eq!(shell_word(word), quoted, "{word:?}");
        }
    }

    // Linux refuses an argument of 128 KiB or more.
    #[test]
    fn data_too_long_for_one_argument_is_read_from_stdin() {
        let filler = |len| "x".repeat(len);
        for (len, command) in [
            (131_071, format!("--data {}", filler(131_071))),
            (
                131_072,
                format!("--data - <<'EOF'\n{}\nEOF", filler(131_072)),
            ),
        ] {
            let given = words(&["--data", &filler(len)]);
            let out = render_with(&unchanged(), Some(&given), &compact_json());
            assert!(
                parse(&out).get("command") == Some(&Json::String(command)),
                "{len}"
            );
        }
    }

    fn preview_texts() {
        assert_eq!(
            render_with(&updated(), Some(&update_words()), &table()),
            "users/u1 (last written 2026-11-20T10:00:00.123456Z)\n\
             ~ plan: \"free\" → \"pro\"\n\
             ~ tags: [\"a\"] → [\"a\",\"beta\"]\n\
             - legacyId: \"x9\"\n\
             would succeed (exit 0). To apply exactly this:\n  \
             firectl --project=p --database=d update users/u1 --set plan=pro --set tags+=beta \
             --if-unchanged-since 2026-11-20T10:00:00.123456Z\n"
        );

        let create = words(&[
            "firectl",
            "--project=p",
            "--database=d",
            "set",
            "users/new",
            "--data",
            r#"{"_path":"users/new","data":{"name":"Ann"}}"#,
        ]);
        for (typing, shown) in [
            (Typing::Typed, r#"{"$ts":"2026-01-05T10:00:00Z"}"#),
            (Typing::Plain, r#""2026-01-05T10:00:00Z""#),
        ] {
            assert_eq!(
                render_with(
                    &created(),
                    Some(&create),
                    &opts(Format::Table, Layout::Compact, typing)
                ),
                format!(
                    "users/new (does not exist)\n\
                     + joined: {shown}\n\
                     + name: \"Ann\"\n\
                     would succeed (exit 0). To apply exactly this:\n  \
                     firectl --project=p --database=d set users/new --data \
                     '{{\"_path\":\"users/new\",\"data\":{{\"name\":\"Ann\"}}}}'\n"
                )
            );
        }

        assert_eq!(
            render(&unchanged(), &table()),
            "users/u1 (last written 2026-11-20T10:00:00.123456Z)\n\
             no field changes\n\
             would succeed (exit 0)\n"
        );
        assert_eq!(
            render_with(&refused(), Some(&update_words()), &table()),
            "users/u1 (does not exist)\n\
             would fail (exit 3): document not found: users/u1\n"
        );
    }

    fn preview_objects() {
        let line_of = |json: Json| format!("{json}\n");
        let update = update_words();
        let object = line_of(json!({
            "_path": "users/u1",
            "_updateTime": READ_AT,
            "changes": [
                {"field": "plan", "before": "free", "after": "pro"},
                {"field": "tags", "before": ["a"], "after": ["a", "beta"]},
                {"field": "legacyId", "before": "x9"},
            ],
            "outcome": "would succeed",
            "exit": 0,
            "command": update.join(" "),
        }));
        for o in [compact_json(), jsonl()] {
            assert_eq!(render_with(&updated(), Some(&update), &o), object);
        }
        assert_eq!(
            parse(&render(&unchanged(), &compact_json())).get("command"),
            None
        );
        assert_eq!(
            render_with(&refused(), Some(&update), &compact_json()),
            line_of(json!({
                "_path": "users/u1",
                "_updateTime": null,
                "changes": [],
                "outcome": "would fail",
                "exit": 3,
                "error": "document not found: users/u1",
            }))
        );
        assert_eq!(
            parse(&render(&created(), &compact_json())),
            json!({
                "_path": "users/new",
                "_updateTime": null,
                "changes": [
                    {"field": "joined", "after": {"$ts": "2026-01-05T10:00:00Z"}},
                    {"field": "name", "after": "Ann"},
                ],
                "outcome": "would succeed",
                "exit": 0,
            })
        );
    }

    fn preview_hides_no_control_character() {
        let hostile = "\u{1b}[2J";
        let stored = preview(
            "users/u1",
            Some(READ_AT),
            Ok(planned(vec![change(
                &format!("`{hostile}`"),
                Some(hostile.into()),
                Some("x".into()),
            )])),
        );
        let command = words(&["firectl", hostile]);
        for o in [
            table(),
            compact_json(),
            opts(Format::Json, Layout::Pretty, Typing::Plain),
            jsonl(),
        ] {
            let out = render_with(&stored, Some(&command), &o);
            assert!(out.contains("[2J"), "{out:?}");
            assert!(out.chars().all(|c| c == '\n' || !c.is_control()), "{out:?}");
        }
    }

    #[test]
    fn resolve_follows_the_output_rules() {
        let formats = [Format::Table, Format::Json, Format::Jsonl];
        let cases = [true, false]
            .into_iter()
            .cartesian_product(iter::once(None).chain(formats.map(Some)))
            .cartesian_product([None, Some(Layout::Pretty), Some(Layout::Compact)])
            .cartesian_product([Typing::Typed, Typing::Plain])
            .cartesian_product(formats);
        let mut seen = 0;
        for ((((is_tty, format), layout), typing), default) in cases {
            let got = RenderOpts::resolve(is_tty, format, layout, typing, default);
            let case = (is_tty, format, layout, typing, default);
            if let Some(given) = format {
                assert_eq!(got.format, given, "{case:?}");
            } else {
                assert_eq!(got.format, default, "{case:?}");
            }
            if got.format == Format::Jsonl {
                assert_eq!(got.layout, Layout::Compact, "{case:?}");
            } else if let Some(given) = layout {
                assert_eq!(got.layout, given, "{case:?}");
            } else {
                assert_eq!(got.layout == Layout::Pretty, is_tty, "{case:?}");
            }
            assert_eq!(got.typing, typing, "{case:?}");
            seen += 1;
        }
        assert_eq!(seen, 144);
    }

    #[test]
    fn compact_json_is_one_line() {
        let out = render(&two_docs(), &compact_json());
        assert!(!out.trim_end().contains('\n'));
        assert!(out.ends_with('\n'));
        assert_eq!(parse(&out).as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn pretty_json_is_indented() {
        let out = render(
            &two_docs(),
            &opts(Format::Json, Layout::Pretty, Typing::Typed),
        );
        assert!(out.trim_end().contains('\n'));
        assert_eq!(parse(&out).as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn jsonl_one_doc_per_line() {
        let out = render(&two_docs(), &jsonl());
        assert_eq!(out.lines().count(), 2);
        assert!(out.lines().all(|l| parse(l)["_path"].is_string()));
        assert_eq!(render(&documents(vec![]), &jsonl()), "");
    }

    #[test]
    fn json_of_a_single_document_is_an_object() {
        let out = render(
            &Output::Document(doc("users/a", &[("n", Value::Int(1))])),
            &compact_json(),
        );
        assert_eq!(
            parse(&out),
            json!({"_path": "users/a", "_updateTime": "2026-01-05T10:00:00.123456789Z", "data": {"n": 1}})
        );
    }

    #[test]
    fn typing_selects_codec() {
        let o = Output::Document(doc("users/a", &[("x", Value::Double(1.5))]));
        let typed = parse(&render(&o, &compact_json()));
        assert_eq!(typed["data"]["x"], json!({"$double": 1.5}));
        let plain = parse(&render(
            &o,
            &opts(Format::Json, Layout::Compact, Typing::Plain),
        ));
        assert_eq!(plain["data"]["x"], json!(1.5));
    }

    fn cells(line: &str) -> Vec<String> {
        line.trim_matches('│')
            .split('┆')
            .map(|c| c.trim().to_owned())
            .collect()
    }

    #[test]
    fn table_has_path_and_union_columns() {
        let out = render(&two_docs(), &table());
        assert_eq!(
            cells(out.lines().nth(1).unwrap()),
            ["_path", "_updateTime", "name", "score", "plan"]
        );
    }

    #[test]
    fn table_cells_are_plain_json_with_dash_for_missing() {
        const T: &str = "2026-01-05T10:00:00.123456789Z";
        let out = render(&two_docs(), &table());
        let row = |needle: &str| cells(out.lines().find(|l| l.contains(needle)).unwrap());
        assert_eq!(row("users/a"), ["users/a", T, "Ann", "1.5", "—"]);
        assert_eq!(row("users/b"), ["users/b", T, "Bob", "—", "pro"]);
    }

    #[test]
    fn single_document_table_shows_update_time() {
        let o = Output::Document(doc("users/a", &[("n", Value::Int(1))]));
        let out = render(&o, &table());
        assert_eq!(
            cells(out.lines().nth(1).unwrap()),
            ["_path", "_updateTime", "n"]
        );
        let row = cells(out.lines().find(|l| l.contains("users/a")).unwrap());
        assert_eq!(row, ["users/a", "2026-01-05T10:00:00.123456789Z", "1"]);
    }

    #[test]
    fn table_escapes_control_characters() {
        let o = Output::Document(doc(
            "users/a",
            &[("k\u{1b}[31m", "a\nb\tc\u{1b}[2Jd\re".into())],
        ));
        let out = render(&o, &table());
        assert!(!out.contains('\u{1b}') && !out.contains('\t') && !out.contains('\r'));
        assert!(out.contains(r"a\nb\tc\u{1b}[2Jd\re"), "{out}");
        assert!(out.contains(r"k\u{1b}[31m"), "{out}");
        assert_eq!(out.lines().count(), 5, "{out}");
    }

    #[test]
    fn empty_documents_render_header_only_table_and_empty_json() {
        let o = documents(vec![]);
        let t = render(&o, &table());
        assert_eq!(cells(t.lines().nth(1).unwrap()), ["_path", "_updateTime"]);
        assert!(!t.contains('—'));
        assert_eq!(render(&o, &compact_json()), "[]\n");
        assert_eq!(render(&o, &jsonl()), "");
    }

    #[test]
    fn table_renders_nested_values_as_compact_plain_json() {
        let nested = Value::Map(
            [(
                "k".to_owned(),
                Value::Array(vec![Value::Int(1), "x".into()]),
            )]
            .into_iter()
            .collect(),
        );
        let out = render(
            &Output::Document(doc("users/a", &[("m", nested)])),
            &table(),
        );
        assert!(out.contains(r#"{"k":[1,"x"]}"#), "{out}");
    }

    #[test]
    fn aggregate_json_is_a_flat_object() {
        let fp = |s: &str| s.parse().unwrap();
        let o = Output::Aggregate(AggregateResult::new(vec![
            (Aggregation::Count, Value::Int(42)),
            (Aggregation::Sum(fp("total")), Value::Int(10)),
            (Aggregation::Avg(fp("a.b")), Value::Double(2.5)),
        ]));
        assert_eq!(
            parse(&render(&o, &compact_json())),
            json!({"count": 42, "sum_total": 10, "avg_a.b": {"$double": 2.5}})
        );
        assert_eq!(
            render(&o, &compact_json()),
            "{\"avg_a.b\":{\"$double\":2.5},\"count\":42,\"sum_total\":10}\n"
        );
        assert_eq!(render(&o, &jsonl()).lines().count(), 1);
        let t = render(&o, &table());
        assert!(t.contains("count") && t.contains("sum_total") && t.contains("avg_a.b"));
        assert_eq!(t.lines().count(), 5, "{t}");
    }

    #[test]
    fn aggregate_keys_use_raw_field_segments() {
        let o = Output::Aggregate(AggregateResult::new(vec![
            (
                Aggregation::Sum("`my-field`".parse().unwrap()),
                Value::Int(1),
            ),
            (Aggregation::Avg("a.b".parse().unwrap()), Value::Int(2)),
        ]));
        assert_eq!(
            render(&o, &compact_json()),
            "{\"avg_a.b\":2,\"sum_my-field\":1}\n"
        );
        let t = render(&o, &table());
        assert_eq!(
            cells(t.lines().nth(1).unwrap()),
            ["sum_my-field", "avg_a.b"]
        );
    }

    #[test]
    fn collections_render_as_ids() {
        let o = Output::Collections(vec!["users".parse().unwrap(), "teams".parse().unwrap()]);
        assert_eq!(
            parse(&render(&o, &compact_json())),
            json!(["users", "teams"])
        );
        assert_eq!(render(&o, &jsonl()), "\"users\"\n\"teams\"\n");
        let t = render(&o, &table());
        assert!(t.lines().nth(1).unwrap().contains("collection"));
        assert!(t.contains("users") && t.contains("teams"));
    }

    #[test]
    fn databases_render_as_ids() {
        let o = Output::Databases(vec![
            "(default)".parse().unwrap(),
            "jobs-db".parse().unwrap(),
        ]);
        assert_eq!(render(&o, &jsonl()), "\"(default)\"\n\"jobs-db\"\n");
        assert_eq!(
            parse(&render(&o, &compact_json())),
            json!(["(default)", "jobs-db"])
        );
        let t = render(&o, &table());
        assert!(t.lines().nth(1).unwrap().contains("database"));
        assert!(t.contains("(default)") && t.contains("jobs-db"));
    }

    fn sample_docs() -> Vec<Document> {
        let city = [("city".to_owned(), "Oslo".into())].into_iter().collect();
        vec![
            doc(
                "users/u1",
                &[("age", Value::Int(1)), ("address", Value::Map(city))],
            ),
            doc("users/u2", &[("age", "x".into())]),
            doc("users/u3", &[("age", Value::Null), ("name", "Ann".into())]),
            doc("users/u4", &[("my-field", Value::Bool(true))]),
        ]
    }

    fn described(collection: &str, sample: u32, docs: &[Document]) -> Output {
        Output::Described {
            collection: collection.parse().unwrap(),
            sample: Limit::from(NonZeroU32::new(sample).unwrap()),
            shape: CollectionShape::of(docs),
        }
    }

    fn of_four(field: &str, mixed: bool, present: usize, types: &Json) -> Json {
        json!({"field": field, "mixed": mixed, "present": present, "sampled": 4, "types": types})
    }

    #[test]
    fn describe_prints_one_jsonl_line_per_field() {
        let o = described("users", 4, &sample_docs());
        let records = vec![
            of_four("address", false, 1, &json!({"map": 1})),
            of_four("address.city", false, 1, &json!({"string": 1})),
            of_four("age", true, 3, &json!({"int": 1, "null": 1, "string": 1})),
            of_four("`my-field`", false, 1, &json!({"bool": 1})),
            of_four("name", false, 1, &json!({"string": 1})),
        ];
        let lines = render(&o, &jsonl());
        assert_eq!(lines.lines().map(parse).collect::<Vec<_>>(), records);
        assert_eq!(
            lines.lines().nth(2),
            Some(
                r#"{"field":"age","mixed":true,"present":3,"sampled":4,"types":{"int":1,"null":1,"string":1}}"#
            )
        );
        assert_eq!(parse(&render(&o, &compact_json())), Json::Array(records));
        let empty = described("users", 4, &[]);
        assert_eq!(render(&empty, &jsonl()), "");
        assert_eq!(render(&empty, &compact_json()), "[]\n");
    }

    #[test]
    fn describe_table_states_the_sample_first() {
        let extra = [
            vec![("a\u{1b}b", Value::Bool(true)), ("n", "x".into())],
            vec![("n", "y".into())],
            vec![("n", Value::Int(1))],
            Vec::new(),
        ];
        let docs: Vec<Document> = sample_docs()
            .into_iter()
            .zip(extra)
            .map(|(d, fields)| {
                let added = fields.into_iter().map(|(k, v)| (k.to_owned(), v));
                Document {
                    data: d.data.into_iter().chain(added).collect(),
                    ..d
                }
            })
            .collect();
        let out = render(&described("users", 4, &docs), &table());
        assert_eq!(
            out.lines().next(),
            Some(
                "sampled the first 4 documents of users by document id; Firestore has no random sample"
            )
        );
        let header = ["field", "types", "presence", "mixed"];
        assert_eq!(cells(out.lines().nth(2).unwrap()), header);
        let row = |field: &str| {
            out.lines()
                .map(cells)
                .find(|row| row.first().is_some_and(|c| c == field))
                .unwrap()
        };
        assert_eq!(
            row("age"),
            ["age", "null 33%, int 33%, string 33%", "75%", "mixed"]
        );
        assert_eq!(row("n"), ["n", "string 67%, int 33%", "75%", "mixed"]);
        assert_eq!(row(r"`a\u{1b}b`"), [r"`a\u{1b}b`", "bool 100%", "25%", ""]);
        assert!(!out.contains('\u{1b}'), "{out}");

        let empty = render(&described("users", 4, &[]), &table());
        assert_eq!(empty.lines().next(), Some("users has no documents"));
        assert_eq!(cells(empty.lines().nth(2).unwrap()), header);
    }

    #[test]
    fn the_sampling_statement_goes_to_stderr_unless_table() {
        let docs = |n: usize| vec![doc("users/u1", &[]); n];
        let o = described("users", 4, &docs(4));
        let note = "note: sampled the first 4 documents of users by document id; Firestore has no random sample\n";
        for opts in [jsonl(), compact_json()] {
            assert_eq!(sampling_note(&o, &opts).as_deref(), Some(note));
        }
        assert_eq!(sampling_note(&o, &table()), None);
        for (collection, sampled, note) in [
            (
                "users",
                37,
                "note: sampled all 37 documents of users (fewer than --sample 100)\n",
            ),
            ("users", 0, "note: users has no documents\n"),
            ("u\u{1b}s", 0, "note: u\\u{1b}s has no documents\n"),
        ] {
            let o = described(collection, 100, &docs(sampled));
            assert_eq!(sampling_note(&o, &jsonl()).as_deref(), Some(note));
        }
        for other in [documents(Vec::new()), Output::Collections(Vec::new())] {
            for opts in [jsonl(), compact_json(), table()] {
                assert_eq!(sampling_note(&other, &opts), None);
            }
        }
    }

    #[test]
    fn percent_rounds_but_never_hides_a_minority() {
        let shares = [
            (1, 1),
            (1, 2),
            (1, 3),
            (2, 3),
            (1, 1000),
            (999, 1000),
            (5, 1000),
            (995, 1000),
            (0, 5),
            (0, 0),
        ];
        assert_eq!(
            shares.map(|(count, of)| percent(count, of)),
            [
                "100%", "50%", "33%", "67%", "1%", "99%", "1%", "99%", "0%", "0%"
            ]
        );
    }

    #[test]
    fn indexes_render_fields_and_state() {
        let q = Query {
            scope: Scope::Collection("users".parse().unwrap()),
            filters: vec!["status == a".parse::<Filter>().unwrap()],
            order: vec!["age:desc".parse::<OrderBy>().unwrap()],
            limit: None,
            offset: 0,
            select: None,
        };
        let spec = match required_index(&q) {
            Some(IndexAdvice::Composite(s)) => s,
            other => panic!("{other:?}"),
        };
        let o = Output::Indexes(vec![IndexInfo {
            spec,
            state: IndexState::Ready,
        }]);
        assert_eq!(
            parse(&render(&o, &compact_json())),
            json!([{
                "collectionGroup": "users",
                "queryScope": "collection",
                "fields": [
                    {"field": "status", "mode": "asc"},
                    {"field": "age", "mode": "desc"}
                ],
                "state": "ready"
            }])
        );
        let t = render(&o, &table());
        assert!(
            t.contains("status asc, age desc") && t.contains("ready"),
            "{t}"
        );
    }

    #[test]
    fn writes_render_path_and_update_time_or_deleted() {
        let updated = Output::Written {
            path: "users/a".parse().unwrap(),
            result: Written::Updated("2026-01-05T10:00:00.5Z".parse().unwrap()),
        };
        let stamp: crate::domain::UpdateTime = "2026-01-05T10:00:00.5Z".parse().unwrap();
        assert_eq!(
            parse(&render(&updated, &compact_json())),
            json!({"_path": "users/a", "_updateTime": stamp.to_string()})
        );
        let deleted = Output::Written {
            path: "users/a".parse().unwrap(),
            result: Written::Deleted,
        };
        assert_eq!(
            parse(&render(&deleted, &compact_json())),
            json!({"_path": "users/a", "deleted": true})
        );
        assert_eq!(
            render(&deleted, &compact_json()),
            "{\"_path\":\"users/a\",\"deleted\":true}\n"
        );
        let t = render(&deleted, &table());
        assert!(t.contains("deleted") && t.contains("true"), "{t}");
    }

    fn missing_index() -> AppError {
        let q = Query {
            scope: Scope::Collection("users".parse().unwrap()),
            filters: vec!["status == a".parse::<Filter>().unwrap()],
            order: vec!["age:desc".parse::<OrderBy>().unwrap()],
            limit: None,
            offset: 0,
            select: None,
        };
        AppError::MissingIndex {
            advice: required_index(&q),
            console_url: Some("https://console.firebase.google.com/idx".to_owned()),
        }
    }

    #[test]
    fn missing_index_error_shows_gcloud_command() {
        let out = render_error(&missing_index(), &target());
        let lines: Vec<&str> = out.lines().collect();
        assert!(out.ends_with('\n'));
        assert_eq!(lines.len(), 5, "{out}");
        assert!(lines[0].contains("requires an index"));
        assert_eq!(lines[1], "create the index with:");
        assert!(lines[2].starts_with("gcloud firestore indexes composite create"));
        assert!(lines[2].contains("--database=d"));
        assert_eq!(lines[3], "or open:");
        assert_eq!(lines[4], "https://console.firebase.google.com/idx");
    }

    #[test]
    fn missing_index_without_advice_or_url_is_just_the_message() {
        let e = AppError::MissingIndex {
            advice: None,
            console_url: None,
        };
        assert_eq!(render_error(&e, &target()), format!("{e}\n"));
    }

    #[test]
    fn missing_index_with_advice_but_no_url_omits_the_link() {
        let AppError::MissingIndex { advice, .. } = missing_index() else {
            panic!("not a missing-index error")
        };
        let e = AppError::MissingIndex {
            advice,
            console_url: None,
        };
        let out = render_error(&e, &target());
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert_eq!(lines[1], "create the index with:");
        assert!(lines[2].starts_with("gcloud "));
    }

    #[test]
    fn single_field_advice_describes_the_index_and_suggests_no_command() {
        let q = Query {
            scope: Scope::Group {
                parent: None,
                id: "users".parse().unwrap(),
            },
            filters: vec![],
            order: vec!["age:desc".parse::<OrderBy>().unwrap()],
            limit: None,
            offset: 0,
            select: None,
        };
        let advice = required_index(&q);
        assert!(matches!(advice, Some(IndexAdvice::SingleField { .. })));
        let e = AppError::MissingIndex {
            advice,
            console_url: Some("https://console/idx".to_owned()),
        };
        let out = render_error(&e, &target());
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert!(
            lines[1].contains("`age` (desc)") && lines[1].contains("collection-group scope"),
            "{out}"
        );
        assert!(lines[1].contains("`users`"), "{out}");
        assert!(
            lines[2].contains("replaces the field's existing indexes"),
            "{out}"
        );
        assert_eq!(&lines[3..], ["open:", "https://console/idx"]);
        assert!(!out.contains("create the index with:"), "{out}");
        assert!(!out.contains("--project"), "{out}");
    }

    #[test]
    fn error_messages_escape_control_characters() {
        let e = AppError::Gateway(GatewayError::Other(
            "boom\u{1b}[2J\u{85}\u{7f}\nnext\ttab".to_owned(),
        ));
        let out = render_error(&e, &target());
        assert_eq!(out, "boom\\u{1b}[2J\\u{85}\\u{7f}\\nnext\\ttab\n");
        let url = AppError::Gateway(GatewayError::MissingIndex {
            console_url: Some("https://x/\u{1b}[31m".to_owned()),
        });
        assert!(!render_error(&url, &target()).contains('\u{1b}'));
    }

    #[test]
    fn selected_documents_are_marked_with_their_field_paths() {
        let select = vec!["name".parse().unwrap(), "`a b`.c".parse().unwrap()];
        let o = Output::Documents {
            docs: vec![doc("users/a", &[("name", "Ann".into())])],
            select: Some(select),
        };
        for typing in [Typing::Typed, Typing::Plain] {
            let out = parse(&render(&o, &opts(Format::Json, Layout::Compact, typing)));
            assert_eq!(out[0]["_select"], json!(["name", "`a b`.c"]), "{typing:?}");
        }
        let line = render(&o, &jsonl());
        assert_eq!(parse(&line)["_select"], json!(["name", "`a b`.c"]));
        assert!(
            parse(&render(&two_docs(), &compact_json()))[0]
                .get("_select")
                .is_none()
        );
    }

    #[test]
    fn plain_documents_are_marked_plain_and_typed_ones_are_not() {
        let o = Output::Document(doc("users/a", &[("n", Value::Int(1))]));
        let plain = parse(&render(
            &o,
            &opts(Format::Json, Layout::Compact, Typing::Plain),
        ));
        assert_eq!(plain["_plain"], json!(true));
        assert!(parse(&render(&o, &compact_json())).get("_plain").is_none());
    }

    #[test]
    fn foreign_references_render_as_their_full_name() {
        let name = "projects/q/databases/d2/documents/users/u9";
        let o = Output::Document(doc(
            "users/a",
            &[("r", Value::ForeignRef(name.parse().unwrap()))],
        ));
        assert_eq!(
            parse(&render(&o, &compact_json()))["data"]["r"],
            json!({"$ref": name})
        );
        assert_eq!(
            parse(&render(
                &o,
                &opts(Format::Json, Layout::Compact, Typing::Plain)
            ))["data"]["r"],
            json!(name)
        );
        assert!(render(&o, &table()).contains(name));
    }

    #[test]
    fn permission_denied_points_at_iam_not_login() {
        let e = AppError::Gateway(GatewayError::PermissionDenied("no access".to_owned()));
        let out = render_error(&e, &target());
        assert!(out.contains("permission denied: no access"), "{out}");
        assert!(out.contains("lacks Firestore permission on p/d"), "{out}");
        assert!(!out.contains("application-default login"), "{out}");
    }

    #[test]
    fn auth_error_suggests_login() {
        let e = AppError::Gateway(GatewayError::Auth("expired".to_owned()));
        let out = render_error(&e, &target());
        assert!(out.contains("authentication failed: expired"));
        assert!(out.contains("gcloud auth application-default login"));
    }

    #[test]
    fn writes_disabled_is_exactly_its_display_without_env_hint() {
        let denied = WritePolicy::from_env_value(None)
            .unwrap()
            .authorize(&target())
            .unwrap_err();
        let out = render_error(&AppError::WritesDisabled(denied), &target());
        assert_eq!(out, "writes are disabled for database p/d\n");
        assert!(!out.contains("FIRECTL_WRITABLE"));
    }

    #[test]
    fn other_errors_render_their_display_once() {
        let e = AppError::Gateway(GatewayError::Other("boom".to_owned()));
        assert_eq!(render_error(&e, &target()), "boom\n");
        let e = AppError::NotFound("users/a".parse().unwrap());
        assert_eq!(render_error(&e, &target()), "document not found: users/a\n");
        let e = AppError::Gateway(GatewayError::ResourceNotFound("db".to_owned()));
        assert_eq!(render_error(&e, &target()), "not found: db\n");
    }

    #[test]
    fn gateway_missing_index_includes_console_url() {
        let e = AppError::Gateway(GatewayError::MissingIndex {
            console_url: Some("https://x".to_owned()),
        });
        let out = render_error(&e, &target());
        assert_eq!(out.lines().collect::<Vec<_>>()[1..], ["open:", "https://x"]);
    }
}
