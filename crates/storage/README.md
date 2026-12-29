# Domain storage transport

`aros-storage` provides a synchronous connection/transaction/row boundary over
local SQLite and native PostgreSQL. Domain repositories own their `Sql` pairs,
table migrations and transitions. The driver selects the explicitly provided
statement; it does not translate SQL strings or keep a second local state copy.

`BackendConfig` is tagged by `kind` (`sqlite` or `postgres`). PostgreSQL config
contains an environment `connection_ref`, explicit `tls_mode` (`verify-full` or
`disable`), optional `tls_ca_file`, and connection/operation timeouts in ms.
`StoreConfig` flattens this configuration and adds a deployment-derived
`namespace`. Domain owners append a fixed suffix through `config.domain(...)`.
The deployment identity and caller authentication stay outside this crate.

`Connection::open(local_path, &config)` creates the selected namespace and sets
its PostgreSQL search path. It does not create domain tables. `Sql::new(name,
sqlite_sql, postgres_sql)` carries each native query/migration. Parameter
markers, JSON access, upsert semantics and identity `RETURNING` clauses remain
explicit in those statements. `params!`, row `get`, `OptionalExtension`, and
transaction/statement methods provide one domain-facing interface.

PostgreSQL runs on a dedicated database worker and one session. A connection
loss or client operation timeout fences that worker; subsequent statements do
not reconnect or retry. The owning repository must reopen and recover explicitly.
`acquire_owner(seed)` obtains a namespace-scoped PostgreSQL advisory lease for
domains that require a single active executor. Other domains may use their own
native row claims. SQLite lifetime execution locks stay with their owner.
PostgreSQL `Immediate` begins a normal transaction; domains use explicit row
locks for shared write admission. `Exclusive` requires an explicit owner lock.

Tests use a temporary PostgreSQL cluster and private TLS certificate; set
`AROS_TEST_PG_BIN`/`AROS_TEST_PG_SHARE` and run the ignored repository fixture.
The fixture proves native transactions, independent namespaces, shared reads,
exclusive execution ownership, TLS verification and fencing across DB restart.
