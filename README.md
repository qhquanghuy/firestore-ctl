# firectl

[![CI](https://github.com/qhquanghuy/firestore-ctl/actions/workflows/ci.yml/badge.svg)](https://github.com/qhquanghuy/firestore-ctl/actions/workflows/ci.yml)
![coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/qhquanghuy/firestore-ctl/badges/coverage.json)

`firectl` queries Google Cloud Firestore from the command line: read documents, run
queries and counts, list collections and indexes, and (only where you allow it) write.
It is built to be driven by scripts and coding agents as well as people, so output is
JSON, one value per line by default, and writes are off unless you opt a database in.

Run `firectl --help` for the value syntax, field quoting, typed JSON tags and exit codes;
`firectl <command> --help` for one command.

## Install

### Prebuilt binary (Linux x86_64)

Each [release](https://github.com/qhquanghuy/firestore-ctl/releases) has a statically linked
binary that runs on any x86_64 Linux, with or without Nix. Download the archive and its
`.sha256`, verify, and put `firectl` on your PATH:

```sh
version=X.Y.Z   # a version from the releases page
base=https://github.com/qhquanghuy/firestore-ctl/releases/download/v$version
curl -fLO $base/firectl-$version-x86_64-unknown-linux-musl.tar.gz
curl -fLO $base/firectl-$version-x86_64-unknown-linux-musl.tar.gz.sha256
sha256sum -c firectl-$version-x86_64-unknown-linux-musl.tar.gz.sha256
tar -xzf firectl-$version-x86_64-unknown-linux-musl.tar.gz
install -m 0755 firectl-$version-x86_64-unknown-linux-musl/firectl ~/.local/bin/
```

### Nix

```sh
nix build                 # ./result/bin/firectl
nix develop               # dev shell: rust toolchain, cargo-nextest, firebase-tools, jdk
nix flake check           # fmt, clippy (all warnings fatal), rustdoc, tests
```

To put `firectl` on your PATH, add the flake to your NixOS or home-manager config:

```nix
# flake.nix inputs
inputs.firectl.url = "github:qhquanghuy/firestore-ctl";

# home-manager (or environment.systemPackages on NixOS)
home.packages = [ inputs.firectl.packages.${pkgs.system}.default ];
```

## Connecting

Every command needs a project; the database defaults to `(default)`.

| Flag | Environment | Default |
| --- | --- | --- |
| `--project <id>` | `FIRECTL_PROJECT` | none (required) |
| `--database <id>` | `FIRECTL_DATABASE` | `(default)` |
| `--timeout <duration>` | `FIRECTL_TIMEOUT` | `60s` |

Flags win over environment variables.

Authentication:

1. Application Default Credentials, if present (`GOOGLE_APPLICATION_CREDENTIALS`, the
   login from `gcloud auth application-default login`, or a Google-hosted environment).
   If ADC is present but fails (expired login, unreachable token endpoint), that failure
   is reported; `firectl` never falls back to another identity.
2. Only when there is no ADC source at all, a token from `gcloud auth print-access-token`.

If `FIRESTORE_EMULATOR_HOST` is set, it takes precedence: requests go to that emulator with
no Google credentials (project ids like `demo-foo` need no login). A bare `host:port` is
contacted over plain HTTP; a value with a scheme (`https://...`) is used as given.

Not logged in or expired credentials exit with code 8 and say how to log in.

## Write safety

`set`, `update` and `delete` only work on databases you list in `FIRECTL_WRITABLE`. Unset or
empty means read-only; a write then fails with exit code 6.
This is a guardrail against unintended writes by scripts and agents, not a security
boundary: whoever controls the environment can set the variable. Set it yourself, per
session or per database, rather than in a shared profile. It is not mentioned in `--help`.

```sh
export FIRECTL_WRITABLE='my-project/(default),my-project/staging-db'
```

Prefer exact `project/database` entries. A bare database name matches that database in EVERY
project you can reach, which is rarely what you mean.

- A comma-separated list of `project/database` (exactly that one) or `database` (that
  database in any project).
- The default database must be written `project/(default)`; a bare `(default)` is rejected
  because it would match every project's default database.
- No wildcards.
- A malformed value fails writes (exit 1) and leaves reads working.

## Agents

`firectl --skill` prints a guide for coding agents: how to read cheaply, what the exit codes
ask for, and how to prepare a write. It is the [`SKILL.md`](SKILL.md) of this repository, built
into the binary, so it matches the installed version. `--help` points to it. Tell an agent:
"run `firectl --skill` before using firectl".

The Nix package installs the same file at `share/firectl/SKILL.md`. For Claude Code with
home-manager:

```nix
home.file.".claude/skills/firectl/SKILL.md".source =
  "${inputs.firectl.packages.${pkgs.stdenv.hostPlatform.system}.default}/share/firectl/SKILL.md";
```

For other agents, add one line to `AGENTS.md`:

```markdown
- firectl: Firestore from the shell. Run `firectl --skill` before first use.
```

### Safe use

- IAM is the boundary. Give the agent read-only credentials (`roles/datastore.viewer`), through
  `GOOGLE_APPLICATION_CREDENTIALS` or impersonation.
- Keep `FIRECTL_WRITABLE` unset where agents touch production.
- Claude Code: put `"Bash(firectl set:*)"`, `"Bash(firectl update:*)"` and
  `"Bash(firectl delete:*)"` on `permissions.ask`. These rules match by prefix, so a command with
  flags before the verb, such as the command a preview prints, is not matched. They are a
  reminder, not a boundary: the human runs the printed command.
- Enable point-in-time recovery on the database, so the data from before a bad write can be
  recovered.
- The workflow: the agent prepares a write with `--dry-run`; the human reads it and runs the
  printed command.
- Documents can carry prompt injection: text written to steer an agent.
- Every document the agent reads goes into its context.

## Commands

```sh
# Read
firectl get users/u1
firectl query users --where 'age >= 18' --where 'city == "New York"' --order-by age:desc --limit 20
firectl query users --select name,address.city --offset 40
firectl query users --all                        # every document, page by page (default: 100 documents)
firectl query users --all --start-after users/u123   # resume after the last document a scan printed
firectl query --group orders --where 'total > 100'     # every collection named "orders", any depth
firectl query --group orders shops/s1            # only below one document
firectl count users --where 'active == true' --sum balance --avg age   # sum/avg skip non-numbers; count includes them
firectl describe users --sample 500            # types and presence of each field, from the first 500 documents by id
firectl collections                              # root collections
firectl collections users/u1                     # subcollections of a document
firectl indexes orders                           # composite indexes of a collection id
firectl databases                                # database ids of the project

# Write (need FIRECTL_WRITABLE)
firectl set users/u1 --data '{"name": "Ann", "age": 30}'     # create; exit 4 if it exists
firectl set users/u1 --data @user.json --overwrite           # replace
firectl set users/u1 --data '{"age": 31}' --merge            # merge fields, create if missing
echo '{"name": "Ann"}' | firectl set users/u1 --data - --overwrite
firectl update users/u1 --set age=31 --set 'tags+=[vip, new]' --set 'old-=1' --set address.city=\"Oslo\"
firectl delete users/u1                          # exit 3 if it does not exist
firectl update users/u1 --set plan=pro --dry-run      # preview: changes, outcome, and the command to apply; no write access needed

# Shell completion
firectl completions zsh                          # prints the line to add to your rc file
```

`--where` takes a whole filter as one shell argument and repeats for AND. Operators:
`== != < <= > >= in not-in array-contains array-contains-any`.

### Value syntax

In `--where`, `--set` and lists: `null`, `true`, `false`, numbers (`18`, `-3`, `1.5`),
`"quoted text"` (escapes `\"` and `\\` only), `ts:2026-01-05T10:00:00Z`,
`ref:users/u1`, lists `[a, "b c", 3]`. Anything else is a string; numbers with leading
zeros (`007`) stay strings; quote a value to force a string (`"18"`). The one exception is
`--set`: an unquoted value starting with `{` is a usage error (exit 2), because `--set`
cannot write a map; see below.

Dots separate nested fields (`address.city`). A name with spaces or punctuation is
wrapped in backticks: `` `my-field` ``, `` `a b`.c ``.

### Updating fields

`update --set` takes `field=value` (set), `field+=v` and `field-=v`. These are **array
union** and **array remove**, not numeric increment or decrement. `+=` adds the value (or
each element of a list) if absent; `-=` removes every occurrence. Each field may be changed
once per update.

`--set` cannot write a map, so an unquoted value starting with `{` is rejected (exit 2). Set
nested fields one by one (`--set 'profile.x=1'`), or quote the whole op to store the text
(`--set 'note="{\"x\":1}"'`). `--where` still compares such a value as a string.

If the field is not an array (or is missing), `+=` and `-=` do not fail: they replace it with
an array holding the given values (`-=` leaves an empty array). Check the field first when
that would lose data.

### Typed JSON

`get`, `query` and `set --data` use `{"_path": ..., "_updateTime": ..., "data": {...}}`
and tag values JSON cannot express:

| Tag | Meaning |
| --- | --- |
| `{"$ts": "2026-01-05T10:00:00.123456Z"}` | timestamp |
| `{"$ref": "users/u1"}` | document reference in this database |
| `{"$ref": "projects/P/databases/D/documents/users/u1"}` | reference into another database or project (its full resource name; written back verbatim) |
| `{"$double": 1.5}` | double (`"NaN"`, `"Infinity"` as strings); a bare JSON integer is an integer |
| `{"$bytes": "aGk="}` | bytes, standard base64 with padding |
| `{"$geo": {"lat": 1.5, "lng": -2.0}}` | geo point |
| `{"$map": {...}}` | escape: a map whose only key starts with `$` |

`set --data` takes a bare object of fields (`{"name": "Ann"}`) or a whole document as
`get` prints it, which can be fed straight back to `set --overwrite --data -` (its `_path`
must match the target). A whole document is recognised by a `_path`, `_updateTime`,
`_plain` or `_select` key, and its fields must then sit inside `data`; any other object
is bare field data, so `{"data": {...}}` alone is a document with one field named `data`.
With `--merge`, nested maps are merged field by field: only the
fields you give are changed, siblings (including inside nested maps) are kept. Without
`--merge`, `--overwrite` replaces the whole document. Firestore stores timestamps with
microsecond precision.

Two kinds of output are lossy, so they are marked and `set` refuses to write them back:

- `--plain` prints untagged JSON for humans and `jq` and adds `"_plain": true` to every
  document. `set --data` rejects any input carrying it (exit 2): a timestamp
  would be written back as a string.
- `query --select a,b` documents carry `"_select": ["a", "b"]` and hold only those fields.
  `set --overwrite` (and a plain create) reject them (exit 2): they would drop every other
  field. `set --merge` accepts them and changes only the selected fields; `_select`
  itself is never stored.

The `_plain` and `_select` keys are markers: an object with one is a whole document, so
its fields must sit inside `data` (a marker next to flat fields is an error, exit 2); to
store a field with one of those names, use the full-document form and put it inside `data`.

### Indexes

`firectl indexes` lists composite indexes through the Firestore Admin API, so it needs credentials
with the `datastore.indexes.list` permission, and it is not supported by the emulator.

When a query fails for want of an index (exit 7), the error shows the `gcloud` command for a
composite index and the console link. A collection-group query that needs only a single-field
index gets a description and the console link but no command: `gcloud firestore indexes
fields update --index` replaces all of a field's indexes, so it is not suggested. `count`
with `--sum` or `--avg` gets the console link only.

### Output

jsonl by default: one compact JSON value per line, on a terminal and in a pipe. `get` prints
one JSON document instead, indented on a terminal and compact in a pipe (`--pretty`,
`--compact`), and `--dry-run` a text diff; jsonl is always one line. `--format
table|json|jsonl` picks another format; `--plain` drops the type tags. Writes print
`{"_path", "_updateTime"}`; deletes print `{"_path", "deleted": true}`.

Scripts that read the old single array add `--format json`: `firectl query users --format json`,
or `firectl query users | jq -s .`. An empty result prints nothing in jsonl (zero records, zero
lines); `jq -s .` still gives `[]`.

`query --all` prints each page as it arrives: jsonl and json hold one page in memory; a table
waits for the end. Closing the reader (`| head`) stops the scan with exit 0. An error after the
first page leaves what was printed (json: an unclosed array) and exits with the error's code.
The pages are separate reads, not one snapshot: a document written while the scan runs can be
missed or seen twice.

A scan that broke partway resumes with `--start-after <the last _path printed>`, on the same query.
It keeps the order of `--order-by` and the filters. A start document that is gone exits 3.

`describe` prints one line per field with counts, e.g.
`{"field":"age","mixed":true,"present":3,"sampled":4,"types":{"int":2,"string":1}}` (keys in
alphabetical order), and says on stderr how it sampled: Firestore has no random sample, so it
reads the first N documents by document id (`--sample`, default 100). `--format table` shows
shares in percent, with that statement as its first line. A field is mixed when it holds two or
more types besides null. `==` and the range filters match only values of their own type, and
integers and doubles count as one type: `n == 1` matches `1` and `1.0`, not `"1"`;
`--where 'n in [1, "1"]'` matches all three. For example,
`firectl describe users | jq -r 'select(.mixed) | .field'` lists the mixed fields.

### Guarded writes

`--if-unchanged-since <_updateTime>` makes a write succeed only if the document is
unchanged since you read it. Pass the `_updateTime` from `get` verbatim (nanoseconds
included). The write exits 5 if the document changed or is missing. It works on `set`
(with `--overwrite` or `--merge`), `update` and `delete`.

`set --overwrite` and `set --merge` guard themselves when `--data` is a whole document
from `get`: its `_updateTime` is used as the guard, so get, edit, set fails with exit 5 if
the document changed meanwhile. Pass `--force` to overwrite anyway, or an explicit
`--if-unchanged-since` to name another time. Bare field data carries no time and is not
guarded.

```sh
t=$(firectl get users/u1 | jq -r ._updateTime)
firectl update users/u1 --set status=\"done\" --if-unchanged-since "$t"
```

### Previewing writes

`--dry-run` on `set`, `update` or `delete` reads the document once and writes nothing. It
prints each changed field (`~` changed, `+` added, `-` removed), whether the write would
succeed, and a command that applies exactly this change:

```console
$ firectl update users/u1 --set plan=pro --set tags+=beta --dry-run
users/u1 (last written 2026-11-20T10:00:00.123456Z)
~ plan: "free" → "pro"
~ tags: ["a"] → ["a","beta"]
would succeed (exit 0). To apply exactly this:
  firectl --project=my-project '--database=(default)' update users/u1 --set plan=pro --set tags+=beta --if-unchanged-since 2026-11-20T10:00:00.123456Z
```

A preview needs no write access, so an agent can prepare a write and a human can run it. The
command names the project and database, and is guarded by the document's `_updateTime`: it
exits 5 if the document changed since the preview. For a document that does not exist yet it
is a create, which exits 4 if one appeared. It is quoted for bash and zsh.

A `set` with about 128 KiB of data or more is too long for one argument, so its command reads
the data from stdin, on the lines that follow it:

```sh
firectl --project=my-project '--database=(default)' set logs/big --data - --overwrite --if-unchanged-since 2026-11-20T10:00:00.123456Z <<'EOF'
{"_path":"logs/big","data":{"text":"..."}}
EOF
```

Paste it into a shell, or run it from a file (`sh apply.sh`). `sh -c "<command>"` does not
work: there the whole command is one argument, with the same limit.

When the write would fail, the preview says why and exits with that code (3, 4 or 5) instead
of printing a command. It cannot foresee what only the write itself meets, such as a missing
write permission.

`--format json` prints one object for scripts, with `_path`, `_updateTime` (`null` without a
document), `changes` (each with `field`, and `before` and `after` where there is one),
`outcome` (`would succeed` or `would fail`), `exit`, and `command` or `error`.

### Limits

`query` returns at most 100 documents unless `--limit N` or `--all`; when it stops at exactly
100 by default, a note on stderr says there may be more (stdout is unchanged). Each page of
`query --all` is one call with its own deadline, of at most 300 documents.

Each Firestore call has a deadline, 60 s by default; `--timeout 5m` or `FIRECTL_TIMEOUT=5m`
changes it (whole seconds or minutes). A call past it fails with
`call exceeded 60s; raise --timeout` and exit 1; the deadline always prints in seconds, so
`--timeout 5m` says `call exceeded 300s`. A write that ran past its deadline may still have
been applied; running it again is safe (a create then exits 4, a guarded write exits 5, an
unguarded delete exits 3), or `get` the document to see. Getting a token and opening the
channel keep fixed limits. There is no overall deadline: use `timeout 10m firectl ...`.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | ok |
| 1 | other error (including a missing database or project, or a call past its deadline) |
| 2 | usage error (bad flag, path, filter, field op or `--data`) |
| 3 | document not found |
| 4 | already exists |
| 5 | precondition failed (changed since `--if-unchanged-since`, or missing) |
| 6 | writes disabled for this database |
| 7 | missing index (the error says which index to create) |
| 8 | authentication or permission failure |

A `--dry-run` that predicts a failure exits with that code.

## Completion

```sh
source <(FIRECTL_COMPLETE=zsh firectl)     # or FIRECTL_COMPLETE=bash; add to ~/.zshrc / ~/.bashrc
```

TAB completes subcommands and flags, database ids for `--database`, and, using the database you are
addressing (`--project`/`FIRECTL_PROJECT`, `--database`/`FIRECTL_DATABASE`), collection and document
paths, collection ids and field names. Database ids are cached per project; listing them needs
permission to list the project's databases (`firectl databases` exits 8 without it).

Wherever a path is typed, `users/<TAB>` offers up to 20 document ids of `users` (a sample, documents
that exist only as parents of subcollections included), and `users/u1/<TAB>` the subcollections of
`users/u1`. `--group` offers the root collection ids and the ones seen below documents while
completing paths: a group that exists only deeper is offered once a path completion has found it
(best effort; Firestore cannot list collection ids at every depth).

Lookups are best effort (no candidates on any failure, 2 second limit) and cached under
`~/.cache/firectl` (`$XDG_CACHE_HOME/firectl`): 10 minutes for answers, 60 seconds for failures, so
an offline shell is not slowed on every keypress. Field names come from sampled documents.

bash limitation: bash splits words at `:` and `=`, so a value typed after one (unquoted
`--order-by age:d`, `--set a=`) gets no completion. Quote it (`--order-by "age:d"`) or use
zsh, which does not split. Names that need quoting are shell-escaped for you.

## Tests

Unit and CLI tests need nothing: `cargo nextest run` (inside `nix develop`). They include property
tests (`proptest`) that check laws such as parse-then-print over generated values.

Coverage is report-only (no gate). `cargo llvm-cov nextest --summary-only --ignore-filename-regex 'src/domain/arb\.rs$'`
prints the table for the tests that run without an emulator. The badge counts the emulator run as well, so
its number is higher than the local one.

The end-to-end suite in `tests/emulator.rs` runs the real binary against the Firestore
emulator. Its tests (all but one, which runs anywhere) are `#[ignore]`d, use their own `demo-` projects, and refuse to run
unless `FIRESTORE_EMULATOR_HOST` is a local address. `firebase.json` configures the
emulator (port 8080). The first run downloads the emulator jar. Each test clears its own
project first, so the suite can be re-run against a running emulator.

The emulator cannot test named databases (it has only `(default)`), index requirements
(it does not enforce composite indexes, so exit 7 is not exercised) or `indexes`.

```sh
nix develop -c firebase emulators:exec --only firestore --project demo-firectl \
  'cargo nextest run --test emulator --run-ignored all'
```

## Releasing

Bump `version` in `Cargo.toml` and commit, then tag and push. Pushing a `v*` tag builds the
static binary and publishes the release; the workflow fails if the tag is not `v` plus the
`Cargo.toml` version.

```sh
git tag vX.Y.Z && git push origin vX.Y.Z
```

## License

MIT, see [LICENSE](LICENSE).
