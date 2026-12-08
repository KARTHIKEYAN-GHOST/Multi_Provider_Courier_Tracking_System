"""The `courier` command-line tool (Phase 3), against a fake Engine on 127.0.0.1.

The tool is one standard-library file at the repository root without a .py extension; it is
loaded here by path. The fake Engine records every request it receives, so a test can say that
nothing at all was sent.
"""

from __future__ import annotations

import base64
import importlib.machinery
import importlib.util
import json
import os
import stat
import sys
import threading
from collections.abc import Callable, Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parents[2]
_loader = importlib.machinery.SourceFileLoader("courier_cli", str(ROOT / "courier"))
_spec = importlib.util.spec_from_loader("courier_cli", _loader)
assert _spec is not None
cli = importlib.util.module_from_spec(_spec)
_loader.exec_module(cli)

KEY = "ctk_0123456789ab_" + "f" * 64
REQUEST_ID = "0193a1b2-0000-7000-8000-000000000001"
CHALLENGE_ID = "0193a1b2-cccc-7000-8000-000000000002"

Reply = tuple[int, Any, dict[str, str]]


class Fake:
    """An Engine that answers with `route(method, path, body)` and records every request."""

    def __init__(self, route: Callable[[str, str, Any], Reply]) -> None:
        self.route = route
        self.requests: list[dict[str, Any]] = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def _serve(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                body = json.loads(raw) if raw else None
                fake.requests.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        "body": body,
                        "authorization": self.headers.get("Authorization"),
                        "user_agent": self.headers.get("User-Agent"),
                    }
                )
                status, answer, headers = fake.route(self.command, self.path, body)
                data = b"" if answer is None else json.dumps(answer).encode()
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = do_PUT = do_DELETE = _serve

            def log_message(self, format: str, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture
def engine() -> Iterator[Callable[[Callable[[str, str, Any], Reply]], Fake]]:
    started: list[Fake] = []

    def start(route: Callable[[str, str, Any], Reply]) -> Fake:
        fake = Fake(route)
        started.append(fake)
        return fake

    yield start
    for fake in started:
        fake.close()


@pytest.fixture(autouse=True)
def home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """A home of the test's own: no real key file is ever read or written."""
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.chdir(tmp_path)
    return tmp_path


def env(fake: Fake, **extra: str) -> dict[str, str]:
    return {"COURIER_URL": fake.url, "COURIER_API_KEY": KEY, **extra}


def view(**fields: Any) -> dict[str, Any]:
    base = {
        "id": REQUEST_ID,
        "provider_code": "skyking",
        "provider_name": "Sky King",
        "tracking_number": "SK123456",
        "stage": "searching_site",
        "message": "Looking for Sky King's website.",
        "last_event_at": None,
    }
    return {**base, **fields}


def answers(prompts: dict[str, str]) -> Callable[[str], str]:
    """A stand-in for input/getpass that answers by the prompt's beginning."""

    def ask(prompt: str = "") -> str:
        for start, value in prompts.items():
            if prompt.startswith(start):
                return value
        return ""

    return ask


# --------------------------------------------------------------------------- the key


def test_the_key_is_never_read_from_the_command_line(engine: Any) -> None:
    fake = engine(lambda m, p, b: (201, view(), {}))
    code = cli.main(["track", "Sky King", "SK123456", "--key", "X"], env(fake))
    assert code == 2
    assert fake.requests == []


def _key_file(home: Path, mode: int) -> Path:
    path = home / ".config" / "courier" / "key"
    path.parent.mkdir(parents=True, mode=0o700)
    path.write_text(KEY + "\n")
    path.chmod(mode)
    return path


def test_a_group_readable_key_file_is_refused(engine: Any, home: Path, capsys: Any) -> None:
    fake = engine(lambda m, p, b: (200, {"items": [], "next_cursor": None}, {}))
    _key_file(home, 0o640)
    assert cli.main(["list"], {"COURIER_URL": fake.url}) == 1
    assert "chmod 600" in capsys.readouterr().err
    assert fake.requests == []


def test_a_symlinked_key_file_is_refused(engine: Any, home: Path) -> None:
    fake = engine(lambda m, p, b: (200, {"items": [], "next_cursor": None}, {}))
    target = home / "elsewhere"
    target.write_text(KEY)
    target.chmod(0o600)
    link = home / ".config" / "courier" / "key"
    link.parent.mkdir(parents=True, mode=0o700)
    link.symlink_to(target)
    assert cli.main(["list"], {"COURIER_URL": fake.url}) == 1
    assert fake.requests == []


def test_a_key_file_readable_only_by_its_owner_is_used(engine: Any, home: Path) -> None:
    fake = engine(lambda m, p, b: (200, {"items": [], "next_cursor": None}, {}))
    _key_file(home, 0o600)
    assert cli.main(["list"], {"COURIER_URL": fake.url}) == 0
    assert fake.requests[0]["authorization"] == f"Bearer {KEY}"
    assert fake.requests[0]["user_agent"] == "courier-cli/1"


def test_login_writes_the_key_readable_only_by_its_owner(
    engine: Any, home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = engine(lambda m, p, b: (200, {"items": [], "next_cursor": None}, {}))
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": KEY)
    assert cli.main(["login"], {"COURIER_URL": fake.url}) == 0
    path = home / ".config" / "courier" / "key"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700
    assert path.read_text().strip() == KEY
    assert fake.requests[0]["path"] == "/v1/tracking-requests?limit=1"


def test_login_refuses_a_key_the_server_refuses(
    engine: Any, home: Path, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    error = {"error": {"code": "unauthorized", "message": "authentication required"}}
    fake = engine(lambda m, p, b: (401, error, {}))
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": "wrong")
    assert cli.main(["login"], {"COURIER_URL": fake.url}) == 1
    assert "authentication required" in capsys.readouterr().err
    assert not (home / ".config" / "courier" / "key").exists()


# --------------------------------------------------------------------------- the connection


def test_a_redirect_never_carries_the_key_to_another_host(engine: Any) -> None:
    other = engine(lambda m, p, b: (200, {"items": []}, {}))
    fake = engine(lambda m, p, b: (302, None, {"Location": other.url + "/v1/tracking-requests"}))
    assert cli.main(["list"], env(fake)) == 1
    assert len(fake.requests) == 1
    assert other.requests == []


def test_plain_http_to_a_remote_host_is_refused_without_the_override(capsys: Any) -> None:
    assert cli.main(["list"], {"COURIER_URL": "http://engine.example.com", "COURIER_API_KEY": KEY}) == 1
    assert "plain http" in capsys.readouterr().err
    allowed = {"COURIER_URL": "http://engine.example.com:8080", "COURIER_ALLOW_HTTP": "1"}
    assert cli.server_url(allowed) == "http://engine.example.com:8080"
    assert "warning" in capsys.readouterr().err
    assert cli.server_url({"COURIER_URL": "https://engine.example.com/"}) == "https://engine.example.com"
    assert cli.server_url({"COURIER_URL": "http://[::1]:8080"}) == "http://[::1]:8080"
    for bad in [
        "https://user:pw@engine.example.com",
        "https://engine.example.com/api",
        "https://engine.example.com?x=1",
        "ftp://engine.example.com",
    ]:
        with pytest.raises(cli.Failure):
            cli.server_url({"COURIER_URL": bad})


def test_server_text_with_terminal_escapes_is_printed_clean(engine: Any, capsys: Any) -> None:
    evil = "IN TRANSIT\x1b]0;pwn\x07 ‮moc.live‬"

    def route(method: str, path: str, body: Any) -> Reply:
        if path.startswith(f"/v1/tracking-requests/{REQUEST_ID}/events"):
            return 200, {"items": [{"raw_status": evil, "occurred_at": "2026-12-08T10:00:00Z"}]}, {}
        return 200, view(message="Status: in transit.\x1b[2J"), {}

    fake = engine(route)
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "IN TRANSIT" in printed
    for bad in ["\x1b", "\x07", "‮", "‬"]:
        assert bad not in printed
    assert cli.clean("a\nb\tc\x85d") == "a\nbcd"
    assert len(cli.clean("x" * 5000)) == 2000


# --------------------------------------------------------------------------- track


def test_track_with_extra_sends_hidden_values_only_in_the_body(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(lambda m, p, b: (201, view(secrets_held=["api_key", "password"]), {}))
    hidden: list[str] = []

    def secret(prompt: str = "") -> str:
        hidden.append(prompt)
        return {"API key": "HIDDEN-KEY-1", "Password": "HIDDEN-PASSWORD-2"}.get(prompt.split(" (")[0], "")

    monkeypatch.setattr(cli.getpass, "getpass", secret)
    monkeypatch.setattr(
        "builtins.input",
        answers({"Username": "me@example.com", "Other tracking": "SK2, SK3", "Link": ""}),
    )
    argv = ["track", "Sky", "King", "SK123456", "--ref", "order 7", "--extra"]
    assert cli.main(argv, env(fake)) == 0
    body = fake.requests[0]["body"]
    assert body["provider_name"] == "Sky King"
    assert body["tracking_number"] == "SK123456"
    assert body["reference"] == "order 7"
    assert body["extras"] == {
        "username": "me@example.com",
        "api_key": "HIDDEN-KEY-1",
        "password": "HIDDEN-PASSWORD-2",
        "extra_tracking_numbers": ["SK2", "SK3"],
    }
    assert [p.split(" (")[0] for p in hidden] == [
        "API key",
        "Token",
        "Password",
        "Client secret",
        "Account or customer code",
    ]
    out = capsys.readouterr().out
    assert "HIDDEN" not in out
    assert "HIDDEN" not in " ".join(argv)
    assert f"Request {REQUEST_ID}  Sky King  SK123456" in out


def _did_you_mean(method: str, path: str, body: Any) -> Reply:
    if "provider_code" in body or body.get("new_courier"):
        return 201, view(), {}
    return (
        409,
        {
            "error": {
                "code": "did_you_mean",
                "message": "Did you mean one of these couriers?",
                "details": {"candidates": [{"code": "skyking", "name": "Sky King"}]},
            }
        },
        {},
    )


@pytest.mark.parametrize(
    ("choice", "sent"), [("1", {"provider_code": "skyking"}), ("n", {"new_courier": True})]
)
def test_did_you_mean_lets_the_user_pick_or_say_new(
    engine: Any, monkeypatch: pytest.MonkeyPatch, choice: str, sent: dict[str, Any]
) -> None:
    fake = engine(_did_you_mean)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    monkeypatch.setattr("builtins.input", lambda prompt="": choice)
    assert cli.main(["track", "SkyKimg", "SK123456"], env(fake)) == 0
    assert len(fake.requests) == 2
    for name, value in sent.items():
        assert fake.requests[1]["body"][name] == value


def test_did_you_mean_exits_3_when_not_interactive(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_did_you_mean)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: False, raising=False)
    assert cli.main(["track", "SkyKimg", "SK123456"], env(fake)) == 3
    assert len(fake.requests) == 1
    assert "Sky King (skyking)" in capsys.readouterr().out


def test_track_needs_a_name_and_a_number(engine: Any) -> None:
    fake = engine(lambda m, p, b: (201, view(), {}))
    assert cli.main(["track", "SK123456"], env(fake)) == 2
    assert fake.requests == []


# --------------------------------------------------------------------------- challenges


def _challenge(image: bool, fields: list[dict[str, Any]] | None = None) -> Callable[[str, str, Any], Reply]:
    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST":
            return 202, {"status": "answered"}, {}
        answer: dict[str, Any] = {
            "id": CHALLENGE_ID,
            "kind": "captcha",
            "prompt": "Type the letters",
            "fields": fields,
        }
        if image:
            answer["image"] = {"content_type": "image/png", "data": base64.b64encode(b"PNGDATA").decode()}
        return 200, answer, {}

    return route


def test_answer_saves_the_picture_without_overwriting_a_file(
    engine: Any, home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = engine(_challenge(image=True))
    monkeypatch.setattr("builtins.input", lambda prompt="": "abcd")
    picture = home / f"challenge-{CHALLENGE_ID[:8]}.png"
    picture.write_bytes(b"mine")
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 1
    assert picture.read_bytes() == b"mine"
    assert all(r["method"] == "GET" for r in fake.requests)
    picture.unlink()
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    assert picture.read_bytes() == b"PNGDATA"
    assert stat.S_IMODE(picture.stat().st_mode) == 0o600
    assert fake.requests[-1]["body"] == {"response": "abcd"}


def test_answer_hides_secret_fields(engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any) -> None:
    fields = [
        {"name": "username", "label": "User name", "secret": False},
        {"name": "password", "label": "Password"},
        {"name": "otp", "label": "One-time code", "optional": True},
    ]
    fake = engine(_challenge(image=False, fields=fields))
    hidden: list[str] = []

    def secret(prompt: str = "") -> str:
        hidden.append(prompt)
        return "PW-SECRET" if prompt.startswith("Password") else ""

    monkeypatch.setattr(cli.getpass, "getpass", secret)
    monkeypatch.setattr("builtins.input", answers({"User name": "me"}))
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    assert hidden == ["Password: ", "One-time code: "]
    assert fake.requests[-1]["body"] == {"answer": {"username": "me", "password": "PW-SECRET"}}
    out = capsys.readouterr().out
    assert "PW-SECRET" not in out
    assert "Answer sent." in out


# --------------------------------------------------------------------------- approve / reject


def _discoveries(items: list[dict[str, Any]]) -> Callable[[str, str, Any], Reply]:
    def route(method: str, path: str, body: Any) -> Reply:
        if path == "/v1/discoveries":
            return 200, {"items": items}, {}
        if path.endswith("/approve"):
            return 200, {"code": "skyking", "host": "skyking.example"}, {}
        if path.endswith("/confirm"):
            return 200, {"code": "skyking", "held_secrets_released": 1}, {}
        return 200, {"code": "skyking", "status": "building", "discovery": "searching"}, {}

    return route


WAITING = {
    "code": "skyking",
    "name": "Sky King",
    "discovery": "waiting",
    "discovered_url": "https://skyking.example/",
    "evidence": {
        "source": "wikidata",
        "official_website": "https://skyking.example",
        "page_title": "Sky King",
    },
    "held_secrets": False,
    "confirm_needed": False,
}


def test_approve_matches_one_courier_by_name_and_asks_first(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    other = {**WAITING, "code": "skyqueen", "name": "Sky Queen"}
    fake = engine(_discoveries([WAITING, other]))
    asked: list[str] = []

    def no(prompt: str = "") -> str:
        asked.append(prompt)
        return "n"

    monkeypatch.setattr("builtins.input", no)
    assert cli.main(["approve", "sky-KING"], env(fake)) == 1
    assert asked == ["Approve https://skyking.example/ for Sky King? [y/N] "]
    assert [r["method"] for r in fake.requests] == ["GET"]
    monkeypatch.setattr("builtins.input", lambda prompt="": "y")
    assert cli.main(["approve", "Sky King"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/skyking/discovery/approve"
    assert fake.requests[-1]["body"] == {}
    printed = capsys.readouterr().out
    assert "Found by  wikidata" in printed
    assert "Official  https://skyking.example" in printed
    # Nothing matches, or the name is not given: nothing is sent.
    assert cli.main(["approve", "nobody"], env(fake)) == 1
    assert cli.main(["approve"], env(fake)) == 2


def test_approve_uses_confirm_for_held_secrets(engine: Any) -> None:
    in_use = {**WAITING, "discovery": "approved", "held_secrets": True, "confirm_needed": True}
    fake = engine(_discoveries([in_use]))
    assert cli.main(["approve", "skyking", "--yes"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/skyking/discovery/confirm"
    assert fake.requests[-1]["method"] == "POST"


def test_reject_sends_the_reason(engine: Any) -> None:
    fake = engine(_discoveries([WAITING]))
    assert cli.main(["reject", "skyking", "--reason", "a shop", "--yes"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/skyking/discovery/reject"
    assert fake.requests[-1]["body"] == {"reason": "a shop"}


def test_help_and_an_unknown_command(capsys: Any) -> None:
    assert cli.main([], {}) == 0
    assert "courier track" in capsys.readouterr().out
    assert cli.main(["frobnicate"], {}) == 2


def test_list_shows_who_asked_in_the_organization_view(engine: Any, capsys: Any) -> None:
    item = view(requested_by="one@a.example.com", stage="tracked")
    fake = engine(lambda m, p, b: (200, {"items": [item], "next_cursor": None}, {}))
    assert cli.main(["list", "--all"], env(fake)) == 0
    assert "scope=organization" in fake.requests[0]["path"]
    printed = capsys.readouterr().out
    assert "BY" in printed
    assert "one@a.example.com" in printed
    assert REQUEST_ID[:8] in printed


def test_the_tool_is_executable_and_uses_only_the_standard_library() -> None:
    path = ROOT / "courier"
    assert os.access(path, os.X_OK)
    assert path.read_text().startswith("#!/usr/bin/env python3\n")
    imported = {
        line.split()[1].split(".")[0]
        for line in path.read_text().splitlines()
        if line.startswith(("import ", "from ")) and not line.startswith("from __future__")
    }
    assert imported <= set(sys.stdlib_module_names)
