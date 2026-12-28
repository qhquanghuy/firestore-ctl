//! Best effort, must never get in the way: no candidates on any failure, nothing printed (stdout
//! is the completion protocol), Firestore only read, and a failure is cached for `FAILURE_TTL` so
//! an offline user is slowed down once a minute at most.
//!
//! Built on `clap_complete`'s `unstable-dynamic` internals (hence the `~4.6` pin): the words after
//! `--`, `_CLAP_COMPLETE_INDEX`, `_CLAP_IFS` and the text of the bash registration script (patched
//! in `bash`). Re-check them, and the tests covering them, before moving the pin.

mod bash;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{ArgMatches, CommandFactory as _};
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use clap_complete::env::{Shells, Zsh};
use itertools::Itertools as _;
use serde_json::json;

use crate::cli::{Cli, CompletionShell, ConnArgs};
use crate::domain::{
    AnyPath, CallDeadline, CollectionId, DbTarget, Document, FieldPath, Fields, Limit, Op,
    ProjectId, Query, Scope, Value,
};
use crate::grpc;
use crate::parse::{split_around, unquoted};
use crate::port::Firestore as _;

/// Not the `clap_complete` default `COMPLETE`: a stray `COMPLETE` in someone's environment must
/// not hijack the program.
pub const COMPLETE_VAR: &str = "FIRECTL_COMPLETE";

const DEADLINE: Duration = Duration::from_secs(2);
const CACHE_TTL: Duration = Duration::from_mins(10);
const FAILURE_TTL: Duration = Duration::from_mins(1);
const SAMPLE_SIZE: NonZeroU32 = NonZeroU32::new(20).unwrap();
const MAX_FIELD_DEPTH: usize = 3;

#[must_use]
pub fn shells() -> Shells<'static> {
    Shells(&[&bash::FirectlBash, &Zsh])
}

#[must_use]
pub fn registration_line(shell: CompletionShell) -> String {
    format!("source <({COMPLETE_VAR}={} firectl)", shell.name())
}

#[must_use]
pub fn collection_completer() -> ArgValueCompleter {
    ArgValueCompleter::new(|current: &OsStr| {
        silently(|| {
            let current = current.to_str()?;
            Some(collection_candidates(
                &Invocation::from_process(),
                current,
                SystemTime::now(),
                |target| fetch_below(target, None),
            ))
        })
    })
}

/// What a path argument takes. A candidate of the other kind ends with `/`, so the shell adds no
/// space and the path can be typed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// A collection, or a document with `--group`.
    Collection,
    Document,
}

#[must_use]
pub fn path_completer(kind: PathKind) -> ArgValueCompleter {
    ArgValueCompleter::new(move |current: &OsStr| {
        silently(|| {
            let current = current.to_str()?;
            Some(path_candidates(
                &Invocation::from_process(),
                kind,
                current,
                SystemTime::now(),
                fetch_below,
            ))
        })
    })
}

#[must_use]
pub fn group_completer() -> ArgValueCompleter {
    ArgValueCompleter::new(|current: &OsStr| {
        silently(|| {
            let current = current.to_str()?;
            Some(group_candidates(
                &Invocation::from_process(),
                current,
                SystemTime::now(),
                |target| fetch_below(target, None),
            ))
        })
    })
}

#[must_use]
pub fn database_completer() -> ArgValueCompleter {
    ArgValueCompleter::new(|current: &OsStr| {
        silently(|| {
            let current = current.to_str()?;
            Some(database_candidates(
                &Invocation::from_process(),
                current,
                SystemTime::now(),
                fetch_databases,
            ))
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Where,
    OrderBy,
    Select,
    Single,
}

#[must_use]
pub fn field_completer(kind: FieldKind) -> ArgValueCompleter {
    ArgValueCompleter::new(move |current: &OsStr| {
        silently(|| {
            let current = current.to_str()?;
            Some(field_candidates(
                &Invocation::from_process(),
                kind,
                current,
                SystemTime::now(),
                fetch_fields,
            ))
        })
    })
}

/// A panic must not print its message in a release build: stderr is the user's terminal mid-typing.
/// Debug builds (and so the tests) keep it. The process exits right after, so the hook is not restored.
fn silently(
    complete: impl FnOnce() -> Option<Vec<CompletionCandidate>>,
) -> Vec<CompletionCandidate> {
    #[cfg(not(debug_assertions))]
    std::panic::set_hook(Box::new(|_| {}));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(complete))
        .ok()
        .flatten()
        .unwrap_or_default()
}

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

#[derive(Debug)]
struct Invocation {
    target: Option<DbTarget>,
    scope: Option<Scope>,
    cache_base: Option<PathBuf>,
    /// Emulator data is not the database's, so it is cached apart.
    emulator: Option<String>,
    detached: bool,
}

impl Invocation {
    fn from_process() -> Self {
        let index = std::env::var("_CLAP_COMPLETE_INDEX")
            .ok()
            .and_then(|i| i.parse().ok());
        let typed = typed_words(
            std::env::args_os().map(|a| a.to_string_lossy().into_owned()),
            index,
        );
        Self {
            detached: typed.detached,
            ..Self::new(&typed.words, &|name| std::env::var(name).ok())
        }
    }

    fn new(words: &[String], env: &impl Fn(&str) -> Option<String>) -> Self {
        let matches = lenient_command().try_get_matches_from(words).ok();
        let conn = ConnArgs {
            project: matches.as_ref().and_then(|m| parsed(m, "project")),
            database: matches.as_ref().and_then(|m| parsed(m, "database")),
            timeout: None,
        };
        Self {
            target: conn.target(env).ok().flatten(),
            scope: matches.as_ref().and_then(scope_of),
            cache_base: cache_base(env),
            emulator: env("FIRESTORE_EMULATOR_HOST").filter(|host| !host.is_empty()),
            detached: false,
        }
    }

    fn cache(&self) -> Option<Cache> {
        let (base, target) = self.cache_base.as_ref().zip(self.target.as_ref())?;
        Some(Cache::new(base, target, self.emulator.as_deref()))
    }

    fn project_cache(&self) -> Option<Cache> {
        let (base, target) = self.cache_base.as_ref().zip(self.target.as_ref())?;
        Some(Cache::for_project(base, &target.project))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Typed {
    /// The cursor word is replaced by an empty one, so a flag before it still gets its value.
    words: Vec<String>,
    /// bash splits words at `:` and `=` (`--order-by age:d` arrives as `age`, `:`, `d`); the tail is
    /// then an argument of its own, not a collection or field name.
    detached: bool,
}

fn typed_words(args: impl Iterator<Item = String>, index: Option<usize>) -> Typed {
    let raw = args.skip_while(|a| a != "--").skip(1).collect_vec();
    let detached = index
        .and_then(|i| raw.get(i.checked_sub(1)?))
        .is_some_and(|word| word == ":" || word == "=");
    let words = raw
        .into_iter()
        .enumerate()
        .map(|(i, word)| {
            if Some(i) == index {
                String::new()
            } else {
                word
            }
        })
        .collect_vec();
    Typed {
        words: rejoin_split_words(words),
        detached,
    }
}

/// bash splits `--project=p` into `--project`, `=`, `p` (likewise at `:`); glue them back.
fn rejoin_split_words(words: Vec<String>) -> Vec<String> {
    words
        .into_iter()
        .fold(
            (Vec::<String>::new(), false),
            |(mut joined, glue_next), word| {
                let is_break = word == "=" || word == ":";
                match joined.last_mut() {
                    Some(last) if is_break || glue_next => {
                        last.push_str(&word);
                        (joined, is_break)
                    }
                    _ => {
                        joined.push(word);
                        (joined, false)
                    }
                }
            },
        )
        .0
}

/// Values stay text and nothing errors: the line is unfinished, and one bad word must not hide
/// the rest.
fn lenient_command() -> clap::Command {
    fn as_text(cmd: clap::Command) -> clap::Command {
        cmd.mut_args(|arg| {
            if arg.get_action().takes_values() {
                arg.value_parser(clap::value_parser!(String))
            } else {
                arg
            }
        })
        .mut_subcommands(as_text)
    }
    as_text(Cli::command()).ignore_errors(true)
}

fn parsed<T: FromStr>(matches: &ArgMatches, id: &str) -> Option<T> {
    let text = |m: &ArgMatches| m.try_get_one::<String>(id).ok().flatten().cloned();
    let text = text(matches).or_else(|| {
        let (_, sub) = matches.subcommand()?;
        text(sub)
    })?;
    text.parse().ok()
}

fn scope_of(matches: &ArgMatches) -> Option<Scope> {
    let (_, sub) = matches.subcommand()?;
    let group = parsed::<CollectionId>(sub, "group");
    match (group, parsed::<AnyPath>(sub, "path")) {
        (None, Some(AnyPath::Collection(c))) => Some(Scope::Collection(c)),
        (None, Some(AnyPath::Doc(doc))) => Some(Scope::Collection(doc.collection().clone())),
        (Some(id), None) => Some(Scope::Group { parent: None, id }),
        (Some(id), Some(AnyPath::Doc(parent))) => Some(Scope::Group {
            parent: Some(parent),
            id,
        }),
        (Some(_), Some(AnyPath::Collection(_))) | (None, None) => None,
    }
}

fn collection_candidates(
    inv: &Invocation,
    current: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget) -> Option<Vec<String>>,
) -> Vec<CompletionCandidate> {
    listed_candidates(
        inv,
        inv.cache().as_ref(),
        &below_cache_name(None),
        current,
        now,
        fetch,
    )
}

fn database_candidates(
    inv: &Invocation,
    current: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget) -> Option<Vec<String>>,
) -> Vec<CompletionCandidate> {
    listed_candidates(
        inv,
        inv.project_cache().as_ref(),
        &databases_cache_name(inv.emulator.as_deref()),
        current,
        now,
        fetch,
    )
}

/// The ids of one cached list that start with what was typed.
fn listed_candidates(
    inv: &Invocation,
    cache: Option<&Cache>,
    name: &str,
    current: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget) -> Option<Vec<String>>,
) -> Vec<CompletionCandidate> {
    starting_with(listed(inv, cache, name, now, fetch), current)
}

fn listed(
    inv: &Invocation,
    cache: Option<&Cache>,
    name: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget) -> Option<Vec<String>>,
) -> Vec<String> {
    let (false, Some(target)) = (inv.detached, &inv.target) else {
        return Vec::new();
    };
    cached(cache, name, now, || fetch(target))
}

fn starting_with(
    items: impl IntoIterator<Item = String>,
    current: &str,
) -> Vec<CompletionCandidate> {
    items
        .into_iter()
        .filter(|item| item.starts_with(current))
        .map(CompletionCandidate::new)
        .collect()
}

/// The cache of the ids one level below `parent`. `escape_name` leaves no `-`, so these names stay
/// apart from each other and from those of fields.
fn below_cache_name(parent: Option<&AnyPath>) -> String {
    match parent {
        None => "collections".to_owned(),
        Some(AnyPath::Doc(doc)) => format!("collections-d-{}", escape_name(&doc.to_string())),
        Some(AnyPath::Collection(c)) => format!("docs-c-{}", escape_name(&c.to_string())),
    }
}

/// One level below what was typed up to the last `/`, which is kept as typed.
fn path_candidates(
    inv: &Invocation,
    kind: PathKind,
    current: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget, Option<&AnyPath>) -> Option<Vec<String>>,
) -> Vec<CompletionCandidate> {
    let typed = match current.rsplit_once('/') {
        None => None,
        Some((head, _)) => match head.parse::<AnyPath>() {
            // `AnyPath` forgives one trailing `/`, so `users//` would pass.
            Ok(path) if !head.ends_with('/') => Some((head, path)),
            Ok(_) | Err(_) => return Vec::new(),
        },
    };
    let parent = typed.as_ref().map(|(_, path)| path);
    let cache = inv.cache();
    let ids = listed(
        inv,
        cache.as_ref(),
        &below_cache_name(parent),
        now,
        |target| fetch(target, parent),
    );
    if matches!(parent, Some(AnyPath::Doc(_))) && !ids.is_empty() {
        remember_groups(cache.as_ref(), &ids, now);
    }
    let documents = matches!(parent, Some(AnyPath::Collection(_)));
    let end = if documents == (kind == PathKind::Collection) {
        "/"
    } else {
        ""
    };
    let paths = ids.into_iter().map(|id| match &typed {
        Some((head, _)) => format!("{head}/{id}{end}"),
        None => format!("{id}{end}"),
    });
    starting_with(paths, current)
}

/// Firestore cannot list the collection ids of every depth, so those seen below documents are kept.
const GROUPS_SEEN: &str = "groups-seen";

fn seen_groups(cache: &Cache, now: SystemTime) -> Vec<String> {
    cache
        .read(GROUPS_SEEN, now)
        .map(Entry::into_items)
        .unwrap_or_default()
}

/// Runs on a cached answer too, so the 10 minutes start again on purpose.
fn remember_groups(cache: Option<&Cache>, ids: &[String], now: SystemTime) {
    let Some(cache) = cache else {
        return;
    };
    let seen = seen_groups(cache, now)
        .into_iter()
        .chain(ids.iter().cloned())
        .unique()
        .collect();
    cache.write(GROUPS_SEEN, now, &Entry::Found(seen));
}

fn group_candidates(
    inv: &Invocation,
    current: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget) -> Option<Vec<String>>,
) -> Vec<CompletionCandidate> {
    // `listed` checks this itself, but the seen list must stay silent too.
    if inv.detached {
        return Vec::new();
    }
    let cache = inv.cache();
    let root = listed(inv, cache.as_ref(), &below_cache_name(None), now, fetch);
    let seen = cache
        .as_ref()
        .map(|cache| seen_groups(cache, now))
        .unwrap_or_default();
    starting_with(root.into_iter().chain(seen).unique(), current)
}

/// zsh hands over the word with the quote it was opened with; the quote is left out of the
/// candidates because the shell matches them against the text inside the quote.
fn field_candidates(
    inv: &Invocation,
    kind: FieldKind,
    current: &str,
    now: SystemTime,
    fetch: impl FnOnce(&DbTarget, &Scope) -> Option<Vec<String>>,
) -> Vec<CompletionCandidate> {
    if inv.detached {
        return Vec::new();
    }
    let word = current.trim_start_matches(['\'', '"']);
    let candidates = match field_position(kind, word) {
        FieldPosition::Literal(candidates) => candidates,
        FieldPosition::Field { kept, typed } => inv
            .target
            .as_ref()
            .zip(inv.scope.as_ref())
            .map(|(target, scope)| {
                cached(inv.cache().as_ref(), &fields_cache_name(scope), now, || {
                    fetch(target, scope)
                })
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|field| names_field(field, typed))
            .map(|field| format!("{kept}{field}"))
            .collect(),
        FieldPosition::Nothing => Vec::new(),
    };
    candidates
        .into_iter()
        .map(CompletionCandidate::new)
        .collect()
}

fn names_field(field: &str, typed: &str) -> bool {
    field.starts_with(typed)
        || FieldPath::from_str(field)
            .is_ok_and(|path| path.segments().iter().join(".").starts_with(typed))
}

fn directions(typed: &str) -> impl Iterator<Item = String> + '_ {
    ["asc", "desc"]
        .into_iter()
        .filter(move |direction| direction.starts_with(typed))
        .map(str::to_owned)
}

#[derive(Debug, PartialEq, Eq)]
enum FieldPosition<'a> {
    Field { kept: &'a str, typed: &'a str },
    Literal(Vec<String>),
    Nothing,
}

const FIELD_BREAKS: &str = "=<>!+-:,";

fn ends_field(c: char) -> bool {
    c.is_whitespace() || FIELD_BREAKS.contains(c)
}

fn field_position(kind: FieldKind, current: &str) -> FieldPosition<'_> {
    let last_comma = unquoted(current, '`')
        .filter(|&(_, c)| c == ',')
        .map(|(i, _)| i)
        .last()
        .filter(|_| kind == FieldKind::Select);
    let (kept, tail) = last_comma
        .and_then(|i| current.split_at_checked(i + 1))
        .unwrap_or(("", current));
    if !unquoted(kept, '`').all(|(_, c)| c == ',' || !ends_field(c)) {
        return FieldPosition::Nothing;
    }
    match (kind, unquoted(tail, '`').find(|&(_, c)| ends_field(c))) {
        (_, None) => FieldPosition::Field { kept, typed: tail },
        (FieldKind::Where, Some((i @ 1.., c))) if c.is_whitespace() => {
            let Some((field, _, rest)) = split_around(tail, i) else {
                return FieldPosition::Nothing;
            };
            let rest = rest.trim_start();
            if rest.contains(char::is_whitespace) {
                return FieldPosition::Nothing;
            }
            FieldPosition::Literal(
                Op::ALL
                    .iter()
                    .map(|op| op.symbol())
                    .filter(|symbol| symbol.starts_with(rest))
                    .map(|symbol| format!("{field} {symbol}"))
                    .collect(),
            )
        }
        (FieldKind::OrderBy, Some((i @ 1.., ':'))) => {
            let Some((field, _, rest)) = split_around(tail, i) else {
                return FieldPosition::Nothing;
            };
            if unquoted(rest, '`').any(|(_, c)| ends_field(c)) {
                return FieldPosition::Nothing;
            }
            FieldPosition::Literal(
                directions(rest)
                    .map(|direction| format!("{field}:{direction}"))
                    .collect(),
            )
        }
        _ => FieldPosition::Nothing,
    }
}

/// The ids one level below `parent`: the root collections, the subcollections of a document, or a
/// sample of the documents of a collection.
fn fetch_below(target: &DbTarget, parent: Option<&AnyPath>) -> Option<Vec<String>> {
    within_deadline(async {
        let fs = grpc::connect(target, CallDeadline::default()).await.ok()?;
        let document = match parent {
            None => None,
            Some(AnyPath::Doc(doc)) => Some(doc),
            Some(AnyPath::Collection(c)) => {
                let limit = Limit::from(SAMPLE_SIZE);
                let docs = fs.list_document_paths(c, limit).await.ok()?;
                return Some(docs.iter().map(|d| d.id().as_str().to_owned()).collect());
            }
        };
        let ids = fs.list_collections(document).await.ok()?;
        Some(ids.iter().map(ToString::to_string).collect())
    })
}

fn fetch_databases(target: &DbTarget) -> Option<Vec<String>> {
    within_deadline(async {
        let fs = grpc::connect_to_project(target, CallDeadline::default())
            .await
            .ok()?;
        let ids = fs.list_databases().await.ok()?;
        Some(ids.iter().map(ToString::to_string).collect())
    })
}

fn fetch_fields(target: &DbTarget, scope: &Scope) -> Option<Vec<String>> {
    let query = Query {
        scope: scope.clone(),
        filters: Vec::new(),
        order: Vec::new(),
        limit: Some(Limit::from(SAMPLE_SIZE)),
        offset: 0,
        select: None,
    };
    within_deadline(async {
        let fs = grpc::connect(target, CallDeadline::default()).await.ok()?;
        let docs = fs.query(&query, None).await.ok()?;
        Some(
            field_names(&docs)
                .iter()
                .map(FieldPath::to_firestore)
                .collect(),
        )
    })
}

/// Private runtime: completion runs before the program's own exists.
fn within_deadline<T>(lookup: impl Future<Output = Option<T>>) -> Option<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let found = runtime
        .block_on(async { tokio::time::timeout(DEADLINE, lookup).await })
        .ok()
        .flatten();
    // Do not wait for stragglers (a DNS lookup, a `gcloud` child) past the deadline.
    runtime.shutdown_background();
    found
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Found(Vec<String>),
    Failed,
}

impl Entry {
    fn into_items(self) -> Vec<String> {
        match self {
            Self::Found(items) => items,
            Self::Failed => Vec::new(),
        }
    }
}

#[derive(Debug)]
struct Cache {
    dir: PathBuf,
    ttl: Duration,
    failure_ttl: Duration,
}

impl Cache {
    fn for_project(base: &Path, project: &ProjectId) -> Self {
        Self {
            dir: base.join("firectl").join(project.as_str()),
            ttl: CACHE_TTL,
            failure_ttl: FAILURE_TTL,
        }
    }

    fn new(base: &Path, target: &DbTarget, emulator: Option<&str>) -> Self {
        let project = Self::for_project(base, &target.project);
        let database = project.dir.join(target.database.as_str());
        Self {
            dir: emulator.map_or(database.clone(), |host| {
                database.join(format!("emulator-{}", escape_name(host)))
            }),
            ..project
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// Entries stamped in the future (clock went backwards, or a damaged file) are not trusted.
    fn read(&self, name: &str, now: SystemTime) -> Option<Entry> {
        let entry: serde_json::Value =
            serde_json::from_slice(&fs::read(self.file(name)).ok()?).ok()?;
        let age = unix_seconds(now).checked_sub(entry.get("written")?.as_u64()?)?;
        if entry.get("failed").and_then(serde_json::Value::as_bool) == Some(true) {
            return (age <= self.failure_ttl.as_secs()).then_some(Entry::Failed);
        }
        (age <= self.ttl.as_secs()).then(|| {
            entry
                .get("items")?
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map(Entry::Found)
        })?
    }

    /// Failing to write is not an error: the cache only saves time.
    fn write(&self, name: &str, now: SystemTime, entry: &Entry) {
        let written = unix_seconds(now);
        let body = match entry {
            Entry::Found(items) => json!({ "written": written, "items": items }),
            Entry::Failed => json!({ "written": written, "failed": true }),
        };
        create_private_dir(&self.dir)
            .and_then(|()| fs::write(self.file(name), body.to_string()))
            .ok();
    }
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn unix_seconds(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn cache_base(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let absolute = |name: &str| env(name).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))
}

/// Injective, so different texts never share a name, and free of `/`, `.`, `-` and `~`, which
/// the names built from it use as separators.
fn escape_name(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The list belongs to the project, so it is a file in the project folder. It cannot clash with a
/// database folder: database ids hold no `.`.
fn databases_cache_name(emulator: Option<&str>) -> String {
    emulator.map_or_else(
        || "databases".to_owned(),
        |host| format!("databases-emulator-{}", escape_name(host)),
    )
}

fn fields_cache_name(scope: &Scope) -> String {
    let part = |text: &dyn ToString| escape_name(&text.to_string());
    match scope {
        Scope::Collection(path) => format!("fields-c-{}", part(path)),
        Scope::Group { id, parent: None } => format!("fields-g-{}", part(id)),
        Scope::Group {
            id,
            parent: Some(parent),
        } => format!("fields-g-{}-{}", part(id), part(parent)),
    }
}

/// A failed lookup is cached too, briefly: asking again on every TAB would cost a full timeout each time.
fn cached(
    cache: Option<&Cache>,
    name: &str,
    now: SystemTime,
    fetch: impl FnOnce() -> Option<Vec<String>>,
) -> Vec<String> {
    cache
        .and_then(|cache| cache.read(name, now))
        .unwrap_or_else(|| {
            let fresh = fetch().map_or(Entry::Failed, Entry::Found);
            if let Some(cache) = cache {
                cache.write(name, now, &fresh);
            }
            fresh
        })
        .into_items()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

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

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn values(candidates: &[CompletionCandidate]) -> Vec<String> {
        candidates
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect()
    }

    fn none() -> Vec<String> {
        Vec::new()
    }

    /// Tests must never reach a real service.
    fn no_collections(_: &DbTarget) -> Option<Vec<String>> {
        None
    }

    fn no_fields(_: &DbTarget, _: &Scope) -> Option<Vec<String>> {
        None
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

    fn cache_in(dir: &Path) -> Cache {
        Cache {
            dir: dir.to_owned(),
            ttl: Duration::from_secs(600),
            failure_ttl: Duration::from_secs(60),
        }
    }

    fn found(items: &[&str]) -> Entry {
        Entry::Found(items.iter().map(|i| (*i).to_owned()).collect())
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn cache_expires_after_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(dir.path());
        cache.write("collections", at(1_000), &found(&["users"]));
        let read = |t| cache.read("collections", at(t));
        assert_eq!(read(1_000), Some(found(&["users"])));
        assert_eq!(read(1_600), Some(found(&["users"])));
        assert_eq!(read(1_601), None);
        assert_eq!(cache.read("other", at(1_000)), None);
    }

    #[test]
    fn cache_entries_stamped_in_the_future_are_stale() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(dir.path());
        cache.write("k", at(5_000), &found(&["a"]));
        assert_eq!(cache.read("k", at(5_000)), Some(found(&["a"])));
        assert_eq!(cache.read("k", at(4_999)), None);
        cache.write("f", at(5_000), &Entry::Failed);
        assert_eq!(cache.read("f", at(1)), None);
    }

    #[test]
    fn cache_survives_missing_dirs_and_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(&dir.path().join("a/b"));
        cache.write("x", at(5), &found(&["1"]));
        assert_eq!(cache.read("x", at(5)), Some(found(&["1"])));
        fs::write(cache.file("x"), "not json").unwrap();
        assert_eq!(cache.read("x", at(5)), None);
        fs::write(cache.file("x"), r#"{"written":5,"items":[1]}"#).unwrap();
        assert_eq!(cache.read("x", at(5)), None);
        let blocked = dir.path().join("file");
        fs::write(&blocked, "").unwrap();
        cache_in(&blocked.join("sub")).write("x", at(5), &found(&[]));
    }

    #[cfg(unix)]
    #[test]
    fn cache_directories_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("firectl/p/d");
        cache_in(&leaf).write("x", at(1), &found(&[]));
        for created in [
            &leaf,
            &dir.path().join("firectl/p"),
            &dir.path().join("firectl"),
        ] {
            let mode = fs::metadata(created).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", created.display());
        }
    }

    #[test]
    fn cache_layout_follows_project_database_and_emulator() {
        let target = DbTarget {
            project: "p".parse().unwrap(),
            database: "(default)".parse().unwrap(),
        };
        let base = Path::new("/c");
        assert_eq!(
            Cache::new(base, &target, None).file("collections"),
            Path::new("/c/firectl/p/(default)/collections.json")
        );
        assert_eq!(
            Cache::new(base, &target, Some("localhost:8080")).file("collections"),
            Path::new("/c/firectl/p/(default)/emulator-localhost%3A8080/collections.json")
        );
    }

    #[test]
    fn cache_names_are_injective() {
        assert_eq!(escape_name("users"), "users");
        assert_eq!(escape_name("a/b~c-d.e f"), "a%2Fb%7Ec%2Dd%2Ee%20f");
        assert_eq!(escape_name("é"), "%C3%A9");
        let scope = |path: &str| Scope::Collection(path.parse().unwrap());
        let group = |id: &str, parent: Option<&str>| Scope::Group {
            parent: parent.map(|p| p.parse().unwrap()),
            id: id.parse().unwrap(),
        };
        let all = [
            scope("users"),
            scope("users/u1/orders"),
            scope("users~u1/x/orders"),
            scope("a-b"),
            scope("a/b/c"),
            group("orders", None),
            group("orders", Some("users/u1")),
            group("orders-users", None),
            group("a", Some("b/c")),
            group("a-b", Some("c/d")),
        ];
        let names = all.iter().map(fields_cache_name).collect_vec();
        assert_eq!(names.iter().unique().count(), all.len(), "{names:?}");
        assert_eq!(names[0], "fields-c-users");
        assert_eq!(names[1], "fields-c-users%2Fu1%2Forders");
        assert_eq!(names[5], "fields-g-orders");
        assert_eq!(names[6], "fields-g-orders-users%2Fu1");
        assert!(names.iter().all(|n| !n.contains('/')));
    }

    #[test]
    fn cached_fetches_once_and_caches_what_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(dir.path());
        let calls = Cell::new(0);
        let calls = &calls;
        let fetch = |result: Option<Vec<String>>| {
            move || {
                calls.set(calls.get() + 1);
                result
            }
        };
        let some = |item: &str| Some(vec![item.to_owned()]);
        assert_eq!(cached(Some(&cache), "k", at(1), fetch(some("a"))), ["a"]);
        assert_eq!(cached(Some(&cache), "k", at(2), fetch(some("b"))), ["a"]);
        assert_eq!(calls.get(), 1);
        assert_eq!(
            cached(Some(&cache), "k", at(5_000), fetch(some("c"))),
            ["c"]
        );
        assert_eq!(cached(None, "k", at(1), fetch(some("d"))), ["d"]);
        assert_eq!(cached(None, "k", at(1), fetch(some("e"))), ["e"]);
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn failed_lookups_are_not_repeated_for_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_in(dir.path());
        let calls = Cell::new(0);
        let fail = || {
            calls.set(calls.get() + 1);
            None
        };
        assert_eq!(cached(Some(&cache), "k", at(1_000), fail), none());
        assert_eq!(calls.get(), 1);
        assert_eq!(cached(Some(&cache), "k", at(1_059), fail), none());
        assert_eq!(cached(Some(&cache), "k", at(1_060), fail), none());
        assert_eq!(calls.get(), 1);
        assert_eq!(cached(Some(&cache), "k", at(1_061), fail), none());
        assert_eq!(calls.get(), 2);
        let ok = || Some(vec!["a".to_owned()]);
        assert_eq!(cached(Some(&cache), "k", at(1_200), ok), ["a"]);
        assert_eq!(cached(Some(&cache), "other", at(1_200), ok), ["a"]);
        assert_eq!(cached(None, "k", at(1_000), fail), none());
        assert_eq!(cached(None, "k", at(1_000), fail), none());
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn cache_base_prefers_absolute_xdg_then_home() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let both = env(&[("XDG_CACHE_HOME", "/x"), ("HOME", "/h")]);
        assert_eq!(cache_base(&both), Some("/x".into()));
        let home = env(&[("XDG_CACHE_HOME", ""), ("HOME", "/h")]);
        assert_eq!(cache_base(&home), Some("/h/.cache".into()));
        let relative = env(&[("XDG_CACHE_HOME", "rel"), ("HOME", "/h")]);
        assert_eq!(cache_base(&relative), Some("/h/.cache".into()));
        assert_eq!(cache_base(&no_env), None);
    }

    #[test]
    fn completer_is_silent_without_project() {
        let inv = Invocation::new(&words("firectl query users --where"), &no_env);
        assert_eq!(inv.target, None);
        assert_eq!(
            values(&collection_candidates(&inv, "", at(0), no_collections)),
            none()
        );
        for kind in [FieldKind::Where, FieldKind::Select] {
            for typed in ["", "na"] {
                assert_eq!(
                    values(&field_candidates(&inv, kind, typed, at(0), no_fields)),
                    none()
                );
            }
        }
        let empty = Invocation::new(&[], &no_env);
        assert_eq!(
            values(&collection_candidates(&empty, "", at(0), no_collections)),
            none()
        );
        let blank = Invocation::new(&words("firectl query"), &|_: &str| Some(String::new()));
        assert_eq!(blank.target, None);
        assert_eq!(blank.emulator, None);
    }

    #[test]
    fn completion_words_drop_the_shell_prefix_and_blank_the_current_word() {
        let typed = |line: &str, index| typed_words(words(line).into_iter(), index);
        let line = |words: &[&str], detached| Typed {
            words: words.iter().map(|w| (*w).to_owned()).collect(),
            detached,
        };
        assert_eq!(
            typed("firectl -- firectl query us --all", Some(2)),
            line(&["firectl", "query", "", "--all"], false)
        );
        assert_eq!(
            typed("firectl -- firectl query", None),
            line(&["firectl", "query"], false)
        );
        assert_eq!(typed("firectl", Some(0)), line(&[], false));
        assert_eq!(
            typed(
                "firectl -- firectl query users --where X --project p",
                Some(4)
            ),
            line(
                &["firectl", "query", "users", "--where", "", "--project", "p"],
                false
            )
        );
    }

    #[test]
    fn bash_split_words_are_rejoined_and_the_split_is_reported() {
        let typed = |line: &str, index| typed_words(words(line).into_iter(), index);
        let split = typed(
            "firectl -- firectl --project = p query users --order-by age : d",
            Some(9),
        );
        assert!(split.detached);
        assert_eq!(
            split.words,
            [
                "firectl",
                "--project=p",
                "query",
                "users",
                "--order-by",
                "age:"
            ]
        );
        assert!(typed("firectl -- firectl --set a = x", Some(4)).detached);
        assert!(!typed("firectl -- firectl query x", Some(2)).detached);
        assert_eq!(
            rejoin_split_words(words("--database = d : x")),
            ["--database=d:x"]
        );
    }

    fn hints(line: &str, env: &[(&'static str, &'static str)]) -> (Option<String>, Option<String>) {
        let env = |name: &str| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        };
        let inv = Invocation::new(&words(line), &env);
        (
            inv.target.map(|t| format!("{}/{}", t.project, t.database)),
            inv.scope.map(|s| match s {
                Scope::Collection(c) => format!("collection {c}"),
                Scope::Group { parent: None, id } => format!("group {id}"),
                Scope::Group {
                    parent: Some(p),
                    id,
                } => format!("group {id} under {p}"),
            }),
        )
    }

    #[test]
    fn invocation_reads_target_and_scope_from_the_typed_words() {
        let some = |t: &str, s: &str| (Some(t.to_owned()), Some(s.to_owned()));
        let target_only = |t: &str| (Some(t.to_owned()), None);
        assert_eq!(
            hints("firectl --project p query users --where", &[]),
            some("p/(default)", "collection users")
        );
        assert_eq!(
            hints("firectl query users --project p --database d --where", &[]),
            some("p/d", "collection users")
        );
        assert_eq!(
            hints("firectl query --project=p --database=d users", &[]),
            some("p/d", "collection users")
        );
        assert_eq!(
            hints(
                "firectl query users --where",
                &[("FIRECTL_PROJECT", "ep"), ("FIRECTL_DATABASE", "ed")]
            ),
            some("ep/ed", "collection users")
        );
        assert_eq!(
            hints(
                "firectl --project p query users --where",
                &[("FIRECTL_PROJECT", "ep")]
            ),
            some("p/(default)", "collection users")
        );
        assert_eq!(
            hints("firectl --project p query --group orders --where", &[]),
            some("p/(default)", "group orders")
        );
        assert_eq!(
            hints("firectl --project p query users/u1 --group orders", &[]),
            some("p/(default)", "group orders under users/u1")
        );
        assert_eq!(
            hints("firectl --project p count users/u1/orders --sum", &[]),
            some("p/(default)", "collection users/u1/orders")
        );
        assert_eq!(
            hints("firectl --project p update users/u1 --set", &[]),
            some("p/(default)", "collection users")
        );
        assert_eq!(
            hints(
                "firectl --project p query --where a --limit zero users",
                &[]
            )
            .1
            .as_deref(),
            Some("collection users")
        );
        assert_eq!(
            hints("firectl --project p query", &[]),
            target_only("p/(default)")
        );
        assert_eq!(
            hints("firectl --project p", &[]),
            target_only("p/(default)")
        );
        assert_eq!(hints("firectl --project Bad query users", &[]).0, None);
    }

    fn position(kind: FieldKind, current: &str) -> Vec<String> {
        match field_position(kind, current) {
            FieldPosition::Field { kept, typed } => vec![format!("field {kept}|{typed}")],
            FieldPosition::Literal(items) => items,
            FieldPosition::Nothing => Vec::new(),
        }
    }

    #[test]
    fn every_kind_completes_a_field_name() {
        for kind in [
            FieldKind::Where,
            FieldKind::OrderBy,
            FieldKind::Select,
            FieldKind::Single,
        ] {
            assert_eq!(position(kind, ""), ["field |"]);
            assert_eq!(position(kind, "na"), ["field |na"]);
            assert_eq!(position(kind, "address.ci"), ["field |address.ci"]);
            assert_eq!(position(kind, "`my fi"), ["field |`my fi"]);
            for past in ["name=", "name=Jo", "tags+=x", "tags-=[a", "age>", " x"] {
                assert_eq!(position(kind, past), none(), "{kind:?} {past}");
            }
        }
    }

    #[test]
    fn only_select_completes_a_comma_list() {
        let select = |s| position(FieldKind::Select, s);
        assert_eq!(select("name,ad"), ["field name,|ad"]);
        assert_eq!(select("`a,b`.c,ad"), ["field `a,b`.c,|ad"]);
        assert_eq!(select("name,"), ["field name,|"]);
        assert_eq!(select("name ,x"), none());
        assert_eq!(select("name:desc,x"), none());
        for kind in [FieldKind::Where, FieldKind::OrderBy, FieldKind::Single] {
            assert_eq!(position(kind, "name,ad"), none(), "{kind:?}");
            assert_eq!(position(kind, "name,"), none(), "{kind:?}");
        }
    }

    #[test]
    fn only_where_offers_operators() {
        let wh = |s| position(FieldKind::Where, s);
        assert_eq!(wh("age ").len(), 10);
        assert_eq!(wh("age >"), ["age >", "age >="]);
        assert_eq!(
            wh("`my field` ar"),
            ["`my field` array-contains", "`my field` array-contains-any"]
        );
        assert_eq!(wh("age not"), ["age not-in"]);
        assert_eq!(wh("age zz"), none());
        for past in [
            "age >= 1",
            r#"n == "a b""#,
            "x in [1,2",
            "age >= [1,2",
            "name ==  ",
            " x",
        ] {
            assert_eq!(wh(past), none(), "{past}");
        }
        for kind in [FieldKind::OrderBy, FieldKind::Select, FieldKind::Single] {
            assert_eq!(position(kind, "age "), none(), "{kind:?}");
            assert_eq!(position(kind, "age >"), none(), "{kind:?}");
        }
    }

    #[test]
    fn only_order_by_offers_directions() {
        let ob = |s| position(FieldKind::OrderBy, s);
        assert_eq!(ob("age:"), ["age:asc", "age:desc"]);
        assert_eq!(ob("age:d"), ["age:desc"]);
        assert_eq!(ob("age:desc"), ["age:desc"]);
        assert_eq!(ob("age:desc:"), none());
        assert_eq!(ob(":d"), none());
        assert_eq!(ob("age "), none());
        for kind in [FieldKind::Where, FieldKind::Select, FieldKind::Single] {
            assert_eq!(position(kind, "age:"), none(), "{kind:?}");
            assert_eq!(position(kind, "age:d"), none(), "{kind:?}");
        }
    }

    #[test]
    fn registration_line_names_the_variable_and_the_shell() {
        assert_eq!(
            registration_line(CompletionShell::Zsh),
            "source <(FIRECTL_COMPLETE=zsh firectl)"
        );
        assert_eq!(
            registration_line(CompletionShell::Bash),
            "source <(FIRECTL_COMPLETE=bash firectl)"
        );
    }

    #[test]
    fn a_leading_shell_quote_is_ignored() {
        let inv = Invocation::new(&words("firectl query users"), &no_env);
        assert_eq!(
            values(&field_candidates(
                &inv,
                FieldKind::Where,
                "'age >",
                at(0),
                no_fields
            )),
            ["age >", "age >="]
        );
        assert_eq!(
            values(&field_candidates(
                &inv,
                FieldKind::OrderBy,
                "\"age:d",
                at(0),
                no_fields
            )),
            ["age:desc"]
        );
    }

    #[test]
    fn after_a_bash_split_nothing_is_offered() {
        let inv = Invocation {
            detached: true,
            ..Invocation::new(&words("firectl --project p query users"), &no_env)
        };
        assert_eq!(
            values(&collection_candidates(&inv, "x", at(0), no_collections)),
            none()
        );
        assert_eq!(
            values(&field_candidates(
                &inv,
                FieldKind::OrderBy,
                "d",
                at(0),
                no_fields
            )),
            none()
        );
    }

    #[test]
    fn the_cursor_word_does_not_hide_later_flags() {
        let typed = typed_words(
            words("firectl -- firectl query users --where X --project p").into_iter(),
            Some(4),
        );
        let inv = Invocation::new(&typed.words, &no_env);
        assert_eq!(
            inv.target.map(|t| t.project.to_string()),
            Some("p".to_owned())
        );
    }

    #[test]
    fn a_lookup_that_finishes_in_time_is_returned() {
        assert_eq!(
            within_deadline(async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                Some(1)
            }),
            Some(1)
        );
        assert_eq!(within_deadline(async { None::<u8> }), None);
    }

    #[test]
    fn literal_candidates_need_no_database() {
        let inv = Invocation::new(&words("firectl query users"), &no_env);
        assert_eq!(
            values(&field_candidates(
                &inv,
                FieldKind::OrderBy,
                "age:",
                at(0),
                no_fields
            )),
            ["age:asc", "age:desc"]
        );
    }

    fn seeded(dir: &Path, fields: &[&str], emulator: Option<&str>) -> Invocation {
        let env = |name: &str| match name {
            "XDG_CACHE_HOME" => Some(dir.display().to_string()),
            "FIRESTORE_EMULATOR_HOST" => emulator.map(str::to_owned),
            _ => None,
        };
        let inv = Invocation::new(&words("firectl --project p query users"), &env);
        let scope = inv.scope.clone().unwrap();
        inv.cache()
            .unwrap()
            .write(&fields_cache_name(&scope), at(100), &found(fields));
        inv
    }

    #[test]
    fn cached_fields_are_filtered_by_what_was_typed() {
        let dir = tempfile::tempdir().unwrap();
        let inv = seeded(
            dir.path(),
            &["address", "address.city", "name", "`my-field`"],
            None,
        );
        // Everything is in the cache: a lookup (which could reach a real service) is a bug.
        let lookups = Cell::new(0);
        let fields = |_: &DbTarget, _: &Scope| {
            lookups.set(lookups.get() + 1);
            None
        };
        let candidates =
            |kind, typed| values(&field_candidates(&inv, kind, typed, at(200), fields));
        assert_eq!(
            candidates(FieldKind::Single, ""),
            ["address", "address.city", "name", "`my-field`"]
        );
        assert_eq!(
            candidates(FieldKind::Single, "addr"),
            ["address", "address.city"]
        );
        assert_eq!(candidates(FieldKind::Single, "address.c"), ["address.city"]);
        assert_eq!(
            candidates(FieldKind::Select, "name,ad"),
            ["name,address", "name,address.city"]
        );
        assert_eq!(candidates(FieldKind::Where, "zzz"), none());
        assert_eq!(candidates(FieldKind::Single, "my"), ["`my-field`"]);
        assert_eq!(candidates(FieldKind::Single, "`my"), ["`my-field`"]);
        assert_eq!(lookups.get(), 0);
    }

    #[test]
    fn a_cache_miss_looks_up_once_with_the_typed_database_and_collection() {
        let dir = tempfile::tempdir().unwrap();
        let env = |name: &str| (name == "XDG_CACHE_HOME").then(|| dir.path().display().to_string());
        let inv = Invocation::new(&words("firectl --project p --database d query users"), &env);
        let seen = std::cell::RefCell::new(Vec::new());
        let fields = |target: &DbTarget, scope: &Scope| {
            seen.borrow_mut()
                .push(format!("{}/{} {scope:?}", target.project, target.database));
            Some(vec!["a".to_owned()])
        };
        let ask = || {
            values(&field_candidates(
                &inv,
                FieldKind::Single,
                "",
                at(5),
                fields,
            ))
        };
        assert_eq!(ask(), ["a"]);
        assert_eq!(ask(), ["a"]);
        assert_eq!(seen.borrow().len(), 1);
        assert!(seen.borrow()[0].starts_with("p/d "), "{:?}", seen.borrow());
    }

    #[test]
    fn emulator_data_is_cached_apart() {
        let dir = tempfile::tempdir().unwrap();
        let inv = seeded(dir.path(), &["only_in_emulator"], Some("localhost:8080"));
        let scope = inv.scope.clone().unwrap();
        let name = fields_cache_name(&scope);
        assert_eq!(
            inv.cache().unwrap().read(&name, at(200)),
            Some(found(&["only_in_emulator"]))
        );
        let root = dir.path().display().to_string();
        let in_dir = |emulator: Option<&'static str>| {
            let root = root.clone();
            let env = move |var: &str| match var {
                "XDG_CACHE_HOME" => Some(root.clone()),
                "FIRESTORE_EMULATOR_HOST" => emulator.map(str::to_owned),
                _ => None,
            };
            Invocation::new(&words("firectl --project p query users"), &env)
                .cache()
                .unwrap()
        };
        for other in [None, Some("localhost:9090"), Some("localhost:80801")] {
            let cache = in_dir(other);
            assert_ne!(cache.dir, inv.cache().unwrap().dir);
            assert_eq!(cache.read(&name, at(200)), None, "{other:?}");
        }
        assert_eq!(
            in_dir(Some("localhost:8080")).read(&name, at(200)),
            Some(found(&["only_in_emulator"]))
        );
    }

    #[test]
    fn database_candidates_come_from_the_project_cache() {
        let dir = tempfile::tempdir().unwrap();
        let invocation = |line: &str, database: Option<&'static str>| {
            let env = |name: &str| match name {
                "XDG_CACHE_HOME" => Some(dir.path().display().to_string()),
                "FIRECTL_DATABASE" => database.map(str::to_owned),
                _ => None,
            };
            Invocation::new(&words(line), &env)
        };
        let inv = invocation("firectl --project p query users", None);
        let all = ["(default)", "jobs-db", "logs"];
        inv.project_cache()
            .unwrap()
            .write(&databases_cache_name(None), at(100), &found(&all));
        // Everything is in the cache: a lookup (which could reach a real service) is a bug.
        let lookups = Cell::new(0);
        let offered = |inv: &Invocation, typed| {
            values(&database_candidates(inv, typed, at(200), |_| {
                lookups.set(lookups.get() + 1);
                None
            }))
        };
        assert_eq!(offered(&inv, ""), all);
        assert_eq!(offered(&inv, "jo"), ["jobs-db"]);
        for other in [
            invocation("firectl --project p --database logs query users", None),
            invocation("firectl --project p query users", Some("logs")),
        ] {
            assert_eq!(offered(&other, ""), all);
        }
        let detached = Invocation {
            detached: true,
            ..invocation("firectl --project p query users", None)
        };
        assert_eq!(offered(&detached, ""), none());
        assert_eq!(
            offered(&invocation("firectl query users", None), ""),
            none()
        );
        assert_eq!(lookups.get(), 0);
    }

    fn invocation_in(dir: &Path, line: &str) -> Invocation {
        let env = |name: &str| (name == "XDG_CACHE_HOME").then(|| dir.display().to_string());
        Invocation::new(&words(line), &env)
    }

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn path_cache_names_are_apart() {
        let path = |p: &str| p.parse::<AnyPath>().unwrap();
        let name = |p: &str| below_cache_name(Some(&path(p)));
        assert_eq!(below_cache_name(None), "collections");
        assert_eq!(name("users/u1"), "collections-d-users%2Fu1");
        assert_eq!(name("users"), "docs-c-users");
        let parents = [
            "users",
            "users/u1",
            "users/u1/orders",
            "users/u1/orders/o1",
            "a-b",
            "a/b/c",
        ]
        .map(path);
        let fields = parents.iter().filter_map(|parent| match parent {
            AnyPath::Collection(c) => Some(fields_cache_name(&Scope::Collection(c.clone()))),
            AnyPath::Doc(_) => None,
        });
        let names = parents
            .iter()
            .map(|parent| below_cache_name(Some(parent)))
            .chain([below_cache_name(None), "groups-seen".to_owned()])
            .chain(fields)
            .collect_vec();
        assert_eq!(names.iter().unique().count(), names.len(), "{names:?}");
    }

    #[test]
    fn paths_complete_one_level_below_what_was_typed() {
        let dir = tempfile::tempdir().unwrap();
        let inv = invocation_in(dir.path(), "firectl --project p get");
        let cache = inv.cache().unwrap();
        cache.write("collections", at(100), &found(&["users", "shops"]));
        cache.write("docs-c-users", at(100), &found(&["u1", "u2"]));
        cache.write(
            "collections-d-users%2Fu1",
            at(100),
            &found(&["orders", "notes"]),
        );
        // Everything is in the cache or names no path: a lookup is a bug.
        let lookups = Cell::new(0);
        let offered = |inv: &Invocation, kind, typed| {
            values(&path_candidates(inv, kind, typed, at(200), |_, _| {
                lookups.set(lookups.get() + 1);
                None
            }))
        };
        let document = |typed| offered(&inv, PathKind::Document, typed);
        assert_eq!(document(""), ["users/", "shops/"]);
        assert_eq!(document("us"), ["users/"]);
        assert_eq!(document("users/"), ["users/u1", "users/u2"]);
        assert_eq!(document("users/u"), ["users/u1", "users/u2"]);
        assert_eq!(document("users/u2"), ["users/u2"]);
        assert_eq!(
            document("users/u1/"),
            ["users/u1/orders/", "users/u1/notes/"]
        );
        assert_eq!(document("users/u1/n"), ["users/u1/notes/"]);
        assert_eq!(document("/users/"), ["/users/u1", "/users/u2"]);
        let collection = |typed| offered(&inv, PathKind::Collection, typed);
        assert_eq!(collection("us"), ["users"]);
        assert_eq!(collection("users/"), ["users/u1/", "users/u2/"]);
        assert_eq!(
            collection("users/u1/"),
            ["users/u1/orders", "users/u1/notes"]
        );
        for typed in ["users//", "__x__/", "/us"] {
            assert_eq!(document(typed), none(), "{typed}");
        }
        let detached = Invocation {
            detached: true,
            ..invocation_in(dir.path(), "firectl --project p get")
        };
        let no_project = invocation_in(dir.path(), "firectl get");
        for other in [detached, no_project] {
            assert_eq!(offered(&other, PathKind::Document, "users/"), none());
        }
        assert_eq!(lookups.get(), 0);
    }

    #[test]
    fn a_path_cache_miss_looks_up_below_the_typed_parent() {
        let dir = tempfile::tempdir().unwrap();
        let inv = invocation_in(dir.path(), "firectl --project p --database d get");
        let seen = std::cell::RefCell::new(Vec::new());
        for typed in ["users/u1/o", "users/u1/o", "users/", ""] {
            path_candidates(&inv, PathKind::Document, typed, at(5), |target, parent| {
                let parent = parent.map_or_else(|| "root".to_owned(), ToString::to_string);
                seen.borrow_mut()
                    .push(format!("{}/{} {parent}", target.project, target.database));
                Some(vec!["x".to_owned()])
            });
        }
        assert_eq!(*seen.borrow(), ["p/d users/u1", "p/d users", "p/d root"]);
    }

    #[test]
    fn groups_seen_below_documents_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        let inv = invocation_in(dir.path(), "firectl --project p query");
        inv.cache()
            .unwrap()
            .write("collections", at(100), &found(&["orders", "shops"]));
        // The groups offered, and how often they were looked up.
        let groups = |inv: &Invocation, typed, secs, answer: Option<&[&str]>| {
            let lookups = Cell::new(0);
            let offered = values(&group_candidates(inv, typed, at(secs), |_| {
                lookups.set(lookups.get() + 1);
                answer.map(owned)
            }));
            (offered, lookups.get())
        };
        assert_eq!(
            groups(&inv, "", 200, None),
            (owned(&["orders", "shops"]), 0)
        );

        let below = Cell::new(0);
        path_candidates(&inv, PathKind::Collection, "shops/s1/", at(200), |_, _| {
            below.set(below.get() + 1);
            Some(owned(&["stalls", "orders"]))
        });
        assert_eq!(below.get(), 1);
        assert_eq!(
            groups(&inv, "", 300, None),
            (owned(&["orders", "shops", "stalls"]), 0)
        );
        assert_eq!(groups(&inv, "st", 300, None), (owned(&["stalls"]), 0));
        // After a bash split nothing is offered, the seen list included.
        let detached = Invocation {
            detached: true,
            ..invocation_in(dir.path(), "firectl --project p query")
        };
        assert_eq!(groups(&detached, "", 300, None), (none(), 0));

        let other = invocation_in(dir.path(), "firectl --project p --database other query");
        assert_eq!(groups(&other, "", 300, None), (none(), 1));

        assert_eq!(
            groups(&inv, "", 200 + 601, Some(&["orders", "shops"])),
            (owned(&["orders", "shops"]), 1)
        );
    }

    #[test]
    fn database_lookups_are_cached_per_project() {
        let project = "p".parse().unwrap();
        let file = |emulator| {
            Cache::for_project(Path::new("/c"), &project).file(&databases_cache_name(emulator))
        };
        assert_eq!(file(None), Path::new("/c/firectl/p/databases.json"));
        assert_eq!(
            file(Some("localhost:8080")),
            Path::new("/c/firectl/p/databases-emulator-localhost%3A8080.json")
        );

        let dir = tempfile::tempdir().unwrap();
        let env = |name: &str| (name == "XDG_CACHE_HOME").then(|| dir.path().display().to_string());
        let inv = Invocation::new(&words("firectl --project p query users"), &env);
        let seen = std::cell::RefCell::new(Vec::new());
        let ask = |now| {
            values(&database_candidates(&inv, "", at(now), |target| {
                seen.borrow_mut().push(target.project.to_string());
                Some(vec!["jobs-db".to_owned()])
            }))
        };
        assert_eq!(ask(5), ["jobs-db"]);
        assert_eq!(ask(500), ["jobs-db"]);
        assert_eq!(*seen.borrow(), ["p"]);
    }
}
