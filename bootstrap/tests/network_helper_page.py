"""Drive the real local event stream and answers, including the fallback button."""
import json
import os
from pathlib import Path
import subprocess
import sys
from urllib.request import Request, urlopen

base, directory = sys.argv[1:]
home = Path(directory)
mode = (home / "mode").read_text()
with urlopen(base + "events", timeout=65) as events:
    for raw in events:
        if not raw.startswith(b"data: "):
            continue
        event = json.loads(raw[6:])
        if event.get("t") == "handoff" and mode == "native-launch-refused":
            subprocess.run([str(home / "stub-bin/apple-open"), event["url"], "--compact"],
                           env={**os.environ, "SIBOOT_HELPER_BUTTON": "1"}, check=True, timeout=8,
                           stdout=subprocess.DEVNULL)
        if event.get("t") != "ask":
            continue
        answer = {"id": event["id"]}
        if event["kind"] == "choose":
            assert event["question"] == "未收到网络助手响应"
            answer["index"] = 0
        else:
            assert event["kind"] == "ready" and event["question"] == "添加网络助手"
            answer["go"] = True
        request = Request(base + "answer", data=json.dumps(answer).encode(),
                          headers={"Content-Type": "application/json"})
        with urlopen(request, timeout=5) as response:
            assert response.status == 204
