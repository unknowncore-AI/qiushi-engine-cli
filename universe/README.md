# Universe object repository

The `aros-universe` Rust library and CLI own stable object identities, immutable
content versions, provenance, version-pinned relations and a rebuildable full-text
search projection. Immutable files hold asset bytes; SQLite or PostgreSQL holds identities,
hash/size references, versions, provenance and the derived search projection.
Python does not write the catalog or content store. The authenticated Host adds
an explicit peer directory, bounded catalog queries and exact-version retrieval
over the same repository and bundle exchange. The library itself does not
authenticate callers or scan for other nodes.

## Build and integration

```sh
cargo build --offline --manifest-path universe/Cargo.toml
cargo test --offline --manifest-path universe/Cargo.toml
PYTHONPATH=research/src:contracts/generated/python python3 -m unittest discover -s research/tests -p 'test_knowledge*.py'
```

The standalone binary is `universe/target/debug/aros-universe`. The crate also
builds as the Host's path dependency. It uses the shared `crates/storage`
native driver and transaction contracts; dialect-specific SQL, schema and
migrations remain here. Python transport uses only the standard library.

The CLI accepts one UTF-8 JSON request on stdin and writes one JSON response on
stdout. Invoke `aros-universe --data-dir PATH [--origin ID]`. Success is
`{"ok":true,"result":...}`; failure is
`{"ok":false,"error":{"code":"conflict","message":"..."}}` and exit status 1.
The default origin is generated once in the database; a different explicit
origin for an existing repository is rejected. The caller chooses the data
directory and enforces its user's filesystem and authorization boundaries.

This implementation uses catalog schema 10. Opening schema 9 adds virtual-library
membership rows and rebuilds their collection-parent projection from retained
relations. It does not change content or the full-text index.
Opening schema 8 adds the object-owned
library state table without changing content or rebuilding the search index.
Opening schema 7 restores ordinary
body prefixes from immutable content and rebuilds complete scientific-field
lexical projections. PostgreSQL adds GIN indexes over its complete token arrays;
bounded vectors remain only for ranking. Opening schema 6 rebuilds its bounded
scientific-field cache into a complete field directory with 64 KiB byte chunks,
using retained `material_overview` and `knowledge_synthesis` JSON once. Earlier
catalogs build this same projection.
Opening schema 4 streams retained
collection manifests into a derived membership index and replaces their
technical JSON search body with a bounded path projection. Source files, exact
refs, relations and publication receipts remain unchanged. Schema 3 first
rebuilds its derived CJK search projection; schema 2 first migrates composite
origin/object/version identities. The earlier undeployed schema 1 is rejected.
Upgrade all binaries accessing a catalog together; older binaries reject schema 10.

Opening an existing schema-10 repository only reads the schema/origin and sets
driver options (including SQLite WAL). It does not acquire the Universe catalog
writer lock, rerun domain DDL or sync content directories. Bootstrap and upgrade
recheck the schema under the writer lock, so concurrent callers retain one origin
and cannot observe a partially rebuilt index.

The typed `Request`/`PublishRequest` in `src/lib.rs` describe this private module
interface. Shared product types are maintained at the Host integration boundary.

`library_read` returns the current library owner for a retained exact `ref` under
the existing read visibility. For a representation or passage this is its
visible original; ordinary exact reads still retain the parsed content ref.
`library_update` accepts `scope`, `ref`, `command_id`,
optional `expected_revision`, and any of `state`, `favorite`, `labels`. Updates
require the resolved original's exact owning scope and commit state plus the idempotent command
receipt in one writer transaction. Every object projection includes `library`:
`revision`, `state`, `favorite`, `labels`, `updated_at_ms`. Initial values are
`0`, `active`, `false`, `[]`, `0`. Content publication preserves this state;
archive, trash and restore never create content versions or change refs.

`find`, `discover` and `select` accept `library_filter` before pagination:
`state` is `active`, `archived`, `trashed` or `all`; absent state excludes trash
and retains archived items. `favorite` is optional and `labels` require all
listed values. Parsed candidates select through their visible original's state;
collection members and independent notes, annotations and topics retain their
own identity. Incoming backlinks omit trashed subjects. Exact reads, history
and outgoing provenance remain available. Library metadata does not widen scope
visibility and is not copied into a recipient's catalog by content exchange.

Virtual library collections use `kind=library_collection`. They group retained
objects and do not represent an imported directory/ZIP's immutable inventory.
`library_collection_save` accepts `scope`, `command_id`, optional `base_ref`, and
required `title`, `description`, `parent_ref` (null selects the root). The base
version is the content CAS. Description is versioned once in `metadata.description`;
the virtual collection has an empty body. Parentage is a single versioned
`collection_parent` relation, projected into `library_collection_nodes`. Publishing
checks the parent's actual scope and rejects cycles under the existing writer
transaction, including concurrent opposing moves. Other exact relations and
historical parent versions remain unchanged.

`library_collection_read {scope, ref}` and save return
`{object, parent_ref, member_count, child_count}`. `library_collection_list` returns
`{items, next_cursor}`; absent `parent_ref` lists roots, a supplied parent lists
direct children, and `member_ref` instead lists collections actually containing
that original with each item's `membership` receipt. List accepts the ordinary
read scope, cursor, limit (default 50) and library state/favorite/label filter.
Collection nodes are omitted from default material find/select; an explicit
`kind=library_collection` selects them.

`library_member_update {scope, command_id, collection_ref, member_ref, present,
expected_revision?}` changes one `library_memberships` row and the command receipt
in one transaction. The collection's actual scope owns the relationship; adding a
readable source does not change or copy that source's content, ownership or library
state. Parsed refs resolve to their visible originals. Membership identifies stable
objects across later content versions, while scientific relation refs stay exact.
Removal retains a revisioned tombstone, so stale remove/re-add commands cannot pass
CAS. A fresh, unknown membership has revision 0; callers that do not know a previous
tombstone revision can omit `expected_revision` instead of inferring zero. A source
can belong to many collections; collection nodes themselves use parentage rather
than membership.

The common `library_filter` also accepts `collection_ref` and `include_descendants`
(default false). Find, discovery and semantic candidate selection apply membership
before pagination/grouping, using the same original identity as library actions.
Descendant traversal skips trashed child branches; an explicit retained collection
ref remains readable and no membership is deleted by archive/trash/restore.
Content exchange retains collection objects and relations but does not copy local
membership state. Offline catalog migration preserves the membership rows and
command receipts and rebuilds only the parent projection.

A caller that lost a successful publication response can read the original object
receipt with `{"op":"publication_receipt","command_id":"...","scope":{...}}`.
The scope must equal the publication's owner, including its project. A missing
command returns `null`; later object versions do not change the saved receipt.
This read does not change the command or relax publication replay: submitting
different content under the same command still produces a conflict.

## PostgreSQL and offline migration

SQLite remains the default. Trusted installation code can use:

```rust,ignore
Store::open_with_storage(root, None, &config)?;
let receipt = Store::migrate_sqlite_to_postgres(root, &config)?;
```

Both take the **base** `aros_storage::StoreConfig`; Universe appends
`config.domain("universe")` exactly once. `MigrationReceipt` is public and
serializable. Its fields are `format_version`, `catalog_schema`, `origin`,
`namespace` (including the suffix), `content_root`, `source_sha256`, `rows`
(per-table counts), `last_version_seq` and `verified_content_files`.
`catalog_schema` records the **source** cut's schema. Existing schema-3/4 migration
receipts and source fingerprints remain valid after the destination index upgrade.
The CLI reads `AROS_RESEARCH_STORAGE_JSON` with flattened fields:

```json
{"kind":"postgres","connection_ref":"AROS_DATABASE_URL","tls_mode":"verify-full",
 "tls_ca_file":"/operator/ca.pem","connect_timeout_ms":5000,
 "operation_timeout_ms":30000,"namespace":"aros_deployment_derived_identity"}
```

`connection_ref` names an environment variable, not its secret value.
`tls_mode` is `disable` or `verify-full`; a CA file is optional. Use a UTF-8
database with a Unicode-capable locale for multilingual text search. The
authenticated server derives the base namespace from deployment/user/workspace;
it is not accepted in a Universe request or selected by an agent. Origin remains
the catalog's persistent identity, not the schema name. Host read/exchange and
CLI consumers must use the same account configuration and immutable-file root.

Stop writers in all old/new processes, back up the catalog and content, and run:

```sh
aros-universe migrate-state --data-dir ROOT
```

This explicit offline command accepts a schema-3 through schema-10 SQLite source and PostgreSQL
configuration. Upgrade schema 2 by opening it with the SQLite backend first.
It holds a SQLite source transaction, reads bounded catalog pages, verifies
immutable file size/hash by streaming, and copies settings, content references,
objects, exact version sequences, relations, command receipts and search text
in one PG transaction. Schema-9 sources also copy object library state; schema-10
sources copy virtual collection membership rows. Their command receipts retain
the same identities. Files remain at the same canonical `ROOT/content`;
no file is copied, overwritten or discarded. Existing source/asset refs and
JSON metadata bytes stay unchanged. The original SQLite catalog is retained.

After the destination commit, `ROOT/universe-storage.json` records activation.
A repeated migration verifies the same source fingerprint and returns the
committed receipt, even after new PG publications. A lost commit response or
activation write is recoverable by rerunning the command. A different source,
populated unrelated target, wrong file root, or changed namespace is rejected.
Merely setting PG configuration over an existing SQLite root does not initialize
an empty catalog. Once activated, missing configuration does not fall back to
SQLite; a missing activated PG catalog does not silently bootstrap again.
Upgraded already-open SQLite owners recheck activation before their write
transaction; older binaries must be stopped for the offline migration.

PG writers acquire a namespace-local transaction advisory lock before CAS checks
and sequence allocation. Content capture stays outside that lock. Object heads,
relations, indexes and command receipts commit together; delayed writers cannot
create lower sequence numbers behind a reader's pinned catalog watermark.
Readers do not take this writer lock.

Catalog and history pages project their selected exact-version records in one
database query, including scope checks, metadata, sources and category. A page
does not make a separate PostgreSQL round trip for every material. The owning
query still determines the order and frozen catalog cut; paging does not read
asset bytes or replace historical references with current heads.

`tests/postgres.rs` uses the shared isolated PG fixture with actual `verify-full`
TLS, a UTF-8 database and temporary file roots. It covers migration/reentry,
failure rollback, files/refs/receipts, CLI, native search, scopes, CAS, watermarks
and cross-backend exchange. Run explicitly on a machine with local PG binaries:

```sh
AROS_TEST_PG_BIN=/path/to/postgres/bin \
AROS_TEST_PG_SHARE=/path/to/postgres/share \
cargo test --offline --manifest-path universe/Cargo.toml --test postgres -- --ignored
```

## Python interface

```python
from aros_research.knowledge import UniverseClient

scope = {"user_id": "user", "workspace_id": "workspace"}
client = UniverseClient(data_dir, executable=universe_binary, scope=scope)
ref = client.publish_text(
    scope, "memory", "Current understanding", text,
    sources=[{"step_id": step_id}], object_id="topic-id",
    base_version=None, operation_id="stable-publication-id",
)
page = client.read(ref)
latest = client.history(ref["object_id"], limit=1)["items"][0]["ref"]
original_bytes = client.read_bytes(ref)
```

The client keeps `timeout=120` seconds for reads, queries, receipts and text
publication. File capture through `publish(source_path=...)` uses the separate
`publication_timeout` constructor option: its default `None` lets the capture
finish, while a number sets an explicit deadline in seconds. Publication command
identity and replay receipts are unchanged, including after the source file is
removed.

- `publish(*, command_id, scope=None, kind, title, text=None, source_path=None,
  object_id=None, expected_version=None, metadata=None, sources=(), relations=(),
  media_type=None)` returns the full object record, including `ref`, `revision`,
  `sha256`, `size_bytes`, `index_coverage`, source records and metadata. Exactly one of `text` and
  `source_path` is required. Files are actually read and captured, not merely
  referenced by their mutable paths. Eligible UTF-8 text is indexed completely.
  Binary bodies remain available without
  pretending they were parsed.
- `publish_text(scope, kind, title, text, sources=(), object_id=None,
  base_version=None, *, operation_id)` returns only
  `{origin, object_id, version_id}`. Existing objects require their current
  version as `base_version`/`expected_version`; scope and kind cannot change.
- `read(ref, *, scope=None, offset=0, limit=65536, include_object=True)` returns an `object` record,
  `data_base64`, optional `text`, `offset`, `total_bytes` and `next_offset`.
  Offsets and limits are bytes. A page crossing a UTF-8 boundary has null `text`;
  base64 always preserves the exact bytes. EOF has a null next offset.
  `read_bytes(ref, *, scope=None)` assembles all pages in caller memory and is a
  convenience for small materials. Large-asset consumers should process each
  `read` page and continue with `next_offset`.
  Internal body readers use `include_object=False` to omit `object` and skip
  loading metadata, classifications and collection memberships. Exact versions,
  visibility, source bytes and continuation offsets stay the same. Ordinary reads
  retain the full record by default.
- `read_bytes_many(refs, *, scope=None)` batches up to 100 exact references per
  CLI call. Like `read_bytes`, it requests content only. One query resolves exact
  content locations and reads up to 64 KiB per object; longer bodies retain
  ordinary read cursors. A search page of parsed fragments therefore needs one body-read
  process instead of a process per hit. Scope checks precede content reads.
- `read_ranges([{ref, offset, limit}, ...], *, scope=None, include_object=True)` uses the same native
  `read_batch` operation with independent byte ranges, up to 100 ranges of
  64 KiB each. Returned `items` follow input order, including repeated references
  at different positions. Supply either `ranges` or the existing `refs` plus
  common `offset`/`limit`; scope visibility and exact-scope selection are unchanged.
  Both native read operations accept the same `include_object` selection.
- `changes(*, scope=None, after=0, limit=50, searchable_only=False,
  include_count=True)` pages immutable catalog versions after a saved sequence.
  `searchable_only` selects originals, notes, topics, references, retained
  collection members and source passages before pagination; internal research records do not consume a page.
  The returned `next_after` passes skipped records when the page reaches its
  catalog cut. Background indexers use `include_count=False` to omit the exact
  `remaining` count; user progress views can request it explicitly.
- `find(query="", *, scope=None, kind=None, cursor=None, limit=20)` returns
  `{items, next_cursor, index_coverage}`. Empty query lists current objects; nonempty queries use
  FTS expressions. Nonempty queries rank title matches and focused body matches
  ahead of incidental mentions, with stable sequence tie-breaking. Scores depend
  only on each immutable document and the query, so new imports cannot reorder
  an in-progress page sequence. Previously issued sequence cursors retain their
  old ordering. SQLite retains its full FTS5 syntax.
  Ordinary terms may contain punctuation, such as `2608.10105`, `constructor's`
  or `long-term`; both backends treat these terms literally. PostgreSQL supports
  words, quoted phrases, implicit/explicit `AND`, `OR`, binary `NOT`,
  parentheses, phrase `+` and single-word `*` prefixes. It rejects FTS5 column
  filters, `NEAR`, initial-token filters and multiword phrase-prefixes explicitly.
  CJK characters (Han, kana and Hangul) use canonical Unicode normalization and
  adjacent character tokens in the derived projection. A CJK fragment is an
  ordered phrase, including inside mixed CJK/Latin quotes; a prefix applies only
  to the final token of its word. Original query bytes still identify cursors.
  English tokenization retains each backend's native behavior, so PostgreSQL
  `simple` and SQLite `unicode61` are not byte-identical or semantic search.
  PostgreSQL uses GIN candidate keys bounded to 512 characters and checks exact
  words and phrase order against complete native token arrays before pagination.
  Long words remain distinct even when their candidate keys match. This avoids
  oversized GIN entries and native [vector and position limits](https://www.postgresql.org/docs/14/textsearch-limitations.html)
  (16,383 positions, 256 per lexeme), including repeated characters and long
  indexed bodies, without re-reading objects or re-tokenizing bodies per query.
  Pure prefix candidates require the lossless token check because a GIN array
  index does not perform prefix lookup. Ranking vectors preserve the historical
  scores for projections up to 256 KiB; longer projections use a bounded rank
  preview. A tail-only hit can therefore have a zero body score while remaining
  fully searchable, with sequence order breaking ties.
  Syntax follows [SQLite FTS5](https://www.sqlite.org/fts5.html) and the supported
  [PostgreSQL text-search operators](https://www.postgresql.org/docs/14/textsearch-controls.html).
  Empty-query browsing stays in version-sequence order. Lexical relevance does
  not establish scientific quality. Pagination pins the initial catalog watermark
  and query.
- `history(object_id, *, scope=None, cursor=None, limit=20)` returns
  `{items, next_cursor}` **newest first**. Every item contains `ref`.
  `history(..., limit=1)["items"][0]["ref"]` is the latest version at query time.
- `related(ref, *, scope=None, predicate=None, cursor=None, limit=20)` returns
  the outgoing relations of that exact version, in publication order.
  A relation has `predicate`, `target` (an ObjectRef), optional `conditions` and
  `sources`. A revision supplies the complete replacement relation set; history
  retains previous sets. Remote targets can be recorded but are not fetched.

An explicitly neutral `material_overview` can supply an original's optional
`material_identity` projection (`overview_ref`, title, material type and tags).
Selection follows its exact `derived_from` relation and matching `material_ref`;
metadata must explicitly contain `request_context: null`. Legacy v1 metadata
without that field is neutral only when `context_key` equals the recorded
SHA-256 identity of JSON `null`; an explicit non-null context is never neutral.
Task-specific views and overviews without identity do not supply classification.
Declared original/source types take precedence over the inferred type. Original
title, refs, bytes and metadata remain unchanged, including during exchange.

Category filtering and full-text matching happen in SQL before pagination.
Neutral identity titles and tags enter the overview's existing search row even
when its body exceeds the index prefix. An original can also match that selected
neutral overview's indexed text; `material_identity.overview_ref` identifies the
interpretation used. Same-project neutral understanding takes precedence over
inherited user-wide understanding. A user-wide view of a shared original does
not adopt an arbitrary project's private understanding; exact-scope reads do
not inherit another scope. Queries, counts and page record projections share
the initial cursor watermark, so later understanding revisions do not change
an earlier page's category, identity or search selection. Existing materials
without identity keep their previous behavior; new understanding publishes a
new overview version rather than rewriting the original.

For `material_overview` and `knowledge_synthesis` JSON, full-text indexing selects
scientific strings: overview/request view and section accounts; synthesis
question, summary, finding explanations and their basis. Owner refs, hashes,
planning and repeated stage records are excluded. The strings themselves remain
verbatim, including technical vocabulary or hashes an author discusses. Notes,
topics, external JSON and legacy plain-text interpretations retain their ordinary
body indexing. The derived `search_fields` directory and `search_field_chunks`
retain every selected string with its exact JSON Pointer. The lexical projection
includes every selected field; discovery locates matching text using bounded
windows with query-sized overlap. Body coverage
remains `not_indexed`, with reason
`structured_fields_only` or `invalid_structured_record`; this is not a claim that the original JSON is fully
indexed or scientifically read. Publish, bundle import and schema upgrade use
the same projection; original bytes and exact references are unchanged. A malformed
JSON tail discards all fields staged for that version, so it cannot publish a
partial scientific cache as a valid record. Storage and I/O errors remain errors.

Completed `knowledge_synthesis` records participate in unified discovery and the
`topics` category with their original kind preserved; this does not make them
editable notes/topics. Material overviews remain attached to their originals,
not independent duplicate results. Scientific fields have lexical indexing;
`changes(searchable_only=true)` excludes synthesis by default. Consumers that
read its scientific field projection can opt in with `include_structured=true`.
This enumerates eligible sources; it does not build vector indexes or authorize
embedding the raw JSON.

When `discover` matches a projected field, it returns `excerpt` and
`excerpt_location: {ref, pointer, offset}` for the exact interpretation that
matched at the page cut. `offset` is a UTF-8 byte offset within that JSON string;
`excerpt_start` is its character offset. Ordinary source hits return the same
location with `pointer` omitted; its offset addresses the immutable body. The
internal `search_excerpts` request reads
`locations: [{ref, pointer, offset}, ...]` from this projection with `scope` and
optional `exact_scope`; `limit` is 1..1000 characters (default 1000), with at most
100 locations. Its `items` preserve request order and contain those same three
excerpt fields. It does not alter the raw `read` byte/offset contract or load a
whole JSON object for each result page.

The internal `search_field` operation enumerates that same projection for
incremental consumers: `{ref, scope, exact_scope?, ordinal=0, offset=0, limit=65536}`.
It returns `{ref, field, next_field, index_coverage}`. A present field contains
`pointer`, the requested byte `offset`, `total_bytes`, `next_offset`, `data_base64`
and `text` (null when the byte window splits UTF-8). The consumer completes
`next_offset` before advancing to `next_field`. Limits are 1..65536 bytes. Missing
or exhausted fields return null, without substitute text. Field sizes describe
the complete selected scientific strings; `index_coverage` still describes
original-body lexical coverage. Exact
versions and scope checks follow `read`. A field window reads at most two 64 KiB
chunks without reopening canonical JSON. Excerpts use chunk character offsets
to locate their byte start without scanning the preceding field. Derived storage
is proportional to the selected text. The one-time JSON scan retains the largest
individual decoded string plus the complete selected lexical projection; serde does not stream
an individual JSON string incrementally. No additional source object or queue is
created.

Originals, representations and representation parts additionally return
`neutral_overview_ref` as an exact ref or explicit `null` at that same cut,
including when the overview has no material identity. Consumers must preserve
the explicit absence rather than attach a later publication. Parsed records
select by both their exact original and representation version, with both source
records visible at the cut. This field is separate from Knowledge's `overview_ref`
for a displayed request-specific view. Other kinds may omit it; older servers
that omit it have not supplied a pinned neutral selection. Exchange retains
source records and relations rather than serializing this derived selection.

Native `related` requests and `aros universe related --direction` additionally
accept `in` or `both`; omitted direction remains `out`. Returned edges retain
their original `subject`, `predicate`, `target`, conditions and sources.
Incoming lookup uses the existing target index and the exact target version.
It returns edges from every visible subject version at the initial catalog
watermark, ordered by version sequence and relation ordinal. Revising a subject
does not erase its historical edges: if representation `r1` derives from material
`m1` and its revision `r2` derives from `m2`, querying `m1` still returns the edge
from `r1`. Callers select the interpretations relevant to their task. Pagination
retains the watermark across later publications/revisions and binds direction,
scope, predicate and target. `both` includes the selected version's outgoing
edges, including when that explicitly selected version is historical. Related
remote objects are never fetched implicitly.

Catalog, history and relation pages expose `source_cut`. A related read may pass
that value as `through`, so following a selected material to its parsed versions
does not introduce publications made after selection. Subsequent relation cursors
retain the same cut; an explicitly supplied different cut is rejected. A source
version published after the selected cut is not visible in that read.

`related_many(refs, *, scope=None, predicate=None, limit=20, direction="out",
through=None, target_history=False)` opens pages for 1–100 exact refs in one
Native `related_batch` request and one catalog connection. It returns
`{items:[{ref, items, next_cursor}], source_cut}` in input order, retaining
duplicates. All pages share the same cut; each ordinary `related` cursor can
continue independently with its original scope, direction and predicate. The
limit applies per ref. An inaccessible ref fails the entire request with the
same error as an individual read; the batch never hides an ownership error.

Incoming reads can set `target_history=true` to find references to the selected
object's earlier versions, through the exact supplied revision. Every returned
edge retains its original target. This lets an update find knowledge derived
from older sources without querying every historical version separately; normal
related reads still select only the exact target. Scope and source cut apply to
every page, and the cursor cannot switch between exact and historical targets.

Object **owner scope** and calling **visibility scope** are different:

- Publication fixes the owner scope. A revision must provide that same scope;
  reading a shared object does not transfer ownership or implicitly authorize a
  revision in the reader's project.
- Reads, history, related and find always require the same `user_id` and
  `workspace_id` as the object. A user-level reader (no `project_id`) can access
  that workspace's user-shared objects and every project. A project reader can
  access its own project plus user-shared objects, but not other projects.
- Returned object records always contain the original owner `scope`, never a
  copy of the reader's scope. ObjectRef remains `{origin, object_id, version_id}`.
  User Dreaming can directly read a project's known ObjectRef; project research
  can directly read a user-shared method's ObjectRef with its project client.
- Bound scope supplies defaults, not authentication. A's authenticated host must
  select the caller's scope; access to this local CLI itself is not an identity
  check. Cross-user and cross-workspace lookup is never implied by user scope.

Read pages are 1..1048576 bytes and list pages 1..100 items. Cursors cannot be
reused with a different calling scope, object or query. Object IDs are not path
names or hashes.

Command IDs identify logical publications. A repeated identical command returns
its original receipt, even if the source file has changed or disappeared.
Reusing the command ID with different arguments is a conflict. A newly changed
file requires a new command ID and, when revising, the expected current version.
This keeps recovery from accidentally importing today's bytes as yesterday's
result. Successful publication preserves both old and new bytes indefinitely;
garbage collection and retention policies are not implemented here.

`UniverseConflict` and `UniverseNotFound` derive from `UniverseError`, whose
`code` gives the machine-readable error. Missing files fail explicitly; a stored
file with a different length returns `integrity_error`, not successful EOF.

Retained collections keep a single immutable manifest as the authority for
member paths. The derived membership index maps each exact parent version to
its exact member refs and paths; it is rebuilt on upgrade and maintained in the
same publication/import transaction. It does not add historical relations or
change content-addressed member titles, bytes or identity. An optional
`collection_location` on member/parsed results provides the parent ref, title,
scope and path, with `collection_location_count` for distinct paths eligible
under that scope, category and history selection.

Discovery and candidate selection require a visible parent at the query's
catalog cut. Current search uses a parent's latest version at that cut; a member
remains current when any visible current parent retains it. Category matching
considers every eligible parent before limiting results, and selects a matching
parent for the displayed location. History search can expose a removed member
with its former path. Archive expansions additionally pin `metadata.archive_ref`
and a `derived_from` relation to the compressed original. Their currentness
follows that source object's version at the same cut, so a late expansion of an
older archive cannot displace the current archive's contents. Missing source
records do not establish currentness; history and exact reads remain available.
An archive retained inside another collection follows its visible enclosing
collections and archive sources at that same cut. Exact member versions remain
pinned by those parents. The traversal deduplicates version identities; a cycle
without a current original or ordinary collection does not establish currentness.
Exact content/relation reads remain available independently of current search membership. `changes` retains member/parsed candidates that
precede their parent publication, so an indexer can activate them later.

Manifests index their title and at most 256 KiB of path text, including path
segments for filename matching. Hashes and technical refs are not search text.
Their body coverage remains `not_indexed`, with `collection_paths_only` or
`collection_paths_prefix`; path indexing does not mean the JSON body was read as
research content. The membership table itself includes every retained file. Uncaptured entries
retain their path and error in the manifest and path index, without a member
reference. Exchange preserves them verbatim; a present reference still requires
all captured-member fields and is never treated as a failed capture.

Internal `collection_members` requests take an exact `ref`, `scope`, optional
`exact_scope`, `through`, `cursor`, `previous_version` and a limit of 1–100.
They return `{ref, items:[{ref,path}], source_cut, next_cursor}`. Reuse the opaque
cursor with the same selection. `previous_version:true` first reads that exact
collection object's immediate predecessor. For an archive expansion with no
same-object predecessor, it follows matching `derived_from` and `archive_ref`
to the same owner's preceding archive source revision with an expansion at the
cut. Ordering follows archive revisions, including when old processing finished
late. No predecessor returns `ref:null` and no items. Indexers can incrementally inspect the new and preceding memberships to refresh
only affected current search candidates. Paths are data, never filesystem reads.


## File storage and publication

`source_path` is captured using a 64 KiB buffer, incremental SHA-256 and a private
staging file. Text indexing retains one complete owned string and transfers it
into the SQL parameter without cloning it at that boundary. CJK projection can
temporarily require both the original and normalized strings. This is O(n)
indexing memory, subject to allocator and database limits; binary capture memory
does not grow with file size. Inline `text` is intended for small input: its
JSON transport already requires a string in caller/CLI memory. Command receipts
store a canonical request hash, never another copy of the text or file body.
For long imports, configure `UniverseClient(timeout=...)` for the expected copy
duration instead of its 120-second default; A can also call the Rust library.

Copying and the content-file sync happen outside the SQLite writer transaction.
Source-file size and modification time are checked across capture; a detected
concurrent change fails rather than publishing a mixed version. This is not a
filesystem snapshot of an actively modified experiment.

After capture, the complete file is installed without replacing existing content
at `content/<first-two-hash-characters>/<sha256>` and its directories are synced,
all **before requesting the catalog write lock**. The SQL transaction then
rechecks the command receipt and expected version and publishes references,
complete index entries and the receipt; its index-write cost grows with text size.
No content copy, rename or content-file/
directory sync holds that write lock. Equal
bytes deduplicate across objects without merging ownership or provenance.
The storage-owned files are immutable through this API and must not be edited
as working files. `read` opens the version's content, seeks to its byte offset
and reads at most the requested page; it never loads the whole asset or copies
it through SQLite. The database is not a backup of the file bytes: preserve both
the catalog and the content tree.

A failed/uncommitted catalog transaction cannot expose a partial object. A
conflict or failure after installing complete content may leave an unreferenced file;
retries reuse it. Ordinary capture failures remove their staging files. Process
crashes can leave staging files or complete unreferenced content, neither of
which enters search. Garbage collection is not implemented and must not race
active publishers. Files and directories are synced on Unix; the interruption
and publication tests run on Linux, not proof of native Windows crash durability.

## Explicit bundle exchange

This is new implementation, not a claim about general v08 exchange capabilities.
The same CLI accepts these requests (paths are **local to the repository host**):

```json
{"op":"export_bundle","scope":{"user_id":"u","workspace_id":"w"},"refs":[{"origin":"node-a","object_id":"paper","version_id":"exact-version"}],"destination":"/local/staging/paper.tar"}
{"op":"import_bundle","command_id":"transfer-1","scope":{"user_id":"u","workspace_id":"w"},"source_path":"/local/staging/paper.tar","bundle_sha256":"<64 lowercase hex characters>"}
{"op":"bundle_refs","command_id":"transfer-1","scope":{"user_id":"u","workspace_id":"w"},"limit":100}
```

- Export selects 1..10000 explicit exact root refs, not mutable latest pointers. Its receipt
  contains `destination`, `bundle_sha256`, `size_bytes`, `version_count`,
  `blob_count`, `refs` and `format_version`. An existing different destination
  is a conflict; identical bytes are reusable. Parent directories must exist.
- Bundle v1 is uncompressed ustar: `manifest.json` first, then one regular
  `blobs/<sha256>` per distinct selected content hash. Both the exchange manifest
  and retained collection entries stream through a disposable disk index; their
  total size and implied member count are not limited to 16 MiB or 10000 versions.
  Memory retains one version/entry, bounded content/search buffers and ancestor
  candidate pages; a selected ancestor path uses memory proportional to its depth.
  `BundleManifest`/`BundleVersion` in `src/exchange.rs` specify its typed fields:
  origin/version refs, original revision, owner scope, kind, title, media type,
  SHA-256, size, metadata, sources, creation time and ordered pinned relations.
  Relation targets are retained **without recursive export or automatic fetch**.
- A retained `material_collection` with `metadata.collection.schema_version=1`
  includes its manifest's exact file-member versions and blobs in the same
  bundle. Member scope, digest, size and media type must match their records;
  missing or inaccessible members fail export. Shared members are included once.
  The receipt's `refs` remains the explicit root selection; counts include the
  fixed members. Directory and symlink entries are retained data, never followed
  on disk. JSON file members remain opaque, even when they contain references or
  resemble another collection. Archive expansions also include the exact source
  named by `metadata.archive_ref` and its matching `derived_from` relation.
  For a nested archive retained as a `collection_member`, export selects one
  visible enclosing path at a fixed catalog cut, preferring a current path and
  retaining a historical path when only that can support the explicit version.
  Every enclosing manifest brings its complete captured members and archive
  source. This can make the bundle substantially larger than the inner archive;
  sibling archive bytes are included, but their separate expansions are not.
  The disk working set deduplicates versions, blobs and traversal. Unrelated
  parents are not added; unavailable or out-of-scope ancestry fails the exchange.
  Import validates this path from the bundle's own manifests. Copy maps every
  included manifest's member/source refs and internal relation targets into the
  destination scope, retaining original-version provenance and external citations.
  Members keep their kind and obtain current eligibility from the existing
  collection/source rules. Ordinary JSON and other relations do not add objects.
- Import verifies the archive pin, each blob hash/size, entry types and the
  complete selection, including declared collection members. It never extracts arbitrary tar paths. Files are streamed
  into the existing content store; search projections are rebuilt with the same
  complete textual coverage rules. Copying, hashing and content sync precede the catalog
  transaction; raw projection spooling retains only one complete version in memory.
- The complete batch registers atomically. A conflicting immutable version,
  revision identity, owner or kind fails the batch. Existing different bytes
  are never overwritten, including equal-length content corruption. Failed
  imports can leave complete unreferenced blobs, as with failed publications.
- Imports of up to 100 versions retain the receipt
  `{bundle_sha256, imported_count, existing_count, refs}`. Larger imports include
  the first 100 refs plus `refs_count` and `next_refs_cursor`. Native
  `bundle_refs {scope,command_id,cursor?,limit?}` reads subsequent refs from the
  committed command, with a default page size of 100 (maximum 200). It returns
  `{refs,refs_count,next_refs_cursor}` and also supports old complete receipts.
  Cursors belong to that command and scope; the complete list is immutable
  content registered in the existing catalog and retained by backend migration.
  Replay identity is `(command_id, scope, bundle_sha256)`, independent of staging
  path. The same command returns its original receipt even after file removal;
  a new command for the same versions reports zero imports. Archive provenance
  is not a new owner: every owner must already be visible to the calling scope.
  Cross-user/workspace remapping is not implemented.
- Imported refs work directly with `read`, `find` and `related`. History accepts
  optional `origin`, defaulting to the repository origin. Current version and
  history order follow **original revision**, not arrival order. Query cursors
  still pin the local catalog watermark. Foreign objects cannot be revised via
  local `publish`; an explicit new local object can instead cite them.

```python
from aros_research.knowledge.universe_client import UniverseExchangeClient, BundleHTTPClient

a = UniverseExchangeClient("/local/a", executable=binary, scope=scope, origin="a")
b = UniverseExchangeClient("/local/b", executable=binary, scope=scope, origin="b")
bundle = a.export_bundle([ref], "/local/staging/export.tar")
receipt = b.import_bundle(bundle["destination"], command_id="transfer-1",
                          bundle_sha256=bundle["bundle_sha256"])
assert b.read(ref)["object"]["ref"] == ref
history = b.history(ref["object_id"], origin=ref["origin"])
```

### Host HTTP contract

`BundleHTTPClient(base_url, headers=..., timeout=120, max_bytes=10*1024**3)`
implements these requests. Rust Host exposes them at `/v1/universe/bundles`
(also `/api/v1/universe/bundles`) using this same library and catalog:

| Request | Host action / client method |
| --- | --- |
| `POST <base>/export`, JSON `{refs:[...]}` | Bind authenticated scope, choose a private staging destination, invoke `export_bundle`. Return `{ok:true,result:{bundle_sha256,size_bytes,refs,...}}` without host paths. Client: `prepare_export(refs)`. |
| `GET <base>/<sha256>` | Authorize access to that exported selection, stream raw tar; `Content-Length`, `Content-Type: application/vnd.aros.universe-bundle+tar`, optional `X-Universe-Bundle-SHA256`. Client: `download(sha256, destination)`, verifies the required pin before no-clobber file installation. |
| `POST <base>/import`, raw tar | Read `X-Universe-Command-ID`, `X-Universe-Bundle-SHA256`, `Content-Length`; stream to private staging, bind authenticated scope, invoke `import_bundle`. Return `{ok:true,result:<import receipt>}`. Client: `upload(path, command_id=..., bundle_sha256=...)`. |
| `POST <base>/refs`, JSON `{command_id,cursor?,limit?,project_id?}` | Read an already committed command's references. Return `{refs,refs_count,next_refs_cursor}` directly. Client: `bundle_refs(command_id, cursor=..., limit=100)`. No archive upload or peer connection. |

HTTP command IDs are 1..512 printable ASCII characters. Configuration headers
carry credentials, stay in memory, and cannot override protocol headers. No
redirect is followed; remote error bodies/URLs are not echoed in exceptions.
Requests are synchronous: Host handlers must offload archive work from their
event loop and enforce upload limits, authorization and staging retention.
A digest URL is not an access token; it must not expose another user's archive.

The Host binds the user/workspace scope from configuration. `aros-host
--universe-root PATH` selects the same directory as the research service;
the managed local product passes `research/universe`, and managed shared
accounts use their corresponding research directory. An external research
deployment sets its account's `universe_root` explicitly. The Host accepts no
client-supplied owner or filesystem path. Uploads stream into private temporary
files, are limited to 10 GiB, and run catalog import on a blocking worker.
Exports are retained under a scope-specific cache until
`DELETE /v1/universe/bundles/<sha256>` releases the archive. This never removes
the source objects or versions. Interrupted upload files are removed.

The Host integration check sends a multi-megabyte selection through two real
routers, imports streamed chunks, retries the same command, reads the imported
origin/version, and checks independent account download visibility and cache
release. Native model calls are not involved in asset exchange.

Bundle hashes establish byte integrity, not origin authenticity. The owner
explicitly chooses a trusted peer/archive and selection; TLS/authentication and
origin trust policy belong to the Host. Bundle exchange does not automatically
publish objects, scan networks or fetch relation targets.
`research/tests/test_universe_exchange.py` provides a loopback-only Host fixture
using two real CLI repositories, download/import and reverse export/upload.

### Selected peer discovery and retrieval

The Host keeps a persistent peer directory under its account's Universe root.
Registration contacts the chosen endpoint, reads its origin and bound scope,
and stores those identities with the endpoint and optional `token_env` name.
The credential value is read from the Host environment only for the request;
it is not stored in the directory, copied into objects or returned by the API.
No peer is discovered or contacted until explicitly selected. Updating a peer
is a whole replacement with `expected_revision`; omitted optional fields are
cleared. Removal also requires the current revision.

| Request | Result |
| --- | --- |
| `GET /v1/universe/info?project_id=…` | Protocol version, repository origin, bound scope and `index_kind: full_text` |
| `POST /v1/universe/find`, `/read`, `/history`, `/related` | The existing bounded catalog queries in the authenticated account's scope |
| `GET /v1/universe/peers` | `{items:[UniversePeer,...]}` |
| `POST /v1/universe/peers` | Verify and save `UniversePeerWrite`; return `UniversePeer` |
| `DELETE /v1/universe/peers/{id}?expected_revision=N` | Remove this registration; retain acquired objects |
| `POST /v1/universe/peers/{id}/find`, `/read`, `/history`, `/related` | Query this peer only; responses include `repository_origin` and `peer_id` |
| `POST /v1/universe/peers/{id}/pull` | Fetch the selected exact ref with explicit `mode`, `command_id` and optional `target_project_id` |

These routes return the generated JSON types directly, unlike the older bundle
routes' `{ok,result}` envelope. They also accept the `/api` prefix. Queries use
the existing full-text expression syntax and coverage reporting; this is a
directory of registered peers with selected-node search, not semantic search or
a completed global cluster index. An unavailable peer, missing credential,
changed origin/scope or rejected query returns an explicit error rather than an
empty result. Queries and new pulls verify the registered repository identity
before reading remote content.

The remote account comes from its authentication/configuration, not a supplied
owner ID. `remote_project_id` can narrow that account to one project plus its
user-shared objects; subsequent queries cannot change or widen it. Omitting it
selects the scope reported by that endpoint. These are account-level routes:
shared-project access does not proxy an owner's whole Universe. Relation targets
remain exact refs; select a peer and call `read` or `pull` to use each target.

`mode: import` preserves original identities, revisions and owner scopes, so
the destination must already be allowed to hold that owner/project. `mode: copy`
creates a new local object in the destination account and optional target
project. It preserves metadata, original sources and relations, adds the exact
remote ref and scope to provenance, and records a `derived_from` relation.
Copying does not revise or grant access to the remote object.

For a marked material collection, either mode accepts exactly the selected root
and its declared fixed file members. Import retains those refs and scopes. Copy
creates local member refs in the target scope and rewrites only the collection's
scope and explicit file refs/scopes; paths, modes, links and member bytes remain
unchanged. Repeated member refs reuse one copied version. The root and all
members retain individual source provenance and commit in one transaction.
Extra versions outside that selection are rejected; ordinary objects still
require a single-version bundle.

Pull streams a selected bundle into private staging, verifies its final size,
SHA-256 and exact selected versions, then uses the existing publication/import
transaction. A missing HTTP `Content-Length` is supported; a provided value
must match the export receipt. The catalog change and command receipt commit
together. Repeating the same command and selection returns the original result,
including after a Host restart or peer outage; changing its arguments conflicts.
Peer registration must still exist to resolve that selection. Pull does not
delete the shared content-addressed export cache; the existing explicit bundle
release operation manages that cache.

`crates/cli/tests/universe_discovery.rs` runs two isolated HTTP Hosts and the real
CLI to check authenticated discovery, exact reads, revision history, selected
relation reads, same-owner import, cross-owner copy, provenance and durable
retry receipts without model calls.

## Index coverage

Each object record, including records in read/history/find responses, carries:

```json
{"index_coverage":{"title":"complete","body":"complete","indexed_bytes":900000,"total_bytes":900000,"reason":null}}
```

Body status is `complete`, `prefix` or `not_indexed`. Complete means all bytes of
an eligible UTF-8 text body were indexed, not that the material was scientifically
understood. Eligible types are `text/*`, JSON/XML and `+json`/`+xml`; MIME
parameters are accepted. Historical prefix records are completed during schema
upgrade. Unsupported
binary/document types report `unsupported_media_type`; invalid UTF-8 in the
inspected text reports `invalid_utf8`. Neither case claims body parsing or
full-text coverage. All original bytes remain available through `read`.

The **top-level** `find.index_coverage` reports `objects`, `complete_bodies`,
`prefix_bodies`, `unindexed_bodies`, `body_complete` and `title_complete` across
the visible catalog snapshot and kind filter, not only the matches on that page.
It respects exactly the same user/workspace/project boundary as the results.
Even a zero-hit query reports incomplete coverage when relevant objects have
unindexed bodies or tails. Those counts describe indexed bytes, not proof that
a research question has been fully searched. Batched exact-body reads reduce
per-request overhead without changing content ownership.

## Knowledge boundary

`KnowledgeService(universe, *, state_path, gateway=None)` owns only ingestion
coordination and Knowledge task-to-Run associations in its own database.

- `ingest(path, *, scope, operation_id, title=None, kind="material",
  object_id=None, base_version=None, sources=(), metadata=None,
  text_representation=None)` captures actual bytes. A supplied text representation
  is a second versioned object linked by `derived_from`; no PDF/OCR extraction is
  claimed merely because a file was imported.
- `submit(task_id, spec, *, operation_id)` stores the original `RunSpec` before
  calling `RunGateway.create` and returns its actual snapshot.
  `get_task(task_id)` and `resume_submission(task_id)` recover dispatch using the
  same Run and command IDs. No alternative model/tool loop exists.
- `collect(task_id)` queries the actual Run. A nonterminal observation has no
  result object. A terminal observation is frozen and idempotently published as
  `knowledge_result`, preserving status, error, messages and actual usage. A
  failed/cancelled Run is recorded as such, not as completed acquisition.
  Returned keys are `task_id`, `run_id`, `status`, `result_ref`, `snapshot`.
- `close()` closes the Knowledge database; Universe calls own no resident process.

Online provider selection, scientific coverage and interpretation are research
work submitted through the existing Gateway. This module does not claim that
every web provider ran or that a terminal Run proves complete search coverage.
Core owns checkpoint composition and Step commitment; Dreaming owns recognition
updates. Both can publish/read object versions without transferring those
decisions to Universe. Training/RL and public Runtime self-modification are not
part of this implementation.
