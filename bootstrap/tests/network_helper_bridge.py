#!/usr/bin/env python3
"""A native URL bridge fixture; no device settings or external servers are used."""
import json
import os
from pathlib import Path
import sys
from urllib.parse import parse_qs, urlsplit
from urllib.request import urlopen

home = Path(__file__).resolve().parent.parent
url = urlsplit(sys.argv[1])
mode = (home / "mode").read_text()
is_button = os.environ.get("SIBOOT_HELPER_BUTTON") == "1"
opened = mode != "native-launch-refused" or is_button
if opened:
    if url.scheme == "https":
        assert url.hostname == "fwxx.fun" and url.path.endswith(".shortcut")
        (home / "installed").write_text("yes")
        operation = "install"
    else:
        query = parse_qs(url.query)
        assert url.scheme == "shortcuts" and query["name"] == ["三合一网络助手"]
        supplied = json.loads(query["text"][0])
        operation = supplied["operation"]
    with (home / "helper-calls").open("a") as out:
        out.write(operation + "\n")
    if operation != "install" and (home / "installed").exists():
        if operation == "tunnel-prepare":
            (home / "airplane").touch()
            (home / "wifi-off").touch()
        if operation == "tunnel-restore":
            (home / "airplane").unlink(missing_ok=True)
        callback = supplied["callback"]
        assert urlsplit(callback).hostname == "127.0.0.1"
        with urlopen(callback + "?result=lc-network-v1%3A" + operation, timeout=5) as response:
            assert response.status == 200
print(json.dumps({"ok": True, "tool": "apple-open", "action": "open", "data": {"opened": opened}}))
