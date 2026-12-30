#!/usr/bin/env python3
"""Interactive local sample for the compiled terminal client. No model or installed service."""
import json
import math
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import demo_projects as projects
import demo_resources

SESSION = "DEMO01"
ROOT = "Sessions/" + SESSION
GOAL = "比较样品 A 与 B 的峰位，判断两组记录能否支持差异结论。"
TITLE = "本地演示 · 样品对照"
FILE = ROOT + "/deliverables/测量 B.csv"
SAVED = ["wavelength_nm,A,B"]
TABLE = ["wavelength_nm,A,B"]
for nm in range(1480, 1581):
    a = math.exp(-0.5 * ((nm - 1524.3) / 6.0) ** 2)
    b = math.exp(-0.5 * ((nm - 1527.1) / 6.0) ** 2)
    saved_b = math.exp(-0.5 * ((nm - 1526.0) / 6.0) ** 2)
    SAVED.append(f"{nm},{a:.5f},{saved_b:.5f}")
    TABLE.append(f"{nm},{a:.5f},{b:.5f}")
FILES = {
    FILE: "\n".join(TABLE) + "\n",
    ROOT + "/notes/说明.md": "这是一组生成的演示数据。\nF4 打开结果目录，回车查看曲线，p 切换数值。\n",
}
HISTORY = """从这里开始上翻。示例用两条高斯曲线演示长文本、中文文件名和结果预览。
波长 nm    样品 A     样品 B
""" + "\n".join(row.replace(",", "      ") for row in TABLE[1::2])
ANSWER = """## 样品对照  ·  本地演示

**结论：** 两个峰的中心相差约 2.8 nm。现有示例缺少样品 B 的第三次重复测量，还无法判断差异是否来自仪器漂移。

峰位       A   1524.3 nm      B   1527.1 nm
重复数     A        3 次      B        2 次

[测量表](workspace:///Sessions/DEMO01/deliverables/%E6%B5%8B%E9%87%8F%20B.csv)

## 试一试

滚轮或 ↑↓ 回看上方测量数据，End 返回这里。
按 → 查看研究轨迹，再按 → 单独提问。Esc 回到研究会话。
F1 或 Tab 切换项目、会话和资源。F6 查看工具。
F4 打开结果，按 s 再回车看原始曲线，c 对比现稿。

演示数据和观测回复由本地生成。输入 /exit 退出。"""


def seed():
    study = projects.create(GOAL, "spectra", TITLE, "running")
    projects.message(study, "SessionSpirit", HISTORY)
    projects.message(study, "SessionSpirit", "两组数据的采样区间一致。先比较峰位，再检查仪器漂移。")
    projects.message(study, "Agent1", ANSWER)
    study.update(
        steps=[dict(id="step-1", ordinal=1, status="committed", role="Agent1", run_id="sample",
                    session_id=SESSION, phase="Explore", tool_count=1,
                    outputs=dict(files=[dict(path=FILE, mode="snapshot", snapshot_id="sample-v1",
                                              snapshot_path="deliverables/测量 B.csv")])),
               dict(id="step-2", ordinal=2, status="running", role="Agent2", run_id="demo",
                    session_id=SESSION, phase="Explore", tool_count=0)],
        runs=[dict(id="prep", purpose="initial_dialogue", actor="SessionSpirit",
                   status="completed", location=dict(initial=True))],
        budget={"known_tokens_used": 18320},
        main_run=dict(id="demo", actor="Agent2", status="running", kind="core",
                      phase="Explore", step_number=2),
    )
    projects.answer(SESSION, "目前的结论可靠吗？", "可以描述两条曲线的峰位差。缺少同期校准片，仍需排除仪器漂移。")
    projects.create("复核校准片的参考峰位和仪器漂移。", "spectra", "仪器漂移复核", "completed")


def listing(folder):
    contents = {}
    for path, text in FILES.items():
        if path.startswith(folder + "/"):
            relative = path[len(folder) + 1:]
            child = folder + "/" + relative.split("/")[0]
            directory = "/" in relative
            contents[child] = dict(path=child, kind="directory" if directory else "file",
                                   size_bytes=0 if directory else len(text.encode()))
    return dict(path=folder, entries=list(contents.values()), truncated=False)


def lookup(path, query, body):
    if body is not None:
        if path in ("/v1/research/knowledge/library/list", "/v1/research/knowledge/query"):
            return demo_resources.lookup(path, {"query": [body.get("query", "")]})
        return projects.lookup(path, query, body)

    if path == "/v1/capabilities":
        return dict(protocol=1, workspace_root="workspace", workspace_mode="single",
                    tools=[], model_providers=[])
    if path.endswith("/auth/session"):
        return {"user": {"id": "demo"}}
    file = query.get("path", [""])[0].rstrip("/")
    if path == "/v1/files":
        return listing(file)
    if path == "/v1/files/read":
        if "snapshot_id" in query:
            if query["snapshot_id"] != ["sample-v1"] or file != "deliverables/测量 B.csv":
                return None
            data = ("\n".join(SAVED) + "\n").encode()
        elif file in FILES:
            data = FILES[file].encode()
        else:
            return None
        return dict(path=file, offset=0, data=list(data), total_bytes=len(data),
                    next_offset=len(data), truncated=False)
    if path.startswith(projects.SESSIONS + "/" + SESSION + "/"):
        if path.endswith("/progress"):
            report = dict(summary="已比较峰位。仍缺少一次重复测量。", next=["读取校准片，估计仪器漂移。"])
            return dict(session_id=SESSION, record=dict(landscape=report))
        if path.endswith("/steps/step-1"):
            return projects.STUDIES[SESSION]["steps"][0]
        if path.endswith("/tool-history"):
            return dict(items=[dict(sequence=1, actor="Agent1", status="completed", name="read",
                                    title=FILE, tool_call_id="sample-table", run_id="sample")])
        if path.endswith("/tool-history/sample/sample-table"):
            text = json.dumps(dict(content=FILES[FILE], path=FILE), ensure_ascii=False)
            return dict(call=dict(name="read", arguments=dict(path=FILE)),
                        result=dict(is_error=False, content=[dict(type="text", text=text)]))
    resources = demo_resources.lookup(path, query)
    return resources if resources is not None else projects.lookup(path, query)


class Sample(BaseHTTPRequestHandler):
    # Let concurrent requests see a complete reply or study update.
    lock = threading.Lock()
    replies = {}

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.reply(None)

    def do_POST(self):
        self.reply(json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}"))

    def reply(self, body):
        url = urlsplit(self.path)
        command = (body or {}).get("command_id")
        key = (url.path, command)
        with self.lock:
            data = self.replies.get(key)
            if data is None:
                result = lookup(url.path, parse_qs(url.query), body)
                if result is None:
                    self.send_error(405, "This operation is unavailable in the offline preview.")
                    return
                data = json.dumps(result, ensure_ascii=False).encode()
                if command:
                    self.replies[key] = data
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass


def main():
    if len(sys.argv) != 2 or not (sys.stdin.isatty() and sys.stdout.isatty()):
        sys.exit("Run in a terminal with python3 -B preview.py PATH_TO_CLI")
    binary = Path(sys.argv[1]).expanduser().resolve(strict=True)
    seed()
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Sample) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        host = f"http://127.0.0.1:{server.server_port}"
        env = dict(HOME=tmp, PATH=os.environ.get("PATH", "/usr/bin:/bin"), LANG="C.UTF-8",
                   TERM=os.environ.get("TERM", "xterm-256color"))
        if os.name == "nt":
            env["SYSTEMROOT"] = os.environ["SYSTEMROOT"]
        try:
            args = [str(binary), "--host", host, "--data-dir", tmp, "chat", "--session", SESSION]
            return subprocess.call(args, cwd=tmp, env=env)
        finally:
            server.shutdown()


if __name__ == "__main__":
    sys.exit(main())
