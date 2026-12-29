-- Frozen schema from a88892a, used only to exercise the explicit 2 -> 3 migration.
CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE contents(sha256 TEXT PRIMARY KEY, size_bytes INTEGER NOT NULL CHECK(size_bytes>=0));
CREATE TABLE objects(object_id TEXT PRIMARY KEY, scope TEXT NOT NULL, kind TEXT NOT NULL, current_version TEXT NOT NULL);
CREATE INDEX objects_scope ON objects(scope,kind);
CREATE INDEX objects_visibility ON objects(json_extract(scope,'$.user_id'),json_extract(scope,'$.workspace_id'),json_extract(scope,'$.project_id'));
CREATE TABLE versions(
 seq INTEGER PRIMARY KEY AUTOINCREMENT,version_id TEXT UNIQUE NOT NULL,
 object_id TEXT NOT NULL REFERENCES objects(object_id),revision INTEGER NOT NULL,
 sha256 TEXT NOT NULL REFERENCES contents(sha256),title TEXT NOT NULL,media_type TEXT NOT NULL,
 metadata TEXT NOT NULL,sources TEXT NOT NULL,created_at_ms INTEGER NOT NULL,
 body_index_status TEXT NOT NULL CHECK(body_index_status IN ('complete','prefix','not_indexed')),
 body_indexed_bytes INTEGER NOT NULL,body_index_reason TEXT,UNIQUE(object_id,revision)
);
CREATE TABLE relations(
 version_id TEXT NOT NULL REFERENCES versions(version_id),ordinal INTEGER NOT NULL,predicate TEXT NOT NULL,
 target_origin TEXT NOT NULL,target_object TEXT NOT NULL,target_version TEXT NOT NULL,
 conditions TEXT NOT NULL,sources TEXT NOT NULL,PRIMARY KEY(version_id,ordinal)
);
CREATE INDEX relation_targets ON relations(target_origin,target_object,target_version);
CREATE TABLE commands(command_id TEXT PRIMARY KEY,request_hash TEXT NOT NULL,response TEXT NOT NULL);
CREATE VIRTUAL TABLE search USING fts5(title,body,tokenize='unicode61');
