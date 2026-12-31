use aros_storage::Sql;

// Keep the Session lookup on runs_by_domain. Only possible owners need
// the rest of the Run snapshot, which can include an entire tool catalog.
pub const JOB_CANDIDATES: Sql<'static> = Sql::new(
    "job_candidates",
    r#"SELECT n.run_id,t.execution_id
       FROM runs n LEFT JOIN tool_calls t ON t.run_id=n.run_id
           AND t.status IN ('running','uncertain') AND t.execution_id IS NOT NULL
       WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1
         AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2
         AND json_extract(n.snapshot,'$.spec.domain.session_id')=?3
         AND (?4 IS NULL OR n.run_id=?4)"#,
    r#"WITH session_runs AS MATERIALIZED (
           SELECT run_id FROM runs
           WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1
             AND snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2
             AND snapshot::jsonb#>>'{spec,domain,session_id}'=$3
             AND ($4::text IS NULL OR run_id=$4))
       SELECT n.run_id,t.execution_id FROM session_runs n
       LEFT JOIN tool_calls t ON t.run_id=n.run_id
           AND t.status IN ('running','uncertain') AND t.execution_id IS NOT NULL"#,
);

pub const JOB_RUN_IDENTITIES: Sql<'static> = Sql::new(
    "job_run_identities",
    r#"WITH owners AS MATERIALIZED (
           SELECT run_id,snapshot FROM runs WHERE run_id IN (SELECT value FROM json_each(?1)))
       SELECT n.run_id,json_extract(n.snapshot,'$.spec.domain')
       FROM owners n WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?5
         AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?6
         AND json_extract(n.snapshot,'$.spec.domain.session_id')=?7
         AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?2
         AND (?3 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?3)
         AND (?4 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?4)"#,
    r#"WITH owners AS MATERIALIZED (
           SELECT run_id,snapshot::jsonb->'spec' AS spec FROM runs
           WHERE run_id IN (SELECT jsonb_array_elements_text($1::jsonb)))
       SELECT run_id,(spec->'domain')::text FROM owners
       WHERE spec#>>'{scope,user_id}'=$5
         AND spec#>>'{scope,workspace_id}'=$6
         AND spec#>>'{domain,session_id}'=$7
         AND spec#>>'{scope,project_id}' IS NOT DISTINCT FROM $2::text
         AND ($3::text IS NULL OR COALESCE(spec#>>'{domain,loop_id}',spec#>>'{domain,cycle_id}')=$3)
         AND ($4::text IS NULL OR spec#>>'{domain,id}'=$4)"#,
);

pub const JOB_PRODUCERS: Sql<'static> = Sql::new(
    "job_producers",
    r#"SELECT n.run_id FROM runs n WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND json_extract(n.snapshot,'$.status') NOT IN ('completed','failed','cancelled') AND (?6 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?6) AND (?7 IS NULL OR n.run_id=?7) ORDER BY n.run_id"#,
    // Keep both project cases indexable by job_producers_by_domain. A
    // null-safe comparison alone can make PostgreSQL decode every snapshot.
    r#"SELECT n.run_id FROM runs n
       WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1
         AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2
         AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4
         AND (n.snapshot::jsonb#>>'{spec,scope,project_id}'=$3
              OR ($3::text IS NULL AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NULL))
         AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5)
         AND n.snapshot::jsonb->>'status' NOT IN ('completed','failed','cancelled')
         AND ($6::text IS NULL OR n.snapshot::jsonb#>>'{spec,domain,id}'=$6)
         AND ($7::text IS NULL OR n.run_id=$7)
       ORDER BY n.run_id"#,
);

// Identify visible watches before reading the owning Run. A Session can
// contain thousands of closed Runs but only a few outstanding executions.
// On PostgreSQL select the Session first so a merge join on the Run ID
// cannot force scope extraction from unrelated snapshots.
pub const SCOPED_JOBS: Sql<'static> = Sql::new(
    "scoped_jobs",
    r#"WITH eligible AS MATERIALIZED (
           SELECT w.execution_id,w.run_id,w.tool_call_id,r.sequence,i.message_id IS NOT NULL AS pending
           FROM runs n JOIN job_watches w ON w.run_id=n.run_id
           LEFT JOIN job_results r ON r.execution_id=w.execution_id
           LEFT JOIN inputs i ON i.message_id=json_extract(COALESCE(r.index_data,r.payload),'$.message_id') AND i.applied=0
           WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1
             AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2
             AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4
             AND (?7 IS NULL OR w.execution_id>?7) AND (?10 IS NULL OR n.run_id=?10)
             AND (?6=0 OR json_extract(COALESCE(r.index_data,r.payload),'$.delivered_to_run_id') IS NULL OR i.message_id IS NOT NULL))
       SELECT e.execution_id,e.run_id,e.tool_call_id,json_extract(n.snapshot,'$.spec.domain'),r.payload,e.pending
       FROM eligible e JOIN runs n ON n.run_id=e.run_id LEFT JOIN job_results r ON r.sequence=e.sequence
       WHERE json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3
         AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5)
         AND (?9 IS NULL OR json_extract(n.snapshot,'$.spec.domain.id')=?9)
       ORDER BY e.execution_id LIMIT ?8"#,
    r#"WITH session_runs AS MATERIALIZED (
           SELECT run_id,snapshot FROM runs
           WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1
             AND snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2
             AND snapshot::jsonb#>>'{spec,domain,session_id}'=$4
             AND ($10::text IS NULL OR run_id=$10)),
       eligible AS MATERIALIZED (
           SELECT w.execution_id,w.run_id,w.tool_call_id,r.sequence,i.message_id IS NOT NULL AS pending,n.snapshot
           FROM session_runs n JOIN job_watches w ON w.run_id=n.run_id
           LEFT JOIN job_results r ON r.execution_id=w.execution_id
           LEFT JOIN inputs i ON i.message_id=r.index_data::jsonb->>'message_id' AND i.applied=0
           WHERE ($7::text IS NULL OR w.execution_id>$7)
             AND ($6=0 OR r.index_data::jsonb->>'delivered_to_run_id' IS NULL OR i.message_id IS NOT NULL))
       SELECT e.execution_id,e.run_id,e.tool_call_id,s.domain::text,r.payload,e.pending
       FROM eligible e CROSS JOIN LATERAL jsonb_to_record(e.snapshot::jsonb->'spec') AS s(scope jsonb,domain jsonb)
       LEFT JOIN job_results r ON r.sequence=e.sequence
       WHERE s.scope->>'project_id' IS NOT DISTINCT FROM $3::text
         AND ($5::text IS NULL OR COALESCE(s.domain->>'loop_id',s.domain->>'cycle_id')=$5)
         AND ($9::text IS NULL OR s.domain->>'id'=$9)
       ORDER BY e.execution_id LIMIT $8"#,
);

pub const SCOPED_JOB_EXECUTIONS: Sql<'static> = Sql::new(
    "scoped_job_executions",
    r#"WITH owned AS (SELECT n.run_id FROM runs n WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND (?6 IS NULL OR n.run_id=?6)
        AND (?7=0 OR COALESCE(json_extract(n.snapshot,'$.spec.domain.kind'),'')!='observer' OR json_extract(n.snapshot,'$.spec.domain.follow_session_control')=1))
        SELECT run_id,NULL AS execution_id FROM owned
        UNION ALL SELECT w.run_id,w.execution_id FROM owned JOIN job_watches w ON w.run_id=owned.run_id
            WHERE ?7=0 OR NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=w.execution_id)
        UNION ALL SELECT t.run_id,t.execution_id FROM owned JOIN tool_calls t ON t.run_id=owned.run_id
            WHERE t.execution_id IS NOT NULL AND (?7=0 OR t.status IN ('running','uncertain'))"#,
    r#"WITH owned AS (SELECT n.run_id FROM runs n WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND ($6::text IS NULL OR n.run_id=$6)
        AND ($7=0 OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,kind}','')<>'observer' OR n.snapshot::jsonb#>>'{spec,domain,follow_session_control}'='true'))
        SELECT run_id,NULL AS execution_id FROM owned
        UNION ALL SELECT w.run_id,w.execution_id FROM owned JOIN job_watches w ON w.run_id=owned.run_id
            WHERE $7=0 OR NOT EXISTS(SELECT 1 FROM job_results r WHERE r.execution_id=w.execution_id)
        UNION ALL SELECT t.run_id,t.execution_id FROM owned JOIN tool_calls t ON t.run_id=owned.run_id
            WHERE t.execution_id IS NOT NULL AND ($7=0 OR t.status IN ('running','uncertain'))"#,
);

pub const SCOPED_JOB_INBOX: Sql<'static> = Sql::new(
    "scoped_job_inbox",
    r#"SELECT r.payload FROM job_results r JOIN job_watches w ON w.execution_id=r.execution_id JOIN runs n ON n.run_id=w.run_id WHERE json_extract(n.snapshot,'$.spec.scope.user_id')=?1 AND json_extract(n.snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(n.snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(n.snapshot,'$.spec.domain.session_id')=?4 AND (?5 IS NULL OR COALESCE(json_extract(n.snapshot,'$.spec.domain.loop_id'),json_extract(n.snapshot,'$.spec.domain.cycle_id'))=?5) AND r.sequence>?6 AND json_extract(r.payload,'$.delivered_to_run_id') IS NULL ORDER BY r.sequence LIMIT ?7"#,
    r#"SELECT r.payload FROM job_results r JOIN job_watches w ON w.execution_id=r.execution_id JOIN runs n ON n.run_id=w.run_id WHERE n.snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND n.snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND n.snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND n.snapshot::jsonb#>>'{spec,domain,session_id}'=$4 AND ($5::text IS NULL OR COALESCE(n.snapshot::jsonb#>>'{spec,domain,loop_id}',n.snapshot::jsonb#>>'{spec,domain,cycle_id}')=$5) AND r.sequence>$6 AND r.index_data::jsonb->>'delivered_to_run_id' IS NULL ORDER BY r.sequence LIMIT $7"#,
);
