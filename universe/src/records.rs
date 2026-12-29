//! Exact-version catalog projections. Page reads share one database round trip;
//! their order and references are chosen by the owning cursor query.
use crate::{category, queries::QueryId as Q, Error, ObjectRef, ReadScope, Result};
use aros_storage::{params, Connection, Row, Sql};
use serde::Deserialize;
use serde_json::{json, Value};

pub(crate) fn content_page(
    connection: &Connection, references: &[ObjectRef], scope: ReadScope<'_>,
) -> Result<Vec<(String, u64)>> {
    let rows = connection.query(crate::queries::content_records(),
        params![serde_json::to_string(references)?, scope.key()?])?;
    if rows.len() != references.len() {
        return Err(Error::NotFound);
    }
    rows.iter().map(|row| Ok((row.get(0)?, row.get(1)?))).collect()
}

pub(crate) fn record<'a>(
    connection: &Connection,
    reference: &ObjectRef,
    scope: impl Into<ReadScope<'a>>,
) -> Result<Value> {
    let scope = scope.into();
    let rows = connection.query(
        Q::Record.category_sql(true, false),
        params![
            reference.version_id,
            reference.object_id,
            scope.key()?,
            reference.origin,
            i64::MAX
        ],
    )?;
    let mut items = vec![project(reference, rows.first().ok_or(Error::NotFound)?)?];
    crate::collections::annotate(connection, &mut items, scope, i64::MAX, None, true)?;
    Ok(items.remove(0))
}

pub(crate) fn page(
    connection: &Connection,
    references: &[ObjectRef],
    scope: ReadScope<'_>,
    through: i64,
) -> Result<Vec<Value>> {
    page_selected(connection, references, scope, through, None, true)
}

pub(crate) fn page_selected(
    connection: &Connection, references: &[ObjectRef], scope: ReadScope<'_>, through: i64,
    selected: Option<&str>, include_history: bool,
) -> Result<Vec<Value>> {
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let rows = connection.query(
        Q::Records.category_sql(true, false),
        params![serde_json::to_string(references)?, scope.key()?, through],
    )?;
    // Immutable versions cannot disappear between selection and projection.
    // Keep the single-read contract if a requested ref is absent or invisible.
    if rows.len() != references.len() {
        return Err(Error::NotFound);
    }
    let mut items = references.iter().zip(&rows).map(|(r, row)| project(r, row)).collect::<Result<Vec<_>>>()?;
    crate::collections::annotate(connection, &mut items, scope, through, selected, include_history)?;
    Ok(items)
}

/// Keep the source cited by each hit. Only show a newer material version
/// visible at the search cursor's cut, even when the source changed again.
pub(crate) fn annotate_material_revisions(
    connection: &Connection, items: &mut [Value], scope: ReadScope<'_>, through: i64,
) -> Result<()> {
    let requested: Vec<_> = items.iter().enumerate().filter_map(|(position, item)| {
        let source = match item["kind"].as_str()? {
            "representation" => {
                let [only] = item["sources"].as_array()?.as_slice() else { return None };
                &only["ref"]
            }
            "representation_part" | "material_overview" | "overview_view" => &item["metadata"]["material_ref"],
            _ => return None,
        };
        Some((position, ObjectRef::deserialize(source).ok()?))
    }).collect();
    if requested.is_empty() {
        return Ok(());
    }
    let query = |pg| {
        let (input, cut) = if pg {
            ("jsonb_array_elements(($1::text)::jsonb) r", "$3")
        } else {
            ("json_each(?1) r", "?3")
        };
        let position = category::json("r.value", &["0"], pg);
        let field = |name| category::json("r.value", &["1", name], pg);
        let visible = category::visible(pg, "o", 2);
        format!("SELECT CAST({position} AS BIGINT),v.origin,v.object_id,h.version_id
            FROM {input} JOIN versions v ON v.origin={} AND v.object_id={} AND v.version_id={}
            JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
            JOIN versions h ON h.seq=(SELECT w.seq FROM versions w
                WHERE w.origin=v.origin AND w.object_id=v.object_id AND w.seq<={cut}
                AND w.revision>v.revision ORDER BY w.revision DESC LIMIT 1)
            WHERE v.seq<={cut} AND o.kind='material' AND {visible}",
            field("origin"), field("object_id"), field("version_id"))
    };
    for row in connection.query(
        Sql::new("Find updated source materials", &query(false), &query(true)),
        params![serde_json::to_string(&requested)?, scope.key()?, through],
    )? {
        let position = row.get::<_, i64>(0)? as usize;
        items[position]["current_material_ref"] = json!(ObjectRef {
            origin: row.get(1)?, object_id: row.get(2)?, version_id: row.get(3)?,
        });
    }
    Ok(())
}

pub(crate) fn project(reference: &ObjectRef, row: &Row) -> Result<Value> {
    let size_bytes: u64 = row.get(8)?;
    let mut value = json!({
        "ref": reference,
        "scope": serde_json::from_str::<Value>(&row.get::<_, String>(9)?)?,
        "kind": row.get::<_, String>(0)?,
        "revision": row.get::<_, i64>(1)?,
        "sha256": row.get::<_, String>(2)?,
        "title": row.get::<_, String>(3)?,
        "media_type": row.get::<_, String>(4)?,
        "metadata": serde_json::from_str::<Value>(&row.get::<_, String>(5)?)?,
        "sources": serde_json::from_str::<Value>(&row.get::<_, String>(6)?)?,
        "created_at_ms": row.get::<_, i64>(7)?,
        "size_bytes": size_bytes,
        "library": serde_json::from_str::<Value>(&row.get::<_, String>(21)?)?,
        "index_coverage": {
            "title": "complete", "body": row.get::<_, String>(10)?,
            "indexed_bytes": row.get::<_, u64>(11)?, "total_bytes": size_bytes,
            "reason": row.get::<_, Option<String>>(12)?
        }
    });
    if let Some(category) = row.get::<_, Option<String>>(13)? {
        value["category"] = json!(category);
    }
    if value.get("category").is_some()
        || matches!(
            value["kind"].as_str(),
            Some("representation" | "representation_part")
        )
    {
        value["neutral_overview_ref"] = match row.get::<_, Option<String>>(18)? {
            Some(origin) => json!(ObjectRef {
                origin,
                object_id: row.get(19)?,
                version_id: row.get(20)?,
            }),
            None => Value::Null,
        };
    }
    if let Some(metadata) = row.get::<_, Option<String>>(14)? {
        let overview = ObjectRef {
            origin: row.get(15)?,
            object_id: row.get(16)?,
            version_id: row.get(17)?,
        };
        if let Some(identity) =
            crate::material_identity::project(&serde_json::from_str(&metadata)?, &overview)
        {
            value["material_identity"] = identity;
        }
    }
    Ok(value)
}
