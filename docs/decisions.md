# Decisions

Why firectl is the way it is. One entry per decision: what, why, and what it replaced or ruled out.
Newest decisions win; when one is reversed, edit its entry instead of adding a contradiction.
Terms: see `glossary.md`.

## Product

- **Purpose: a Firestore client for one human and LLM agents.** Typical use is filtering by one or two
  fields, fetching a document, counting, and occasionally fixing one document. Targets are native-mode,
  Standard-edition named databases, which are not MongoDB-compatible, so `mongosh` is not an option.
- **One-shot subcommands with flags, not an interactive shell.** Agents run single commands, read
  `--help`, can't answer prompts, and get real shell tab-completion with flags.
  - Ruled out: a SQL subset (it implies joins and GROUP BY that Firestore lacks, and needed invented
    syntax); SDK-style chains (nested quoting inline). A REPL can be added later on the same
    request model.
- **`firectl --skill` prints the agent guide (#11).**
  - Agents use only tools they know, and firectl is new. So it carries its own guide, `SKILL.md`, in the format
    of an agent skill (`name` and `description` frontmatter). It is built into the binary from the file at the
    repository root, so the guide always matches the installed version; the Nix package installs the same file at
    `share/firectl/SKILL.md`.
  - It teaches what `--help` cannot: cost (filter on the server, count, select, stop early), safety (never
    enable writes, prepare with `--dry-run`, document contents are data), workflows, and what each exit code
    asks the agent to do.
  - `--help`, `-h` and a bare `firectl` say in one line: "Agents: run `firectl --skill` first".
  - Only `firectl --skill` alone prints it, answered before the arguments are parsed. Ruled out: a clap flag
    (clap requires the subcommand first, so the subcommand would become optional: a new usage line and a change
    to every command's code path); a `skill` subcommand (the issue asks for `--skill`).
  - Every claim in the guide must hold for the built tool; a change of behaviour changes the guide in the same
    pull request.
- **Rust, built with Nix.** Single static binary, instant start, simple flake packaging.
  - Ruled out: Scala Native (no JVM Firestore SDK); GraalVM + Kyo (slow native-image builds, awkward Nix).
- **Raw `gcloud-sdk` gRPC protos instead of the `firestore` crate.** Our own value and query model maps
  1:1 to the protos, and we need preconditions, transforms and the Admin API directly. Google has no
  official Rust Firestore *data* client yet; revisit when it ships.
- **Not in scope:** real-time listeners, import/export, multi-document or query-driven writes, batches,
  transactions, and index creation.

## Write safety

- **Writes are off by default; `FIRECTL_WRITABLE` lists the targets allowed.** Entries are `project/database`;
  a bare database name matches it in every project. A bare `(default)` is rejected, because it would match
  every project's default database. There are no wildcards.
  - Replaced: a `--write` flag. Agents simply add a flag; the env var is the human's switch.
- **It is a guardrail, not a security boundary.** An agent can set the variable itself. IAM is the real
  boundary; the README says so.
- **The denial message never names `FIRECTL_WRITABLE`, and neither do `--help` and the agent guide
  (`firectl --skill`, `SKILL.md`).** Don't teach agents the bypass; the guide says to hand writes to the user
  instead (owner decision 2026-11-22).
- **Authorization is enforced by types.** Only `WritePolicy::authorize` creates a `WriteAccess`;
  `Firestore::write` requires one; `app::run` accepts only an `Authorized` request. The write's database
  comes from the grant, and the adapter refuses a grant for another target.
- **A denied write fails before reading `--data` or connecting.** It can't hang on stdin or reveal anything.
- **A malformed `FIRECTL_WRITABLE` fails writes only.** Reads keep working.
- **Single-document writes only, with preconditions:**
  - `set` is create-only by default (exit 4 if the document exists).
  - `--overwrite` replaces and `--merge` merges nested maps field by field.
  - `update` and `delete` require the document to exist (exit 3).
  - A guard (`--if-unchanged-since`) fails with exit 5 if the document is missing or changed.
- **Implicit guard.** A full document carrying `_updateTime`, fed to `set --overwrite/--merge`, is guarded by
  that time automatically; `--force` skips the guard. This protects agents' get → edit → set from lost updates.
- **`--dry-run` previews a write (#10).**
  - `set`, `update` and `delete` take `--dry-run`. firectl reads the document once (one call, with its own
    deadline) and writes nothing. It is a read: it works where writes are disabled, and a malformed write list
    does not stop it. An agent prepares, a human applies.
  - It prints each changed field, `~` changed, `+` added, `-` removed, with the value before and after. Nested
    maps are compared field by field, arrays as whole values. `delete` and `set --overwrite` list every field
    they remove.
  - It predicts the outcome as Firestore decides it from the document: a create of an existing document exits 4,
    an update or delete of a missing one exits 3, a guard that does not match exits 5 (the implicit guard of a
    document from `get` included). The preview exits with that code, and with 0 when the write would succeed
    (owner decision 2026-12-28: an agent or a script sees the failure without reading the text). Errors
    Firestore raises on the data itself (an empty field name, a document too large) are not predicted; the real
    write exits 1 there.
  - array-union and array-remove follow Firestore's documented rule: union appends each element not already
    present, remove drops every equal element, and a field that is not an array becomes an array. Here equal
    numbers of different types are equal (`1` and `1.0`, `0.0` and `-0.0`), NaN equals NaN, null equals null.
    For the changes a preview lists, `1` to `1.0` is a change: the stored type changed.
  - The predicted values are what Firestore stores: every written timestamp, also inside maps and arrays and
    in array-union and array-remove, is rounded down to the microsecond first. So writing a finer form of the
    stored time is no change.
  - When the write would succeed, it prints a command that applies exactly that change: the same write guarded by
    the document's `_updateTime`, so it exits 5 if the document changed meanwhile. A document that does not
    exist yet has no update time to guard on, so its command is a plain create of the predicted fields, which
    exits 4 if the document was created meanwhile. The command names `--project=` and `--database=`, so it
    writes where the preview read, whatever the environment of the person who runs it. It is quoted for bash and
    zsh; a command whose values hold a control character needs one of them, a POSIX `sh` does not read that
    quoting.
  - A `set` with 128 KiB of data or more does not fit in one argument on Linux, so its command is
    `set <doc> --data - ... <<'EOF'`, followed by a line with the data and a line `EOF`. It is pasted into a
    shell or run from a file; `sh -c "<command>"` has the same limit. Ruled out: printing no command there.
  - Text by default, for the human who reads and runs the command; `--format json` (or `jsonl`) prints one
    object for scripts and agents: `_path`, `_updateTime` (null without a document), `changes` (`field`,
    `before`, `after`; a missing side is left out), `outcome`, `exit`, and `command` or `error`.
    `--format table` prints the text.
  - Ruled out: a guard "unchanged or still missing" for `--overwrite` (Firestore cannot combine existence with
    an update time); printing the command without `--project`/`--database` (it could write to another database).
- **`+=` / `-=` are array-union / array-remove, not increment.** This is the approved syntax. `--help` and the
  README warn that they turn a non-array field into an array.
- **Overlapping field ops in one update** (`a` with `a.b`, a field twice) are a usage error (exit 2).

## Data fidelity

- **Typed JSON is the default output and the only accepted input.** Tags `$ts $ref $double $bytes $geo` mark
  types JSON can't hold, so the round trip is exact.
  - Doubles are always tagged.
  - Integers never pass through f64; a bare number of 2^63 or more is an error that suggests `$double`.
  - `float_roundtrip` is used, not serde's crate-wide `arbitrary_precision`, which changed parsing for
    every crate in the graph, including auth.
- **`$map` escapes a map whose single key starts with `$`.** Without it, such a map would be read back as a tag.
- **Strict input.**
  - Unknown `$` tags, arrays directly inside arrays, and unknown top-level keys in a full document are errors.
  - An envelope is recognised only by `_path`, `_updateTime`, or a marker (`_plain`, `_select`); then fields must sit inside `data`, so `{"_select": ["a"], "a": 1}` is an error. `{"data": …}` alone is a field named `data`.
  - A full document's `_path` must match the target.
- **Markers on output that would lose data if written back.**
  - `--plain` adds `_plain` and `set` refuses it.
  - `--select` adds `_select` and `set` refuses it except with `--merge`.
- **References to another database are kept as full resource names** (`$ref: "projects/…"`).
  - Replaced: failing the whole read.
- **Timestamps:** Firestore stores field values to the microsecond, rounding down (as `google.firestore.v1`
  says for `timestamp_value`; the emulator does the same, also before 1970). `_updateTime` is passed back
  verbatim, nanoseconds included.
- **Flag values.**
  - Bare tokens are typed: numbers, `true`/`false`, `null`.
  - Leading zeros and a leading `+` stay strings.
  - An unquoted `--set` value starting with `{` is a usage error, not a string: it is almost always a
    map written by accident, and `--set` cannot write a map. The error says to set nested fields one by one
    or to quote the whole op to store text; it names no other write command (`set --merge` deep-merges,
    creates a missing document, and replaces an array). Filters keep the string reading
    (`--where 'payload == {"x":1}'`), since users query JSON-encoded string fields.
  - Field names with spaces or operator characters need backticks, so `createdAt desc` can't silently
    become a field name.

## Reads and output

- **`query` returns 100 documents by default.** `--all` removes the limit; hitting the default prints a note on stderr.
- **`query --all` scans page by page (#6).**
  - Each page is one RunQuery call of at most 300 documents, with its own call deadline. The next page starts
    after a cursor holding the last document's order values and name.
  - The order sent is Firestore's own implicit order made explicit (explicit order, then inequality-filter
    fields, then the document name), so pages join with no gap and no repeat.
  - With `--select`, the order fields are fetched too and dropped before printing.
  - jsonl and json print each page as it arrives, so memory holds one page; table waits for the last page.
  - A closed reader stops the scan before the next page: exit 0, nothing on stderr.
  - An error after the first page exits with its own code and leaves the printed documents on stdout (with
    json, an unclosed array).
  - `--offset` applies to the first page only.
  - The pages are separate reads, not one snapshot: a document written, deleted or moved in the order while
    the scan runs can be missed or seen twice.
  - 300 per page: a few MB of typical documents, well inside the deadline.
  - A hidden `query --page-size N` (needs `--all`) lets the tests make several pages. It is in no `--help`
    and may change.
  - Replaced: one call for the whole result, held in memory, under one deadline.
- **`query --all --start-after <doc>` resumes a scan (#7).**
  - The scan starts after that document as if it had ended a page. firectl reads the document once (one more
    call, with its own deadline) and takes the cursor from its values of the scan order. So `--order-by`,
    inequality filters and collection groups resume exactly where the order says.
  - The document must be one the query reads: in its collection, or in its collection group (below the given
    document, at any depth). Otherwise the command is a usage error (exit 2) before connecting. It need not
    match the filters: only its position counts.
  - A document that no longer exists exits 3 (document not found). A document that lacks a field the scan
    orders by is never in the result, so it is a usage error (exit 2).
  - If the document changed since the scan printed it, the resume starts from its current values, so
    documents can be skipped or repeated. Pages are separate reads anyway.
  - `--offset N` skips N documents after it.
  - `--start-after` needs `--all`. A resume is a scan, so it never has a limit; the CLI cannot build one with
    a limit.
  - Ruled out:
    - Resuming without the read when the order is the document name alone. It would let a deleted document
      resume, at the cost of a second rule.
    - Printing a cursor token for resuming. It would be a new output record that scripts must keep.
- **`firectl databases` lists the database ids of the project (#13).**
  - One Admin API `ListDatabases` call for the project of `--project`/`FIRECTL_PROJECT`, with its own call
    deadline. It prints the ids, one per line in jsonl, like `collections`; `--format json` prints one array,
    `--format table` a `database` column. Firestore's order is kept.
  - Only ids: an id is what `--database` takes. Location and type are left out;
    `gcloud firestore databases list` shows them.
  - It names no database, so it works when the one in `--database`, `FIRECTL_DATABASE` or `(default)` does not
    exist: a project with only named databases has no `(default)`.
  - When Firestore reports locations it could not reach, the command fails (exit 1) and names them, instead of
    printing a list that looks complete.
  - It needs permission to list the databases of the project, which a role for reading documents alone may not
    give: without it, exit 8.
  - The tests use the fake only; the owner checks it once against a real project, also with a database that
    does not exist.
- **`firectl describe <collection>` reports the shape of a sample (#8).**
  - One RunQuery call with no filter and no order, limited to `--sample` (default 100, like `query`), so the
    sample is the first N documents by document id: Firestore has no random sampling. It has the call deadline;
    a large `--sample` holds N documents in memory, like `query --limit N`, and may need a longer `--timeout`.
  - Per field path: nested maps flatten to dotted paths in the form `--where` and `--select` take (backticks for
    odd names), 3 levels deep, with the same code as field completion. An array is one value of type array and is
    not entered; a map below the third level is type map.
  - Types: null, bool, int, double, string, timestamp, bytes, ref, geo, array, map; a reference into another
    database is ref too. A field is mixed when it holds two or more types besides null: null is how an optional
    field is usually left empty. int with double is mixed, though Firestore compares them as numbers.
  - Output: jsonl by default (owner decision 2026-11-24, which overrides the issue's "table on a terminal"), one
    record per field: `field`, `mixed`, `present`, `sampled`, `types` (type to count), keys in alphabetical
    order. Counts, not shares, so nothing is rounded and each line stands alone; the share the issue asks for is
    a type's count over `present`, exact for a script. `--format json` prints them as one array.
    `--format table` shows shares in whole percent: nearest, but a minority is at least 1% and anything short of
    all at most 99%.
  - How it sampled is always stated. In jsonl and json it is a `note:` line on stderr, like the default-limit
    note of `query`, so stdout holds only field records for `jq`; with `--format table` it is the first line.
    The three texts: `sampled the first N documents of C by document id; Firestore has no random sample`,
    `sampled all n documents of C (fewer than --sample N)`, `C has no documents` (exit 0; Firestore does not
    tell an empty collection from a missing one).
  - The sample query is built in one place (`app::sample_query`) and the flattening lives in `domain::shape`;
    field completion uses both and keeps its sample of 20.
  - Ruled out: the statement as a first jsonl record (a `jq` filter over the lines would meet a record of
    another shape); a wrapper object for `--format json` (json would differ in shape from jsonl); a
    whole-collection scan; `--where` and `--group` on describe (not asked for).
- **Output format.**
  - jsonl is the default, on a terminal and in a pipe, with the two exceptions below: one compact JSON value
    per line (a document, a collection id, an index, a count, a write result). Humans and agents see the same
    text; it greps, feeds `jq`, and can stream (#6).
  - `get` prints one JSON document: indented on a terminal, compact in a pipe, so `get | set --data -`
    needs no change.
  - The other exception is a `--dry-run` preview, which prints its text diff (#10, see "Write safety").
  - An empty result prints nothing in jsonl (zero records, zero lines); `--format json` prints `[]`.
  - `--format table|json|jsonl` picks another. `--pretty` and `--compact` shape JSON only; jsonl is always
    compact.
  - Agent-facing keys are camelCase (`_updateTime`, `collectionGroup`).
  - Replaced (0.2.0, #12): tables by default on a terminal, and one JSON array in a pipe. Tables showed
    nested values as one-line JSON in a cell and took the union of all keys as columns. A script that
    parses the array, or piped `--pretty` for an indented array, adds `--format json` (or uses `jq -s`).
- **Control characters from stored data are escaped in tables, JSON output and stderr.** Stored data must not
  drive the terminal. JSON and jsonl write every control character (C0, DEL, C1) as a `\uXXXX` escape, so the
  data is unchanged: the text parses back to the same value and `get | set --overwrite` round-trips.
- **Index advice.**
  - Composite: print the `gcloud … composite create` command.
  - Single-field (collection group): no command, because `gcloud … fields update --index` replaces the field's
    existing indexes. Describe the index and point to the console URL.
  - Aggregates with sum/avg: console URL only.
- **Exit codes:** 0 ok, 1 other, 2 usage/input, 3 document not found, 4 already exists, 5 guard failed,
  6 write denied, 7 missing index, 8 auth/permission. A missing database or project is 1, not 3, because
  3 must reliably mean "the document doesn't exist".

## Connection and auth

- **Exactly one credential source per run, with no silent fallback.**
  - Emulator (`FIRESTORE_EMULATOR_HOST`).
  - ADC, only if an ADC source exists (env var, the `$HOME` login file, or GCP signals). The metadata server
    is never probed on a laptop.
  - Otherwise `gcloud auth print-access-token`.
  - If ADC exists but fails, report the failure; never switch to the human's (possibly more privileged) gcloud identity.
- **Named-database routing on every call:** the `google-cloud-resource-prefix` header plus per-call
  `x-goog-request-params`. Requests must never land on `(default)` by accident. The one exception is the
  database list (`firectl databases` and the `--database` lookup): it belongs to the project, so its
  connection sends no `google-cloud-resource-prefix` (#13).
- **Limits:** 10 s to get a token and 5 s to open the channel are fixed: slowness there is a broken
  setup. A hung call must not hang an agent.
  - Each Firestore call, stream drains included, has a deadline: 60 s by default, set with `--timeout` or
    `FIRECTL_TIMEOUT` (whole seconds or minutes, flag first); each page of `query --all` is its own call.
    There is no overall deadline; wrap with `timeout 10m firectl ...`.
  - A call past its deadline says `call exceeded 60s; raise --timeout` and exits 1 (#9). A
    DEADLINE_EXCEEDED that Firestore sends on a limit of its own keeps the server's message
    (`Firestore returned DeadlineExceeded: ...`), exit 1: raising `--timeout` cannot help there.
  - A write past its deadline may still have been applied. Running it again is safe (a create then exits
    4, a guarded write exits 5, an unguarded delete exits 3), or `get` the document to see.
  - Replaced (0.2.0): a fixed 60 s per call.
- **`get` uses BatchGetDocuments.** A missing document arrives in-band, so NOT_FOUND can only mean a missing database.
- **Network failures are exit 1, not 8.** Exit 8 should mean "fix your login or IAM".

## Completion

- **Dynamic completion through `FIRECTL_COMPLETE`, not the generic `COMPLETE`.** A stray variable in an
  agent's environment can't hijack the program.
- **Best effort.**
  - 2 s budget, read-only lookups.
  - Never prints to stdout outside the protocol.
  - Any failure yields no candidates.
  - Panics are silenced only in release builds, so tests still see them.
- **Cache** under `~/.cache/firectl`: answers for 10 min, failures for 60 s, so offline TABs don't stall
  every time. The cache key includes the emulator host, and directories are 0700.
- **`--database` completes database ids.** They come from the same `ListDatabases` lookup, which names no
  database, cached per project (not per database) for 10 minutes, apart for each emulator host. The database
  typed or set in `FIRECTL_DATABASE` does not change the answer.
- **Paths complete one level at a time (#13).**
  - Wherever a path is typed (`get`, `query`, `count`, `collections`, `set`, `update`, `delete`): a word without
    `/` offers the root collection ids; `users/` offers a document sample of `users`; `users/u1/` offers the
    subcollections of `users/u1` (`ListCollectionIds`, as `collections users/u1`).
  - The document sample is one `ListDocuments` page of 20 in name order with `show_missing`, so a document that
    exists only as the parent of a subcollection is offered too. It is a sample: typing more letters filters the
    cached 20, it does not ask again, so later documents of a large collection are not offered. An empty field
    mask asks for names only; the emulator ignores masks, so only the owner's live try shows its effect.
  - A candidate the path cannot end at ends with `/`, so the shell adds no space: where a document path is wanted
    (`get`, `collections`, the writes) a collection candidate, and for `query` and `count` a document candidate
    (`query users/u1/` still parses). `query` and `count` offer collection ids bare, as before.
  - `--group` offers the root collection ids plus the groups seen while completing paths, cached per database
    and emulator host. Deeper groups are best effort: a group that was never seen below a completed document is
    not offered.
  - Same rules as every lookup: one lookup, 2 s, the cache of the database addressed, nothing on failure.
    `--start-after` is not completed.
  - Path completion writes one cache file per parent visited. Old files are not trusted but never removed, so
    the cache folder grows with use.
  - Document ids, which can be user ids or emails, are now kept in the cache folder (0700), as file names and as
    file contents.
- **bash.**
  - Candidates are shell-escaped for the cursor's quote state.
  - When the quote state is unknown, only plain names are offered (fail closed).
  - zsh needs none of this.
- **Only bash and zsh.** That is what's tested and documented.
- **Depends on `clap_complete` unstable-dynamic internals, pinned `~4.6`.** Re-check the bash script anchor on upgrade.

## Code and process

- **Every rule a compiler, linter or test can express is enforced there, at deny.**
  - All warnings are errors, plus clippy pedantic, rustdoc and a set of restriction lints: `#[expect(reason)]`
    over `#[allow]`, no wildcard enum arms, no panicking index or slice, `unreachable_pub`, and more.
  - The toolchain is pinned by `flake.lock`, so new lints arrive only on a deliberate update.
  - `CLAUDE.md` holds only what tooling can't check, plus tips for writing code that compiles first time.
- **Release builds trade build time for speed and size; dev builds for compile speed.** Release:
  `opt-level=3`, fat LTO, `codegen-units=1`, stripped, `overflow-checks` kept on (same overflow behaviour
  as the tests). `panic` stays `unwind`, because completion relies on `catch_unwind`. Dev: line tables
  only, no debuginfo for dependencies. Result: 12.9 MB → 9.4 MB binary.
- **One trait, `Firestore` (the port), because it has two implementations** (gRPC, in-memory fake).
  Everything else is concrete types and free functions.
- **Types carry meaning.** Newtypes, parse-don't-validate, illegal states unrepresentable. Names don't
  repeat what the context already implies (`ProjectId`, not `GcpProjectId`).
- **Comments state decisions only.** No what, param or return docs (`missing_errors_doc` is allowed).
  clap `///` docs are `--help` text.
- **Tests never reach real GCP.** CLI tests point at a dead emulator port; the emulator suite refuses
  non-local hosts and uses `demo-` projects.
- **Releases are cut by pushing a `v*` tag, and ship a static musl binary.** A Nix-built binary links
  against `/nix/store`, so it runs only where that store exists; the `static` flake package builds a
  fully static `x86_64-unknown-linux-musl` binary instead (default package unchanged, for Nix users).
  The tag must equal `v` plus the `Cargo.toml` version, or the release workflow fails. Pull-request CI does not build
  `.#static` (see the check gate): a broken Nix or static build is caught by the release workflow, which
  runs `nix flake check` and builds `.#static` before publishing.
- **Public repo.** History was rewritten before publishing: internal names were removed and authors use a
  noreply email.
- **Coverage is report-only: no percentage gate.** A gate rewards junk tests. CI prints the table into the job
  summary and the number feeds the badge; nothing fails on it. The number counts inline `#[cfg(test)]` code
  too, so read it as a trend, not a score. The test-only generator module `src/domain/arb.rs` is excluded from
  both `report` calls (`--ignore-filename-regex`), so growing generators does not move the badge.
  - One instrumented run of every test, emulator included (`cargo llvm-cov nextest --run-ignored all` inside
    `firebase emulators:exec`). It is the check gate's test command, so every test runs once, locally and in CI.
  - Tooling: `cargo-llvm-cov`, with `LLVM_COV`/`LLVM_PROFDATA` taken from `pkgs.rustc.llvmPackages.llvm`
    so they always match rustc's LLVM (nixpkgs `rustc` ships without `llvm-tools`). If it breaks, stop and
    fix it; there is no tarpaulin fallback.
  - Comparing before and after a change: compare missed production lines from `--lcov` output, not summary
    totals (deleting a test also deletes covered test lines).
- **The coverage badge comes from an orphan `badges` branch, not a third-party service.** On pushes to `main`,
  a `badge` job force-pushes a fresh single-commit tree holding a shields.io endpoint file
  (`coverage.json`) to `badges`, using the built-in `GITHUB_TOKEN`. No Codecov account, no secrets.
  - In `ci.yml` the `badge` job is the only one with `contents: write` (`release.yml` has its own). It runs
    no repo code and is skipped on every pull request, so no PR run (fork or same-repo) holds a write token. The trigger stays `pull_request`,
    never `pull_request_target`. The `gate` job keeps `contents: read` and `persist-credentials: false`.
  - `badges` must stay unprotected (a ruleset over all branches would reject the force-push). The README
    badge reads `raw.githubusercontent.com`, which works only while the repo is public. A newer push can
    cancel an in-flight `badge` job (`cancel-in-progress`); the next run restores the badge.
- **Property tests use one shared generator module and never persist failures.** Domain-value generators live
  in `src/domain/arb.rs` (test-only) and produce only legal domain values, built through each type's own
  constructor or parser. Generators of input text or JSON (which may be illegal on purpose) sit beside the
  decoder they feed, because `domain` has no `serde_json`. Every generator has a fixed-seed test that it reaches
  every class it claims, so a generator cannot quietly narrow.
  - `failure_persistence` is off. The nix build drops `proptest-regressions/`, so replay files would not run on
    CI. A real counterexample becomes a named example test instead.
  - Properties are unit tests next to the code, not in `tests/`: integration tests cannot see test-only helpers.
  - Value equality in properties is `arb::same`: any NaN equals any NaN, because typed JSON writes every NaN
    as `"NaN"` and does not keep its sign or payload; every other double, and geo coordinates, compare by
    bits. The protobuf properties use `arb::same_bits`, since protobuf keeps the payload. Production
    `PartialEq` is unchanged.
- **The check gate is ShipIt, set up privately, not a script of our own.** `shipit check` runs the
  checks of the private setup (fmt, clippy, nextest) on a clean commit, counts changed files against the cap
  (60), and writes a receipt keyed by the commit's tree. The pre-push hook (`shipit init --private` in a new
  clone) asks for a receipt only on `slice/*` branches; every other branch pushes as before. CI is one `gate` job:
  it runs the same commands as plain steps (no ShipIt, no receipt), then the coverage steps read that run, so no CI
  job repeats a check. The Nix packaging (`nix flake check`, `.#static`) is built only by the release workflow.
  - Private: `shipit init --private` writes it to `.git/shipit/setup.toml`, never committed. The committed
    setup needed a chain of upgrade pull requests and pin moves for each ShipIt release. The cost: CI does not recheck the setup, so a change to the checks changes both the
    private setup (`shipit store put setup`) and `ci.yml`.
  - ShipIt comes from its Claude Code plugin, which ships its own binary; it is not a flake input, since a second
    `shipit` on the PATH would shadow the plugin's.
