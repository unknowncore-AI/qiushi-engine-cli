"""Volatile projects, studies and separate Copilot conversations for preview.py."""

OWNER = dict(user_id="demo", workspace_id="demo")
PROJECTS = {"spectra": dict(id="spectra", title="光谱校准", purpose="", revision=1, **OWNER)}
STUDIES = {}
THREADS = {}
MODEL = dict(base_url="http://127.0.0.1", model="offline-demo")
SESSIONS = "/v1/research/sessions"


def message(study, actor, text):
    seq = len(study["conversation"]) + 1
    item = dict(
        seq=seq, id=f"{study['id']}-{seq}", actor=actor,
        kind="original_goal" if seq == 1 else "response",
        content=[dict(type="text", text=text)],
    )
    study["conversation"].append(item)
    study["last_event_seq"] = seq
    return item


def create(goal, project, title=None, status="idle"):
    if not goal or (project and project not in PROJECTS):
        return None
    sid = f"DEMO{len(STUDIES) + 1:02}"
    root = "Sessions/" + sid
    study = dict(
        id=sid, title=title or goal.splitlines()[0], goal=goal, status=status,
        scope=dict(**OWNER, project_id=project), steps=[], decisions=[], runs=[],
        loops=[], conversation=[], session_directory=root, working_directory=root + "/workspace",
    )
    message(study, "human", goal)
    THREADS[sid] = []
    STUDIES[sid] = study
    return study


def answer(sid, question, text):
    thread = THREADS[sid]
    reply = dict(actor="copilot", id=f"{sid}-side-{len(thread)}", state="complete", content=text)
    if STUDIES[sid]["steps"]:
        reply["step_ordinal"] = STUDIES[sid]["steps"][-1]["ordinal"]
    thread.extend([dict(actor="human", content=question), reply])
    return dict(session_id=sid, answer=reply)


def _session(sid, action, query, body):
    study = STUDIES.get(sid)
    if study is None:
        return None
    if body is None:
        if not action:
            return study
        if action in ("events", "messages"):
            after = int(query.get("after", [0])[0])
            if action == "events":
                return [dict(seq=i) for i in range(after + 1, study["last_event_seq"] + 1)]
            return dict(items=study["conversation"][after:], has_more=False)
        if action == "origin":
            return {}
        if action == "copilot":
            return dict(session_id=sid, items=THREADS[sid])
        if action == "progress":
            return dict(session_id=sid, record=None)
        if action in ("tool-history", "support-results"):
            return dict(items=[], has_more=False)
        if action == "state":
            return study.get("main_run", {})
        return None
    if action == "spirit":
        if not study["runs"]:
            study["runs"].append(dict(
                id=sid + "-prep", actor="SessionSpirit", kind="dialogue",
                purpose="initial_dialogue", status="completed", step_number=0,
            ))
            message(study, "SessionSpirit", "本地演示 · 已保存研究目标。可以继续补充条件。退出演示后数据清空。")
        return study["runs"][0]
    if action == "copilot":
        text = "离线示例回复 · 此问题仅在当前会话的观测窗口可见。"
        if sid == "DEMO01":
            text = "离线示例回复 · 请在同一轮采集校准片和样品 B，再对照峰位变化。"
        return answer(sid, body["text"], text)
    if action == "messages" and body.get("text"):
        item = message(study, "human", body["text"])
        message(study, "SessionSpirit", "本地演示 · 已记录这条补充信息。")
        return item
    return None


def lookup(path, query, body=None):
    def param(key, default=""):
        return query.get(key, [default])[0]

    def page(rows, after, key):
        if after:
            start = next((i + 1 for i, row in enumerate(rows) if row["id"] == after), len(rows))
            rows = rows[start:]
        limit = max(1, int(param("limit", "100")))
        return {"items": rows[:limit], key: rows[limit - 1]["id"] if len(rows) > limit else None}

    if path == "/v1/models" and body is None:
        return [dict(connection_id="demo", label="本地演示", model=MODEL, configured=True)]
    if path == "/v1/research/model-defaults" and body is None:
        return dict(user_id=param("user_id", "demo"), revision=1, model=MODEL, models={})
    if path == "/v1/research/projects":
        if body is None:
            return page(list(PROJECTS.values()), param("after"), "next_after")
        title = body["title"].strip()
        if not title:
            return None
        ident = f"demo-{len(PROJECTS):02}"
        row = dict(id=ident, title=title, purpose=body.get("purpose", ""), revision=1, **OWNER)
        PROJECTS[ident] = row
        return row
    if path.startswith("/v1/research/projects/") and body is None:
        return PROJECTS.get(path.removeprefix("/v1/research/projects/"))
    if path.startswith(SESSIONS + "/"):
        sid, _, action = path.removeprefix(SESSIONS + "/").partition("/")
        return _session(sid, action, query, body)
    if path == SESSIONS:
        if body is not None:
            if body.get("briefing_files"):
                return None
            return create(body["goal"].strip(), body.get("scope", {}).get("project_id"))
        project = param("project_id")
        rows = []
        for study in STUDIES.values():
            scope = study["scope"]["project_id"]
            if (project and scope != project) or (param("project_filter") == "unassigned" and scope):
                continue
            rows.append({k: study[k] for k in ("id", "title", "goal", "status", "scope")})
        result = page(rows, param("cursor"), "next_cursor")
        return result if param("page") == "1" else result["items"]
    return None
