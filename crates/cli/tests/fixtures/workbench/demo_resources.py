"""Read-only sample data for the terminal resource views."""
import time

MATERIALS = [
    {
        "title": "样品 A 与 B 的峰位对照",
        "kind": "note",
        "ref": {"origin": "demo", "object_id": "peak-comparison", "version_id": "1"},
        "library": {"labels": ["光谱", "重复测量"]},
        "summary": "示例曲线的峰位分别为 1524.3 nm 和 1527.1 nm。",
        "excerpt": "样品 A 有三次记录，样品 B 仅有两次。两条曲线相差 2.8 nm。",
    },
    {
        "title": "光谱校准记录",
        "kind": "note",
        "ref": {"origin": "demo", "object_id": "calibration", "version_id": "1"},
        "library": {"labels": ["校准", "仪器漂移"]},
        "summary": "采样区间 1480 至 1580 nm，步长 1 nm。",
        "excerpt": "缺少同期校准片的记录，尚不能排除仪器漂移。",
    },
]
CAPABILITIES = [
    {
        "ref": {"kind": "skill", "name": "spectral-peaks"},
        "capability_name": "spectral-peaks",
        "capability_kind": "skill",
        "display_name": "光谱峰位对照",
        "content_status": "readable",
        "description": "根据测量表比较两条曲线的峰位与重复次数。",
        "entrypoint": "SKILL.md",
    },
    {
        "ref": {"kind": "plugin", "name": "calibration"},
        "capability_name": "calibration",
        "capability_kind": "plugin",
        "display_name": "波长校准",
        "content_status": "readable",
        "description": "用校准片的标准峰位估计测量漂移。",
        "entrypoint": "manifest.json",
    },
]
ENVIRONMENTS = [
    {
        "reference": {"id": "spectra", "version": "3.12"},
        "backend_id": "local",
        "kind": "python",
        "enabled": True,
        "available": True,
        "binding": {"python": "demo/spectra/bin/python", "writable_root": "demo/spectra"},
    }
]
SCHEDULES = [
    {"spec": {
        "id": "calibrate",
        "title": "核对校准片记录",
        "session_id": "DEMO01",
        "enabled": False,
        "trigger": {"kind": "calendar", "timezone": "Asia/Shanghai", "hour": 9,
                    "minute": 30, "weekdays": [1, 3, 5]},
        "target": {"kind": "research", "operation": "message"},
    }},
    {"spec": {
        "id": "repeats",
        "title": "检查样品 B 的重复测量",
        "session_id": "DEMO01",
        "enabled": True,
        "trigger": {"kind": "interval", "every_ms": 3600000},
        "target": {"kind": "research", "operation": "task"},
    }, "next_due_ms": int(time.time() * 1000) + 3600000},
]


def lookup(p, query):
    """Pass the two Knowledge read requests' JSON query as {'query': [text]}."""
    if p == "/v1/execution-environments":
        return ENVIRONMENTS
    if p == "/v1/schedules":
        return SCHEDULES
    if p in ("/v1/research/knowledge/library/list", "/v1/research/knowledge/query"):
        data = MATERIALS
        keys = ("title", "summary", "excerpt") if p.endswith("/query") else ("title",)
    elif p.startswith("/v1/research/sessions/") and p.endswith("/extensions") and query.get("action") == ["catalog"]:
        data = CAPABILITIES
        keys = ("display_name", "description", "capability_name")
    else:
        return None
    terms = query.get("query", [""])[0].casefold().split()
    items = []
    for item in data:
        text = " ".join(item[key] for key in keys).casefold()
        if all(term in text for term in terms):
            row = item.copy()
            if p.endswith("/library/list"):
                row.pop("excerpt", None)
            items.append(row)
    return {"items": items}
