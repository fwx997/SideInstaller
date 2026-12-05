"""Drive the real local event stream and answers, including the fallback button."""
import json
import os
from pathlib import Path
import subprocess
import sys
from urllib.request import Request, urlopen
from urllib.error import HTTPError
from urllib.parse import urljoin

base, directory = sys.argv[1:]
home = Path(directory)
mode = (home / "mode").read_text()
with urlopen(base + "events", timeout=65) as events:
    for raw in events:
        if not raw.startswith(b"data: "):
            continue
        event = json.loads(raw[6:])
        if event.get("t") == "ask" and event.get("file"):
            address = urljoin(base, event["file"]["url"])
            assert address.startswith(base + "helper/"), "The file must come from this local installer"
            with urlopen(address, timeout=5) as response:
                assert response.read() == b"AEA1signed-shortcut-fixture"
                assert response.headers["Content-Type"] == "application/octet-stream"
                assert response.headers["X-Content-Type-Options"] == "nosniff"
            token = event["file"]["url"].split("/")[1]
            wrong = address.replace(token, "00000000-0000-0000-0000-000000000000")
            try:
                urlopen(wrong, timeout=5)
                raise AssertionError("Stale export token must fail")
            except HTTPError as error:
                assert error.code == 404
            (home / "export-url").write_text(address)
        if event.get("t") == "handoff" and mode == "native-launch-refused":
            subprocess.run([str(home / "stub-bin/apple-open"), event["url"], "--compact"],
                           env={**os.environ, "SIBOOT_HELPER_BUTTON": "1"}, check=True, timeout=8,
                           stdout=subprocess.DEVNULL)
        if event.get("t") != "ask":
            continue
        answer = {"id": event["id"]}
        if event["kind"] == "choose" and event["question"] == "三合一网络助手":
            assert not (home / "helper-calls").exists(), "First choice must precede any shortcut launch"
            assert event["options"] == ["打开快捷指令", "安装快捷指令", "手动连接"]
            assert event["canGoBack"] is False
            answer["index"] = 1 if mode == "install-before-check" else 0
            (home / "initial-choice").write_text("before-launch")
        elif event["kind"] == "choose":
            assert event["question"] == "未收到网络助手响应"
            answer["index"] = 0
        else:
            assert event["kind"] == "ready" and event["question"] == "添加网络助手"
            answer["go"] = True
        if event.get("file") and answer.get("index") == event["file"]["index"]:
            (home / "installed").write_text("yes")
            with (home / "helper-calls").open("a") as calls:
                calls.write("install\n")
        request = Request(base + "answer", data=json.dumps(answer).encode(),
                          headers={"Content-Type": "application/json"})
        with urlopen(request, timeout=5) as response:
            assert response.status == 204
