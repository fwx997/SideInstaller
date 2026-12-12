#!/usr/bin/env python3
"""A native URL bridge fixture; no device settings or external servers are used."""
import json
import os
from pathlib import Path
import sys
import time
import http.client
from urllib.parse import parse_qs, urlsplit, urlencode
from urllib.request import urlopen

home = Path(__file__).resolve().parent.parent
url = urlsplit(sys.argv[1])
mode = (home / "mode").read_text()
is_button = os.environ.get("SIBOOT_HELPER_BUTTON") == "1"
opened = mode != "native-launch-refused" or is_button
if opened:
    if url.scheme == "https":
        raise AssertionError("Helper installation must never request an external download")
    else:
        query = parse_qs(url.query)
        assert url.scheme == "shortcuts" and query["name"] == ["三合一网络助手"]
        supplied = json.loads(query["text"][0])
        operation = supplied["operation"]
    with (home / "helper-calls").open("a") as out:
        out.write(operation + "\n")
    callback = supplied["callback"]
    assert urlsplit(callback).hostname == "127.0.0.1"
    with (home / "helper-tokens").open("a") as out:
        out.write(callback.split("/")[-2] + "\n")
    calls = (home / "helper-calls").read_text()
    if operation == "check" and calls == "check\n" and mode in ("immediate-manual", "immediate-add", "retry-late", "blocked-launch", "cellular-to-wifi-on-retry", "cellular-to-wired-manual"):
        (home / "checking").touch()
        time.sleep(30)
    if mode == "missing-helper" and not (home / "installed").exists():
        error_url = urlsplit(query["x-error"][0])
        connection = http.client.HTTPConnection(error_url.hostname, error_url.port, timeout=5)
        connection.request("GET", error_url.path + "?" + urlencode({"errorMessage": "Shortcut not found"}))
        assert connection.getresponse().status == 303
        connection.close()
    if operation != "install" and (home / "installed").exists():
        if operation == "check" and mode == "cellular-to-wifi-before-prepare":
            (home / "internet-path").write_text("wifi")
        if operation == "check" and mode == "cellular-to-unknown-before-prepare":
            (home / "internet-path").write_text("unknown")
        if operation == "tunnel-prepare":
            (home / "airplane").touch()
            (home / "wifi-off").touch()
        if operation == "tunnel-restore":
            (home / "airplane").unlink(missing_ok=True)
        protocol = "lc-network-v0" if (home / "installed").read_text() == "outdated" else "lc-network-v1"
        with urlopen(callback + "?result=" + protocol + "%3A" + operation, timeout=5) as response:
            assert response.status == 200
print(json.dumps({"ok": True, "tool": "apple-open", "action": "open", "data": {"opened": opened}}))
