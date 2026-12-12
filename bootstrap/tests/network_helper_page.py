"""Drive the real local event stream and answers, including the fallback button."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from urllib.request import Request, urlopen
from urllib.error import HTTPError
from urllib.parse import urljoin, parse_qs, urlsplit

base, directory = sys.argv[1:]
home = Path(directory)
mode = (home / "mode").read_text()
choice = None
previous_callback = None


def post_answer(fields, status=204):
    request = Request(base + "answer", data=json.dumps(fields).encode(), headers={"Content-Type": "application/json"})
    try:
        with urlopen(request, timeout=5) as response:
            assert response.status == status
    except HTTPError as error:
        assert error.code == status


def assert_expired(callback):
    try:
        urlopen(callback + "?result=lc-network-v1%3Acheck", timeout=5)
        raise AssertionError("A cancelled check must reject its late receipt")
    except HTTPError as error:
        assert error.code == 409
    (home / "expired-check").write_text("rejected")


def choose_install():
    if not (home / "setup-choice").exists():
        (home / "setup-choice").write_text("user-selected")
    (home / "installed").write_text("yes")
    with (home / "helper-calls").open("a") as calls:
        calls.write("install\n")
    post_answer({"id": choice["id"], "index": 1})


def handle_handoff(event):
    global previous_callback
    callback = json.loads(parse_qs(urlsplit(event["url"]).query)["text"][0])["callback"]
    if previous_callback:
        assert_expired(previous_callback)
        return
    deadline = time.monotonic() + 5
    while not (home / "checking").exists() and time.monotonic() < deadline:
        time.sleep(0.01)
    assert (home / "checking").exists()
    previous_callback = callback
    if mode in ("cellular-to-wifi-on-retry", "cellular-to-wired-manual"):
        wired = mode == "cellular-to-wired-manual"
        (home / "internet-path").write_text("wired" if wired else "wifi")
        post_answer({"id": choice["id"], "index": 2 if wired else 0})
        return
    if mode == "immediate-add":
        choose_install()
    else:
        post_answer({"id": choice["id"], "index": 2 if mode == "immediate-manual" else 0})


def handle_update(event):
    assert choice and event["id"] == choice["id"]
    if event["ready"] and mode == "sharing-verified" and not (home / "setup-choice").exists():
        time.sleep(0.15)
        assert not (home / "airplane").exists(), "Verification must wait for the page while sharing"
        (home / "setup-choice").write_text("sharing-won")
        choose_install()
    elif event["ready"]:
        post_answer({"id": choice["id"], "automatic": True})
    else:
        expected = {"missing-helper": "仍未找到网络助手", "missing-without-callback": "未收到网络助手响应",
                    "incompatible-helper": "网络助手需要更新", "blocked-launch": "未收到网络助手响应"}
        assert event["title"] == expected[mode]
        assert not (home / "airplane").exists() and not (home / "wifi-off").exists()
        (home / "setup-choice").write_text("after-check")
        choose_install()


with urlopen(base + "events", timeout=65) as events:
    for raw in events:
        if not raw.startswith(b"data: "):
            continue
        event = json.loads(raw[6:])
        if event.get("t") == "handoff" and mode in ("immediate-manual", "immediate-add", "retry-late",
                                               "cellular-to-wifi-on-retry", "cellular-to-wired-manual"):
            handle_handoff(event)
        if event.get("t") == "choice_update":
            handle_update(event)
            continue
        if event.get("t") == "answered" and previous_callback:
            assert_expired(previous_callback)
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
        if mode == "wifi-pairing-handshake" and event["kind"] == "ready":
            assert event["question"] != "添加网络助手"
            answer["go"] = True
            post_answer(answer)
            continue
        if event["kind"] == "choose":
            choice = event
            assert event["question"] == "三合一网络助手"
            assert event["options"] == ["打开快捷指令", "安装快捷指令", "手动连接"]
            assert event["canGoBack"] is False
            assert event["automatic"] is True
            (home / "initial-choice").write_text("available-during-check")
            continue
        assert event["kind"] == "ready" and event["question"] == "添加网络助手"
        answer["go"] = True
        post_answer(answer)
