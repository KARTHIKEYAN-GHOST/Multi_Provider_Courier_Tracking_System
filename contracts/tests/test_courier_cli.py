"""The `courier` command-line tool (Phase 3), against a fake Engine on 127.0.0.1.

The tool is one standard-library file at the repository root without a .py extension; it is
loaded here by path. The fake Engine records every request it receives, so a test can say that
nothing at all was sent.
"""

from __future__ import annotations

import base64
import datetime
import importlib.machinery
import importlib.util
import json
import os
import re
import stat
import struct
import sys
import tempfile
import threading
import urllib.parse
import zlib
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
                binary = self.headers.get("Content-Type") == "application/octet-stream"
                body = raw if binary else json.loads(raw) if raw else None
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
                if isinstance(answer, bytes):
                    data = answer
                else:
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
                # The Engine's own sentence, written for programs (error.rs, Suggest).
                "message": "Did you mean one of these couriers? Send provider_code, or "
                "new_courier: true if it is another one.",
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


# --------------------------------------------------------------------------- numbers (Phase 7)


@pytest.mark.parametrize(
    ("argv", "name", "number"),
    [
        (["Azeem", "Transport", "IND-67101", "(LR)"], "Azeem Transport", "IND-67101 (LR)"),
        (["Azeem", "Transport", "LR", "IND-67101"], "Azeem Transport", "LR IND-67101"),
        (["Azeem", "Transport", "LR:", "IND-67101"], "Azeem Transport", "LR: IND-67101"),
        (["Azeem Transport", "IND-67101 (LR)"], "Azeem Transport", "IND-67101 (LR)"),
        (["LR", "IND-67101"], "LR", "IND-67101"),
        # A label with its word, as couriers print it (review of Phase 7.3).
        (["Azeem", "LR", "No.", "12345"], "Azeem", "LR No. 12345"),
        (["Azeem", "Transport", "AWB", "Number", "12345"], "Azeem Transport", "AWB Number 12345"),
    ],
)
def test_a_label_beside_the_number_is_sent_with_it_as_typed(
    engine: Any, argv: list[str], name: str, number: str, capsys: Any
) -> None:
    fake = engine(lambda m, p, b: (201, view(tracking_number="IND-67101", number_type="LR"), {}))
    assert cli.main(["track", *argv], env(fake)) == 0
    body = fake.requests[0]["body"]
    assert (body["provider_name"], body["tracking_number"]) == (name, number)
    assert "force" not in body
    assert f"Request {REQUEST_ID}  Sky King  IND-67101 (LR)" in capsys.readouterr().out


def test_number_sends_one_value_with_its_spaces(engine: Any) -> None:
    fake = engine(lambda m, p, b: (201, view(), {}))
    assert cli.main(["track", "Sky", "King", "--number", "AB 12/34#5"], env(fake)) == 0
    body = fake.requests[0]["body"]
    assert (body["provider_name"], body["tracking_number"]) == ("Sky King", "AB 12/34#5")


def test_a_refused_number_shows_the_servers_rule(engine: Any, capsys: Any) -> None:
    answer = {
        "error": {
            "code": "validation_failed",
            "message": "tracking_number: may not contain control, invisible or text-direction characters",
            "details": {"field": "tracking_number"},
        }
    }
    fake = engine(lambda m, p, b: (422, answer, {}))
    assert cli.main(["track", "Sky King", "--number", "AB\u202e12"], env(fake)) == 1
    assert "courier: tracking_number: may not contain control" in capsys.readouterr().err


def _number_format(method: str, path: str, body: Any) -> Reply:
    if body.get("force"):
        return 201, view(), {}
    message = (
        "this does not look like a Sky King number (example: SK 1234/A): check it, or send it "
        "anyway with force=true (courier track --force)"
    )
    return 409, {"error": {"code": "number_format", "message": message, "example": "SK 1234/A"}}, {}


def test_the_format_question_resends_with_force_when_the_user_says_yes(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_number_format)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    monkeypatch.setattr("builtins.input", answers({"Send it anyway?": "y"}))
    assert cli.main(["track", "Sky King", "12345"], env(fake)) == 0
    assert [r["body"].get("force") for r in fake.requests] == [None, True]
    assert "example: SK 1234/A" in capsys.readouterr().out


def test_the_format_question_exits_3_when_not_a_terminal_and_force_skips_it(
    engine: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = engine(_number_format)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: False, raising=False)
    assert cli.main(["track", "Sky King", "12345"], env(fake)) == 3
    assert len(fake.requests) == 1
    assert cli.main(["track", "Sky King", "12345", "--force"], env(fake)) == 0
    assert fake.requests[-1]["body"]["force"] is True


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
    picture = home / f"challenge-{CHALLENGE_ID}.png"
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
    assert hidden == ["Password: ", "One-time code (optional: press Enter to skip): "]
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


# --------------------------------------------------------------------------- Phase 6

NEEDS_LOGIN = {
    "error": {
        "code": "needs_login",
        "message": "this courier needs a login, and your organization has none stored; your request "
        "is kept and starts once it is given",
        "request_id": REQUEST_ID,
        "kinds": ["api_key", "username"],
        "next": f"courier login-for {REQUEST_ID}",
    }
}


def _waiting_for_login(method: str, path: str, body: Any) -> Reply:
    if method == "POST" and path == "/v1/tracking-requests":
        return 409, NEEDS_LOGIN, {}
    if method == "GET" and path == f"/v1/tracking-requests/{REQUEST_ID}":
        return 200, view(stage="needs_login", message="Sky King needs a login (API key, username).",
                         credential_kinds=["api_key", "username"]), {}  # fmt: skip
    if method == "PUT":
        return 200, {"id": REQUEST_ID, "stage": "looking_up", "message": "Looking the parcel up.",
                     "secrets_held": sorted(body), "released": True}, {}  # fmt: skip
    return 404, {"error": {"code": "not_found", "message": "not found"}}, {}


def test_login_for_asks_only_the_requested_kinds_hidden(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_waiting_for_login)
    hidden: list[str] = []
    shown: list[str] = []

    def secret(prompt: str = "") -> str:
        hidden.append(prompt)
        return "HIDDEN-KEY-77"

    def visible(prompt: str = "") -> str:
        shown.append(prompt)
        return "ops@example.com"

    monkeypatch.setattr(cli.getpass, "getpass", secret)
    monkeypatch.setattr("builtins.input", visible)
    assert cli.main(["login-for", REQUEST_ID], env(fake)) == 0
    assert hidden == ["API key (hidden): "]
    assert shown == ["Username / email: "], "a user name is typed visibly, nothing else is asked"
    put = fake.requests[-1]
    assert (put["method"], put["path"]) == ("PUT", f"/v1/tracking-requests/{REQUEST_ID}/extras")
    assert put["body"] == {"api_key": "HIDDEN-KEY-77", "username": "ops@example.com"}
    assert "Stored encrypted. Looking the parcel up." in capsys.readouterr().out


def test_login_for_never_puts_a_value_on_argv_or_stdout(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_waiting_for_login)
    # A value given as an argument is refused before anything is sent.
    assert cli.main(["login-for", REQUEST_ID, "HIDDEN-KEY-77"], env(fake)) == 2
    assert fake.requests == []
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": "HIDDEN-KEY-77")
    monkeypatch.setattr("builtins.input", lambda prompt="": "")
    assert cli.main(["login-for", REQUEST_ID], env(fake)) == 0
    printed = capsys.readouterr()
    assert "HIDDEN-KEY-77" not in printed.out + printed.err
    # Nothing given: nothing sent.
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": "")
    sent = len(fake.requests)
    assert cli.main(["login-for", REQUEST_ID], env(fake)) == 1
    assert all(r["method"] != "PUT" for r in fake.requests[sent:])


@pytest.mark.parametrize("terminal", [False, True])
def test_track_on_409_needs_login_keeps_the_request_and_offers_login_for(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any, terminal: bool
) -> None:
    fake = engine(_waiting_for_login)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: terminal, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: terminal, raising=False)
    asked: list[str] = []

    def reply(prompt: str = "") -> str:
        asked.append(prompt)
        return "y" if prompt.startswith("Give it now") else "ops@example.com"

    monkeypatch.setattr("builtins.input", reply)
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": "HIDDEN-KEY-77")
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0, "the request exists"
    out = capsys.readouterr().out
    assert f"Request {REQUEST_ID} is kept." in out
    if terminal:
        # 2026-12-09: asked at once, no "give it now?" first, and the result is waited for.
        assert asked == ["Username / email: "]
        puts = [r for r in fake.requests if r["method"] == "PUT"]
        assert len(puts) == 1, "the login is asked once; the waiting does not ask it again at once"
        assert puts[0]["body"] == {"api_key": "HIDDEN-KEY-77", "username": "ops@example.com"}
        assert "HIDDEN-KEY-77" not in out
    else:
        assert asked == []
        assert f"courier login-for {REQUEST_ID}" in out
        assert [r["method"] for r in fake.requests] == ["POST"]


HOST_WAITING = {
    "code": "skyking", "name": "Sky King", "status": "building", "discovery": "approved",
    "pending_host": "api.partnerapi.com", "pending_host_source": "agent",
    "pending_host_note": "the AI asked for this host",
}  # fmt: skip


@pytest.mark.parametrize(
    ("use_as", "told"),
    [("doc", "read as plain text once, never sent a secret"), ("api", "may send the courier's login to it")],
)
def test_approve_host_needs_confirmation_and_shows_what_the_host_receives(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any, use_as: str, told: str
) -> None:
    def route(method: str, path: str, body: Any) -> Reply:
        if method == "GET":
            return 200, {"items": [HOST_WAITING]}, {}
        if body is None:
            return 200, {"code": "skyking", "rejected": True}, {}
        return 200, {"code": "skyking", "host": body["host"], "as": body["as"]}, {}

    fake = engine(route)
    monkeypatch.setattr("builtins.input", lambda prompt="": "n")
    argv = ["approve-host", "skyking", "api.partnerapi.com", "--as", use_as]
    assert cli.main(argv, env(fake)) == 1
    assert [r["method"] for r in fake.requests] == ["GET"], "nothing approved without a yes"
    out = capsys.readouterr().out
    assert told in out
    assert "the AI asked for this host" in out
    assert cli.main([*argv, "--yes"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/skyking/hosts/approve"
    assert fake.requests[-1]["body"] == {"host": "api.partnerapi.com", "as": use_as}
    # Another host than the one waiting, or another use: refused before anything is sent.
    sent = len(fake.requests)
    assert cli.main(["approve-host", "skyking", "evil.example", "--yes"], env(fake)) == 1
    assert cli.main(["approve-host", "skyking", "api.partnerapi.com", "--as", "all"], env(fake)) == 2
    assert all(r["method"] == "GET" for r in fake.requests[sent:])
    monkeypatch.setattr("builtins.input", lambda prompt="": "y")
    assert cli.main(["reject-host", "skyking"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/skyking/hosts/reject"


def test_server_text_in_pending_host_is_cleaned(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    hostile = {**HOST_WAITING, "pending_host": "api.partner\x1b]0;owned\x07api.com",
               "pending_host_note": "a user gave this link\x1b[2J‮"}  # fmt: skip
    fake = engine(lambda m, p, b: (200, {"items": [hostile]}, {}))
    monkeypatch.setattr("builtins.input", lambda prompt="": "n")
    cli.main(["reject-host", "skyking"], env(fake))
    shown = engine(
        lambda m, p, b: (
            200,
            view(stage="needs_host", pending_host="api.x\x1b[31m.com", credential_kinds=["api_key\x07"]),
            {},
        )
    )
    # Phase 9: the waiting host is the system's business, shown with --detail.
    cli.main(["show", REQUEST_ID, "--detail"], env(shown))
    out = capsys.readouterr().out
    assert "\x1b" not in out
    assert "\x07" not in out
    assert "‮" not in out
    assert "Waiting   for an administrator to allow" in out


# --------------------------------------------------------------------------- Phase 7: updates by hand


def _update_route(recorded: list[Any]) -> Callable[[str, str, Any], Reply]:
    def route(method: str, path: str, body: Any) -> Reply:
        if method == "GET" and path.startswith("/v1/tracking-requests?"):
            return 200, {"items": [view()], "next_cursor": None}, {}
        if method == "GET":
            return 200, view(), {}
        recorded.append(body)
        event = {"id": "e1", "raw_status": body.get("status", "NOTE"),
                 "raw_description": body["description"], "source": "manual",
                 "recorded_by": "me@a.example.com"}  # fmt: skip
        return 201, event, {}

    return route


def test_update_sends_the_description_status_place_and_time(engine: Any, capsys: Any) -> None:
    recorded: list[Any] = []
    fake = engine(_update_route(recorded))
    argv = ["update", REQUEST_ID[:8], "Reached Chennai hub", "--status", "in-transit",
            "--place", "Chennai", "--at", "2026-12-08T10:00:00+05:30"]  # fmt: skip
    assert cli.main(argv, env(fake)) == 0
    assert recorded == [
        {"description": "Reached Chennai hub", "status": "IN_TRANSIT", "place": "Chennai",
         "occurred_at": "2026-12-08T04:30:00Z"}
    ]  # fmt: skip
    assert fake.requests[-1]["path"] == f"/v1/tracking-requests/{REQUEST_ID}/updates"
    assert "Recorded for Sky King SK123456: IN_TRANSIT Reached Chennai hub" in capsys.readouterr().out


def test_update_takes_a_local_time_and_sends_it_in_utc(engine: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("TZ", "Asia/Kolkata")
    import time as _time

    _time.tzset()
    try:
        recorded: list[Any] = []
        fake = engine(_update_route(recorded))
        assert cli.main(["update", REQUEST_ID, "a note", "--at", "2026-12-08 15:30"], env(fake)) == 0
        assert recorded == [{"description": "a note", "occurred_at": "2026-12-08T10:00:00Z"}]
    finally:
        monkeypatch.delenv("TZ")
        _time.tzset()


@pytest.mark.parametrize(
    "argv",
    [
        ["update", REQUEST_ID],
        ["update", REQUEST_ID, "  "],
        ["update", REQUEST_ID, "x", "--status", "lost"],
        ["update", REQUEST_ID, "x", "--status", "unknown"],
        ["update", REQUEST_ID, "x", "--at", "yesterday"],
        ["update", REQUEST_ID, "x", "--at", "2026-12-08T10:00:00"],
        ["update", REQUEST_ID, "x", "--colour", "red"],
    ],
)
def test_update_refuses_wrong_arguments_before_sending_anything(engine: Any, argv: list[str]) -> None:
    fake = engine(_update_route([]))
    assert cli.main(argv, env(fake)) == 2
    assert fake.requests == []


def test_show_marks_an_update_recorded_by_hand(engine: Any, capsys: Any) -> None:
    events = [
        {"occurred_at": "2026-12-08T09:00:00Z", "raw_status": "Booked", "source": "courier",
         "recorded_by": None},
        {"occurred_at": "2026-12-08T10:00:00Z", "raw_status": "IN_TRANSIT",
         "raw_description": "phoned", "source": "manual", "recorded_by": "me@a.example.com\x1b[2J"},
    ]  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if "/events" in path:
            return 200, {"items": events, "next_cursor": None}, {}
        return 200, view(stage="no_online_tracking"), {}

    fake = engine(route)
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "IN_TRANSIT  phoned  (manual, me@a.example.com[2J)" in printed
    assert "\x1b" not in printed
    assert "Booked\n" in printed or printed.count("(manual") == 1


# --------------------------------------------------------------------------- Phase 7: admins

COURIERS = {
    "items": [
        {"code": "azeemtransport", "name": "Azeem Transport Company", "status": "building"},
        {"code": "azeemtrans", "name": "Azeem Trans", "status": "no_online_tracking"},
    ],
    "next_cursor": None,
}


def _admin_route(method: str, path: str, body: Any) -> Reply:
    if method == "GET":
        return 200, COURIERS, {}
    if path.endswith("/no-tracking"):
        return 200, {"code": "azeemtransport", "status": "no_online_tracking",
                     "recheck_at": "2027-02-06T10:00:00Z"}, {}  # fmt: skip
    return 200, {"code": path.split("/")[3], "status": "building"}, {}


def test_no_tracking_resolves_the_exact_name_asks_and_sends_the_reason(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_admin_route)
    monkeypatch.setattr("builtins.input", lambda prompt="": "n")
    assert cli.main(["no-tracking", "Azeem Transport Company", "they said so"], env(fake)) == 1
    assert [r["method"] for r in fake.requests] == ["GET"], "nothing done without a yes"
    argv = ["no-tracking", "azeem transport company", "they said so", "--yes"]
    assert cli.main(argv, env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/azeemtransport/no-tracking"
    assert fake.requests[-1]["body"] == {"reason": "they said so"}
    assert "Azeem Transport Company: no online tracking (re-checked on 2027-02-06)" in capsys.readouterr().out


def test_no_tracking_and_retry_never_pick_a_near_name(engine: Any, capsys: Any) -> None:
    fake = engine(_admin_route)
    assert cli.main(["no-tracking", "Azeem", "--yes"], env(fake)) == 1
    assert cli.main(["retry", "Azeem Transport Co", "--yes"], env(fake)) == 1
    assert "no such courier" in capsys.readouterr().err
    assert all(r["method"] == "GET" for r in fake.requests)


def test_retry_says_checking_again_for_a_courier_without_online_tracking(engine: Any, capsys: Any) -> None:
    fake = engine(_admin_route)
    assert cli.main(["retry", "azeemtrans", "--yes"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/azeemtrans/retry"
    assert "Azeem Trans: checking again whether it has online tracking" in capsys.readouterr().out
    assert cli.main(["retry", "Azeem Transport Company", "--yes"], env(fake)) == 0
    assert "Azeem Transport Company: building again" in capsys.readouterr().out


# --------------------------------------------------------------------------- challenges (Phase 8.2)


def _chunk(kind: bytes, body: bytes, good_crc: bool = True) -> bytes:
    crc = zlib.crc32(kind + body) ^ (0 if good_crc else 1)
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", crc)


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    return b if pb <= pc else c


def _filtered(rows: list[bytes], bpp: int, filter_type: int) -> bytes:
    """The rows encoded with one PNG filter, as an encoder would write them."""
    out = b""
    previous = bytes(len(rows[0]))
    for row in rows:
        line = bytearray()
        for i, value in enumerate(row):
            left = row[i - bpp] if i >= bpp else 0
            up = previous[i]
            corner = previous[i - bpp] if i >= bpp else 0
            predictor = [0, left, up, (left + up) >> 1, _paeth(left, up, corner)][filter_type]
            line.append((value - predictor) & 0xFF)
        out += bytes([filter_type]) + bytes(line)
        previous = row
    return out


def make_png(
    width: int,
    height: int,
    color: int,
    rows: list[bytes],
    *,
    palette: bytes | None = None,
    depth: int = 8,
    interlace: int = 0,
    filter_type: int = 0,
    good_crc: bool = True,
    end: bool = True,
    data: bytes | None = None,
) -> bytes:
    bpp = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[color]
    header = struct.pack(">IIBBBBB", width, height, depth, color, 0, 0, interlace)
    raw = data if data is not None else zlib.compress(_filtered(rows, bpp, filter_type))
    png = b"\x89PNG\r\n\x1a\n" + _chunk(b"IHDR", header)
    if palette is not None:
        png += _chunk(b"PLTE", palette)
    png += _chunk(b"IDAT", raw, good_crc)
    if end:
        png += _chunk(b"IEND", b"")
    return png


def test_the_decoder_reads_gray_rgb_rgba_palette_and_gray_alpha() -> None:
    assert cli.decode_png(make_png(2, 1, 0, [b"\x00\xff"])) == (2, 1, [b"\x00\x00\x00\xff\xff\xff"])
    assert cli.decode_png(make_png(1, 2, 2, [b"\x01\x02\x03", b"\x04\x05\x06"]))[2] == [
        b"\x01\x02\x03",
        b"\x04\x05\x06",
    ]
    # Alpha is blended on black: half transparent white is mid grey, fully transparent is black.
    assert cli.decode_png(make_png(2, 1, 6, [b"\xff\xff\xff\xff\xff\xff\xff\x00"]))[2] == [
        b"\xff\xff\xff\x00\x00\x00"
    ]
    assert cli.decode_png(make_png(1, 1, 4, [b"\xc8\x80"]))[2] == [bytes([200 * 128 // 255] * 3)]
    palette = b"\x10\x20\x30\x40\x50\x60"
    assert cli.decode_png(make_png(3, 1, 3, [b"\x01\x00\x01"], palette=palette))[2] == [
        b"\x40\x50\x60\x10\x20\x30\x40\x50\x60"
    ]


@pytest.mark.parametrize("filter_type", [0, 1, 2, 3, 4])
def test_the_decoder_undoes_each_filter_type(filter_type: int) -> None:
    rows = [bytes((x * 37 + y * 91 + c * 13) % 256 for x in range(5) for c in range(3)) for y in range(4)]
    assert cli.decode_png(make_png(5, 4, 2, rows, filter_type=filter_type)) == (5, 4, rows)


def _bomb() -> bytes:
    # Declares 2x2 gray (2 * 3 = 6 bytes once inflated) but inflates to a megabyte.
    return make_png(2, 2, 0, [], data=zlib.compress(b"\0" * 1_000_000))


@pytest.mark.parametrize(
    ("picture", "unsupported"),
    [
        (make_png(1, 1, 0, [b"\x00"], interlace=1), True),
        (make_png(1, 1, 0, [b"\x00\x00"], depth=16), True),
        (make_png(1, 1, 0, [b"\x00"], good_crc=False), False),
        (make_png(1, 1, 0, [b"\x00"])[:-20], False),
        (make_png(5000, 5000, 0, [b"\x00"], data=b""), False),
        (_bomb(), False),
        (make_png(1, 1, 0, [b"\x00"], end=False), False),
        (b"GIF89a" + b"\x00" * 40, False),
        (make_png(1, 1, 3, [b"\x05"], palette=b"\x00\x00\x00"), False),
        (make_png(1, 1, 3, [b"\x00"]), False),
    ],
    ids=[
        "interlaced",
        "16-bit",
        "bad CRC",
        "truncated",
        "5000x5000",
        "zip bomb",
        "no IEND",
        "not a PNG",
        "index past the palette",
        "no palette",
    ],
)
def test_the_decoder_refuses_what_it_cannot_read_safely(picture: bytes, unsupported: bool) -> None:
    """Hostile: the picture comes from a courier's page; nothing it says is trusted."""
    with pytest.raises(cli.PngUnsupported if unsupported else cli.PngError):
        cli.decode_png(picture)


def test_a_well_formed_picture_over_the_size_limits_is_refused_by_its_header() -> None:
    """Hostile: the limits hold even when everything else about the picture is valid."""
    with pytest.raises(cli.PngError, match="too large"):
        cli.decode_png(make_png(5000, 1, 0, [bytes(5000)]))
    with pytest.raises(cli.PngError, match="too large"):
        cli.decode_png(make_png(3, 3, 0, [bytes(3)] * 3), max_pixels=8)
    assert cli.decode_png(make_png(3, 3, 0, [bytes(3)] * 3), max_pixels=9)[0] == 3


def test_half_blocks_draw_a_10x4_picture_at_5_columns_as_one_line_of_5() -> None:
    image = cli.decode_png(make_png(10, 4, 0, [bytes(range(10))] * 4))
    lines = cli.half_blocks(image, 5)
    assert len(lines) == 1
    assert lines[0].count("▀") == 5
    assert lines[0].endswith("\x1b[0m")
    assert all("\x1b[" in cell for cell in lines[0].split("▀")[:-1])


GOOD_PNG = make_png(4, 2, 2, [bytes(12), bytes(12)])


def test_a_picture_that_fits_the_terminal_is_drawn_at_its_own_width(
    capsys: Any, home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # 2026-12-10, the owner's live test: a 200-pixel CAPTCHA drawn in 120 columns read 12824
    # for 12827. A picture narrower than the terminal is no longer shrunk.
    wide = make_png(200, 2, 2, [bytes(600), bytes(600)])
    monkeypatch.setattr(cli.shutil, "get_terminal_size", lambda: os.terminal_size((220, 50)))
    shown = cli.show_picture(wide, "png", "c-1", {"COLORTERM": "truecolor"}, is_tty=True,
                             which=lambda name: None)  # fmt: skip
    assert shown == "half_blocks"
    first = capsys.readouterr().out.splitlines()[0]
    assert first.count("\u2580") == 200


class Picture:
    """show_picture with every outside effect replaced and recorded."""

    def __init__(self, found: tuple[str, ...] = ()) -> None:
        self.found = found
        self.ran: list[list[str]] = []
        self.opened: list[list[str]] = []
        self.temp_files: list[str] = []

    def which(self, name: str) -> str | None:
        return f"/usr/bin/{name}" if name in self.found else None

    def run(self, argv: list[str], **options: Any) -> Any:
        self.ran.append(argv)
        self.temp_files.append(argv[1])
        assert stat.S_IMODE(os.stat(argv[1]).st_mode) == 0o600
        assert "shell" not in options
        return type("Done", (), {"returncode": 0})()

    def popen(self, argv: list[str], **options: Any) -> None:
        self.opened.append(argv)

    def show(self, data: bytes, ext: str = "png", is_tty: bool = True, **environment: str) -> str:
        return str(
            cli.show_picture(
                data,
                ext,
                CHALLENGE_ID,
                environment,
                is_tty=is_tty,
                which=self.which,
                run=self.run,
                popen=self.popen,
                columns=80,
            )
        )


@pytest.mark.parametrize(
    ("environment", "data", "found", "expected"),
    [
        ({"KITTY_WINDOW_ID": "1", "COLORTERM": "truecolor"}, GOOD_PNG, ("chafa",), "kitty"),
        ({"TERM_PROGRAM": "iTerm.app", "COLORTERM": "truecolor"}, GOOD_PNG, ("chafa",), "iterm"),
        ({"TERM_PROGRAM": "WezTerm"}, b"\xff\xd8jpeg", (), "iterm"),
        ({"COLORTERM": "truecolor"}, GOOD_PNG, ("chafa",), "half_blocks"),
        ({"TERM": "xterm-256color"}, GOOD_PNG, (), "half_blocks"),
        ({"COLORTERM": "truecolor"}, b"\xff\xd8jpeg", ("chafa", "viu"), "chafa"),
        ({"TERM": "xterm"}, GOOD_PNG, ("viu", "img2sixel"), "viu"),
        ({"TERM": "xterm"}, GOOD_PNG, ("img2sixel", "xdg-open"), "img2sixel"),
        ({"TERM": "xterm", "DISPLAY": ":0"}, GOOD_PNG, ("xdg-open",), "viewer"),
        ({"TERM": "xterm"}, GOOD_PNG, ("xdg-open",), "saved"),
    ],
)
def test_the_picture_is_shown_the_best_way_the_terminal_allows(
    environment: dict[str, str], data: bytes, found: tuple[str, ...], expected: str, capsys: Any, home: Path
) -> None:
    picture = Picture(found)
    assert picture.show(data, "png" if data == GOOD_PNG else "jpg", **environment) == expected
    printed = capsys.readouterr().out
    if expected == "kitty":
        assert printed.startswith("\x1b_Gf=100,a=T,m=0;" + base64.b64encode(GOOD_PNG).decode())
    if expected == "iterm":
        assert printed.startswith(f"\x1b]1337;File=inline=1;size={len(data)}:")
    if expected in ("chafa", "viu", "img2sixel"):
        assert picture.ran == [[f"/usr/bin/{expected}", picture.temp_files[0]]]
        assert not Path(picture.temp_files[0]).exists(), "the temporary copy is removed"
    saved = list(home.glob("challenge-*"))
    assert bool(saved) == (expected in ("viewer", "saved"))
    if expected == "half_blocks":
        # Drawn in coloured blocks, the picture is kept too, to open when it is hard to read
        # (2026-12-10): in the temporary folder, readable by its user only, never beside you.
        kept = Path(printed.split("Hard to read? Open the picture: ", 1)[1].split()[0])
        assert kept.read_bytes() == data
        assert kept.parent == Path(tempfile.gettempdir())
        assert kept.stat().st_mode & 0o077 == 0
        kept.unlink()
    if expected == "viewer":
        assert picture.opened == [["/usr/bin/xdg-open", str(saved[0].name)]]


@pytest.mark.parametrize(
    "environment",
    [
        {"KITTY_WINDOW_ID": "1", "TMUX": "/tmp/tmux-1/default,1,0"},
        {"TERM_PROGRAM": "iTerm.app", "STY": "1.pts-0"},
        {"KITTY_WINDOW_ID": "1", "TERM": "dumb"},
    ],
)
def test_no_graphics_inside_tmux_or_screen_or_on_a_dumb_terminal(environment: dict[str, str]) -> None:
    assert cli.terminal_graphics(environment, True) is None


def test_no_graphics_when_not_a_terminal_and_forcing_works_inside_tmux(capsys: Any) -> None:
    assert cli.terminal_graphics({"KITTY_WINDOW_ID": "1"}, False) is None
    assert cli.terminal_graphics({"TMUX": "x", "COURIER_GRAPHICS": "kitty"}, True) == "kitty"
    assert cli.terminal_graphics({"STY": "x", "COURIER_GRAPHICS": "iterm"}, True) == "iterm"
    assert cli.terminal_graphics({"KITTY_WINDOW_ID": "1", "COURIER_GRAPHICS": "kitty"}, False) is None
    # Not a terminal: nothing is drawn and no program is run; the picture is only saved.
    picture = Picture(("chafa", "viu"))
    assert picture.show(GOOD_PNG, is_tty=False, KITTY_WINDOW_ID="1", COLORTERM="truecolor") == "saved"
    assert picture.ran == []
    assert "\x1b" not in capsys.readouterr().out


def test_a_picture_program_that_fails_hands_on_to_the_next_way(home: Path) -> None:
    picture = Picture(("chafa",))
    picture.run = lambda argv, **options: type("Done", (), {"returncode": 1})()  # type: ignore[method-assign]
    assert picture.show(b"\xff\xd8jpeg", "jpg", TERM="xterm") == "saved"
    assert list(home.glob("challenge-*.jpg"))


@pytest.fixture
def india(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """This computer's clock in India (UTC+5:30, no summer time): local times are known."""
    import time

    monkeypatch.setenv("TZ", "Asia/Kolkata")
    time.tzset()
    yield
    monkeypatch.undo()
    time.tzset()


def _soon(minutes: int) -> str:
    moment = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(minutes=minutes)  # noqa: UP017
    return moment.isoformat().replace("+00:00", "Z")


def _waiting(**extra: Any) -> dict[str, Any]:
    item = {
        "id": CHALLENGE_ID,
        "kind": "otp",
        "prompt": "Enter the code sent to your phone",
        "provider_code": "skyking",
        "tracking_number": "SK123456",
        "response_format": {"min_length": 6, "max_length": 6, "charset": "digits"},
        "expires_at": _soon(10),
        "purpose": "lookup",
        "fields": None,
    }
    return {**item, **extra}


def _one_challenge(item: dict[str, Any]) -> Callable[[str, str, Any], Reply]:
    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST":
            return 202, {"status": "answered"}, {}
        if path.startswith("/v1/interventions?"):
            return 200, {"items": [item], "next_cursor": None}, {}
        return 200, item, {}

    return route


@pytest.mark.parametrize(
    ("response_format", "text"),
    [
        ({"min_length": 6, "max_length": 6, "charset": "digits"}, "expects 6 digits"),
        ({"min_length": 4, "max_length": 6, "charset": "alphanumeric"}, "expects 4-6 letters or digits"),
        ({"min_length": 1, "max_length": 64, "charset": "any"}, "expects 1-64 characters"),
    ],
)
def test_challenges_say_the_deadline_and_the_format(
    engine: Any, capsys: Any, response_format: dict[str, Any], text: str
) -> None:
    fake = engine(_one_challenge(_waiting(response_format=response_format)))
    assert cli.main(["challenges"], env(fake)) == 0
    printed = capsys.readouterr().out
    first = printed.splitlines()[0]
    assert first.startswith(f"{CHALLENGE_ID}  otp  skyking  SK123456  answer before ")
    assert re.search(r"answer before \d\d:\d\d \(in (9|10) min\)$", first)
    assert text in printed
    assert "Written by the AI" not in printed


def test_the_ai_warning_is_shown_only_for_build_questions(engine: Any, capsys: Any) -> None:
    fake = engine(_one_challenge(_waiting(purpose="build", tracking_number=None)))
    assert cli.main(["challenges"], env(fake)) == 0
    warning = (
        "Written by the AI from skyking's website, which anyone could have changed: "
        "answer only what you expect."
    )
    assert warning in capsys.readouterr().out


def test_a_wrong_format_answer_is_asked_again_without_a_request(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_one_challenge(_waiting(purpose="build")))
    typed = iter(["12ab56", "12345", "123456"])
    monkeypatch.setattr("builtins.input", lambda prompt="": next(typed))
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    posts = [r for r in fake.requests if r["method"] == "POST"]
    assert [r["body"] for r in posts] == [{"response": "123456"}], "only the fitting answer is sent"
    printed = capsys.readouterr().out
    assert printed.count("Not sent:") == 2
    assert "expects 6 digits" in printed
    assert "Written by the AI" in printed


def test_three_wrong_answers_send_nothing(engine: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    fake = engine(_one_challenge(_waiting()))
    monkeypatch.setattr("builtins.input", lambda prompt="": "abc")
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 1
    assert all(r["method"] == "GET" for r in fake.requests)


def test_an_expired_challenge_is_said_so_and_nothing_is_asked(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_one_challenge(_waiting(expires_at=_soon(-1))))
    monkeypatch.setattr("builtins.input", lambda prompt="": pytest.fail("nothing is asked"))
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 1
    assert "This challenge has expired." in capsys.readouterr().err
    assert all(r["method"] == "GET" for r in fake.requests)


def test_answer_takes_a_short_id_prefix(engine: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    fake = engine(_one_challenge(_waiting()))
    monkeypatch.setattr("builtins.input", lambda prompt="": "123456")
    assert cli.main(["answer", CHALLENGE_ID[:8]], env(fake)) == 0
    assert fake.requests[-1]["path"] == f"/v1/interventions/{CHALLENGE_ID}/response"
    assert cli.main(["answer", "ffffff"], env(fake)) == 1
    assert cli.main(["answer", "abc"], env(fake)) == 2


# --------------------------------------------------------------------------- Phase 9


def test_a_name_alone_finds_the_courier_and_asks_for_a_number(engine: Any, capsys: Any) -> None:
    found = {"code": "skyking", "name": "Sky King", "state": "found", "site": "skyking.example",
             "message": "Found Sky King (skyking.example); send a tracking number to track."}  # fmt: skip
    fake = engine(lambda m, p, b: (200, found, {}))
    assert cli.main(["track", "Sky King"], env(fake)) == 0
    assert [(r["method"], r["path"], r["body"]) for r in fake.requests] == [
        ("POST", "/v1/couriers/find", {"provider_name": "Sky King"})
    ]
    assert "Found Sky King (skyking.example)" in capsys.readouterr().out
    # A number still makes a tracking request, as before.
    fake = engine(lambda m, p, b: (201, view(), {}))
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    assert fake.requests[0]["path"] == "/v1/tracking-requests"


def test_in_a_terminal_the_name_is_asked_about_again_while_it_is_looked_for(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    states = iter(
        [
            {"code": "skyking", "state": "looking", "message": "Looking for Sky King's tracking."},
            {"code": "skyking", "state": "looking", "message": "Looking for Sky King's tracking."},
            {"code": "skyking", "state": "found", "site": "skyking.example",
             "message": "Found Sky King (skyking.example)\x1b[2J; send a tracking number to track."},
        ]
    )  # fmt: skip
    fake = engine(lambda m, p, b: (200, next(states), {}))
    slept: list[float] = []
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(slept.append))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    monkeypatch.setattr("builtins.input", lambda prompt="": "")
    assert cli.main(["track", "Sky King"], env(fake)) == 0
    assert [r["path"] for r in fake.requests] == [
        "/v1/couriers/find", "/v1/couriers/find?code=skyking", "/v1/couriers/find?code=skyking"
    ]  # fmt: skip
    assert slept == [5.0, 5.0]
    printed = capsys.readouterr().out
    assert printed.count("Looking for Sky King's tracking.") == 1, "each change is said once"
    assert "\x1b" not in printed
    assert 'courier track "Sky King" <number>' in printed


def test_the_wait_for_a_courier_ends_after_three_minutes(
    engine: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    looking = {"code": "skyking", "state": "looking", "message": "Looking for Sky King's tracking."}
    fake = engine(lambda m, p, b: (200, looking, {}))
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    assert cli.main(["track", "Sky King"], env(fake)) == 0
    assert len(fake.requests) == 1 + 36
    # With --json it is said once and nothing is asked again.
    fake = engine(lambda m, p, b: (200, looking, {}))
    assert cli.main(["track", "Sky King", "--json"], env(fake)) == 0
    assert len(fake.requests) == 1


def test_show_prints_the_backend_step_only_with_detail(engine: Any, capsys: Any) -> None:
    shown = view(
        stage="looking_up", message="Looking up your parcel at Sky King.", detail_stage="needs_host",
        detail_message="Waiting for an administrator to allow api.x.example for Sky King.",
        pending_host="api.x.example",
    )  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if "/events" in path:
            return 200, {"items": [], "next_cursor": None}, {}
        return 200, shown, {}

    fake = engine(route)
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    plain = capsys.readouterr().out
    assert "Looking up your parcel at Sky King." in plain
    assert "needs_host" not in plain
    assert "administrator" not in plain
    assert cli.main(["show", REQUEST_ID, "--detail"], env(fake)) == 0
    detailed = capsys.readouterr().out
    assert "Detail    needs_host" in detailed
    assert "Waiting   for an administrator to allow api.x.example" in detailed


def test_candidates_lists_the_sites_found_dropped_and_failed(engine: Any, capsys: Any) -> None:
    discovery = {
        "code": "skyking", "name": "Sky King", "tracking_url": "https://skyking.example/",
        "site_approved_by": "auto", "site_proven_at": None,
        "candidates": [
            {"host": "skyking.example", "score": 23.0, "sources": ["guess", "keyless"], "secret_safe": True},
            {"host": "skyking-cargo.example", "score": 15.5, "sources": ["tavily"], "secret_safe": False},
        ],
        "evidence": {
            "dropped": [{"host": "skyklng.co\x1b]0;x\x07", "why": "too close to another courier's domain"}],
            "proof_failed": [{"host": "skyking.in", "why": "it answered a made-up number with data"}],
        },
        "rejected_hosts": ["skyking.in"],
    }  # fmt: skip
    fake = engine(lambda m, p, b: (200, discovery, {}))
    assert cli.main(["candidates", "skyking"], env(fake)) == 0
    assert fake.requests[0]["path"] == "/v1/providers/skyking/discovery"
    printed = capsys.readouterr().out
    assert "skyking.example  score 23.0  (guess, keyless)  strong match" in printed
    assert "Chosen    by auto, not proven yet" in printed
    assert "skyklng.co]0;x  too close to another courier's domain" in printed
    assert "skyking.in  it answered a made-up number with data" in printed
    assert "\x1b" not in printed
    assert cli.main(["candidates", "../etc"], env(fake)) == 2


def test_reject_says_whether_the_next_site_is_built_or_the_courier_switched_off(
    engine: Any, capsys: Any
) -> None:
    chosen = {**WAITING, "discovery": "approved", "site_approved_by": "auto"}

    def route(answer: dict[str, Any]) -> Callable[[str, str, Any], Reply]:
        def answer_route(method: str, path: str, body: Any) -> Reply:
            if method == "GET":
                return 200, {"items": [chosen]}, {}
            return 200, answer, {}

        return answer_route

    fake = engine(route({"code": "skyking", "next_candidate": True}))
    assert cli.main(["reject", "skyking", "--yes"], env(fake)) == 0
    assert "The next site the system found is built now." in capsys.readouterr().out
    fake = engine(route({"code": "skyking", "switched_off": True, "enabled": False}))
    assert cli.main(["reject", "skyking", "--yes"], env(fake)) == 0
    assert "switched off" in capsys.readouterr().out


def test_approve_overrides_a_site_the_system_chose(engine: Any) -> None:
    chosen = {**WAITING, "discovery": "approved", "site_approved_by": "auto"}
    fake = engine(_discoveries([chosen]))
    assert cli.main(["approve", "skyking", "--yes"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/providers/skyking/discovery/approve"


# --------------------------------------------------------------------------- Phase 9: data, people


def test_show_marks_dates_without_a_time_undated_and_withdrawn_events(engine: Any, capsys: Any) -> None:
    events = [
        {"occurred_at": "2026-11-24T18:30:00Z", "raw_status": "Booked", "source": "courier",
         "time_precision": "date", "withdrawn": False},
        {"occurred_at": "2026-11-25T10:30:12Z", "raw_status": "In transit", "source": "courier",
         "time_precision": "none", "withdrawn": False},
        {"occurred_at": "2026-11-25T11:00:00Z", "raw_status": "Delivered", "source": "courier",
         "time_precision": "exact", "withdrawn": True},
    ]  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if "/events" in path:
            return 200, {"items": events, "next_cursor": None}, {}
        return 200, view(stage="tracked", looked_up_as="000004521"), {}

    fake = engine(route)
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "2026-11-25 (time not given)  Booked" in printed
    # Times in this computer's local time, as everywhere else in the tool.
    assert f"undated (seen {cli.moment_text('2026-11-25T10:30:12Z')})  In transit" in printed
    assert f"{cli.moment_text('2026-11-25T11:00:00Z')}  Delivered  (withdrawn by the courier)" in printed
    assert "Asked as  000004521" in printed


def test_a_check_digit_warning_goes_to_stderr_and_the_request_is_made(engine: Any, capsys: Any) -> None:
    warned = view(
        warnings=[{"code": "check_digit", "message": "the check digit of this UPS number does not match"}]
    )
    fake = engine(lambda m, p, b: (201, warned, {}))
    assert cli.main(["track", "--json", "Sky King", "1Z999AA10123456785"], env(fake)) == 0
    captured = capsys.readouterr()
    assert "warning: the check digit of this UPS number does not match" in captured.err
    assert json.loads(captured.out)["id"] == REQUEST_ID


def _courier_route(method: str, path: str, body: Any) -> Reply:
    if method == "GET" and path.startswith("/v1/providers"):
        items = [
            {"code": "skyking", "name": "Sky King", "status": "live", "credential_kinds": ["api_key"]},
            {"code": "skyqueen", "name": "Sky Queen", "status": "live"},
        ]
        return 200, {"items": items, "next_cursor": None}, {}
    if path.endswith("/retire"):
        return 200, {"code": "skyking", "status": "retired", "requests_ended": 2}, {}
    if path.endswith("/login"):
        return 204, None, {}
    return 404, {"error": {"code": "not_found", "message": "not found"}}, {}


def test_retire_names_the_successor_and_sends_its_code(engine: Any, capsys: Any) -> None:
    fake = engine(_courier_route)
    assert (
        cli.main(["retire", "Sky King", "--successor", "skyqueen", "--reason", "closed", "--yes"], env(fake))
        == 0
    )
    sent = fake.requests[-1]
    assert (sent["method"], sent["path"]) == ("POST", "/v1/providers/skyking/retire")
    assert sent["body"] == {"successor": "skyqueen", "reason": "closed"}
    assert "Sky King: retired; 2 request(s) told; new parcels go to Sky Queen" in capsys.readouterr().out


def test_courier_login_asks_hidden_and_sends_the_expiry_never_on_argv(
    engine: Any, capsys: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = engine(_courier_route)
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": "sk-secret-value")
    assert cli.main(["login", "skyking", "--expires", "2027-01-31"], env(fake)) == 0
    sent = fake.requests[-1]
    assert (sent["method"], sent["path"]) == ("PUT", "/v1/providers/skyking/login")
    assert sent["body"] == {"login": {"api_key": "sk-secret-value"}, "expires_at": "2027-01-31T00:00:00Z"}
    printed = capsys.readouterr().out
    assert "sk-secret-value" not in printed
    assert "login stored encrypted (expires 2027-01-31)" in printed


def test_courier_login_without_a_courier_still_signs_in(engine: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    fake = engine(lambda m, p, b: (200, {"items": [], "next_cursor": None}, {}))
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": KEY)
    assert cli.main(["login"], {"COURIER_URL": fake.url}) == 0
    assert fake.requests[0]["path"] == "/v1/tracking-requests?limit=1"


def test_disable_user_moves_the_requests_and_api_keys_never_shows_a_key(engine: Any, capsys: Any) -> None:
    def route(method: str, path: str, body: Any) -> Reply:
        if path.startswith("/v1/users/"):
            return (
                200,
                {"status": "disabled", "keys_revoked": 1, "requests_moved": 3, "requests_cancelled": 0},
                {},
            )
        keys = [{"prefix": "ctk_0123", "user_email": "a@one.example.com", "organization": "One",
                 "last_used_at": None, "revoked_at": "2026-12-08T10:00:00Z"}]  # fmt: skip
        return 200, {"items": keys}, {}

    fake = engine(route)
    args = ["disable-user", "leaver@one.example.com", "--transfer-to", "stayer@one.example.com", "--yes"]
    assert cli.main(args, env(fake)) == 0
    sent = fake.requests[-1]
    assert (sent["method"], sent["path"]) == ("POST", "/v1/users/leaver@one.example.com/disable")
    assert sent["body"] == {"transfer_to": "stayer@one.example.com"}
    assert "1 key(s) revoked, 3 request(s) moved" in capsys.readouterr().out
    assert cli.main(["api-keys", "--org", "One"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/api-keys?organization=One"
    listed = capsys.readouterr().out
    assert "ctk_0123" in listed
    assert "revoked 2026-12-08" in listed
    assert cli.main(["disable-user", "not-an-email", "--yes"], env(fake)) == 2


# --------------------------------------------------------------------------- review of Phase 9


def _finder(known: set[str], made: list[dict[str, Any]]) -> Callable[[str, str, Any], Reply]:
    """An Engine that knows the couriers named in `known` (read-only find) and records what a
    track sends."""

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "GET" and path.startswith("/v1/couriers/find?"):
            name = urllib.parse.parse_qs(urllib.parse.urlsplit(path).query)["name"][0]
            if name in known:
                return 200, {"code": name.lower(), "state": "live", "message": "x"}, {}
            return 404, {"error": {"code": "not_found", "message": "no"}}, {}
        if method == "POST" and path == "/v1/couriers/find":
            made.append({"find": body})
            return 200, {"code": "x", "state": "found", "message": "Found."}, {}
        made.append(body)
        return 201, view(), {}

    return route


def test_a_letters_only_code_after_a_known_couriers_name_is_the_number(engine: Any) -> None:
    made: list[dict[str, Any]] = []
    fake = engine(_finder({"DHL"}, made))
    assert cli.main(["track", "DHL", "ABCXYZ"], env(fake)) == 0
    assert made[-1]["provider_name"] == "DHL"
    assert made[-1]["tracking_number"] == "ABCXYZ"


def test_a_two_word_name_that_names_a_courier_is_a_name_alone(engine: Any) -> None:
    made: list[dict[str, Any]] = []
    fake = engine(_finder({"Sky King"}, made))
    assert cli.main(["track", "Sky", "King"], env(fake)) == 0
    assert made == [{"find": {"provider_name": "Sky King"}}]


def test_an_unknown_name_and_a_code_send_the_code_as_the_number_and_say_so(engine: Any, capsys: Any) -> None:
    made: list[dict[str, Any]] = []
    fake = engine(_finder(set(), made))
    assert cli.main(["track", "Swift", "Cargo", "AB#XY"], env(fake)) == 0
    assert made[-1]["tracking_number"] == "AB#XY"
    assert "taken as the tracking number" in capsys.readouterr().err
    # Words that read as a name stay a new courier's name.
    made.clear()
    assert cli.main(["track", "Swift", "Cargo"], env(fake)) == 0
    assert made == [{"find": {"provider_name": "Swift Cargo"}}]


# --------------------------------------------------------------------------- Phase 10


def test_a_name_alone_in_a_terminal_asks_for_the_number_and_tracks_it(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """B12: the number is asked for at once, and the request is made with it as typed."""
    found = {"code": "skyking", "name": "Sky King", "state": "ready", "site": "skyking.example",
             "message": "Sky King is ready; send a tracking number to track."}  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if path.startswith("/v1/couriers/find"):
            return 200, found, {}
        return 201, view(tracking_number="446 629464", stage="tracked", message="Status: delivered."), {}

    fake = engine(route)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    monkeypatch.setattr("builtins.input", answers({"Tracking number": "446 629464"}))
    assert cli.main(["track", "SkyKing"], env(fake)) == 0
    assert fake.requests[1]["path"] == "/v1/tracking-requests"
    assert fake.requests[1]["body"] == {"provider_name": "Sky King", "tracking_number": "446 629464"}
    assert "Status: delivered." in capsys.readouterr().out


def test_track_in_a_terminal_waits_for_the_first_answer_and_prints_the_history(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """B6 and B9: the user gets the result straight away, with each event's place."""
    stages = iter(
        [
            view(stage="looking_up", message="Looking up your parcel at Sky King."),
            view(stage="first_result", message="Status: out for delivery. First result.",
                 last_event_at="2026-12-07T09:05:00Z"),
        ]
    )  # fmt: skip
    events = [
        {"occurred_at": "2026-12-06T08:40:00Z", "raw_status": "In Transit", "source": "courier",
         "location": {"raw": "AMBALA\x1b[2J", "city": "Ambala"}},
        {"occurred_at": "2026-12-07T09:05:00Z", "raw_status": "Out For Delivery", "source": "courier",
         "location": {"city": "Ambala", "state": "Haryana", "country": "IN"}},
    ]  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST":
            return 201, view(stage="looking_up", message="Looking up your parcel at Sky King."), {}
        if "/events" in path:
            return 200, {"items": events, "next_cursor": None}, {}
        return 200, next(stages), {}

    fake = engine(route)
    slept: list[float] = []
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(slept.append))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    assert slept == [5.0, 5.0]
    printed = capsys.readouterr().out
    assert printed.count("Looking up your parcel at Sky King.") == 1
    assert "Status: out for delivery. First result." in printed
    assert "In Transit  at AMBALA[2J" in printed
    assert "Out For Delivery  at Ambala, Haryana, IN" in printed
    assert "\x1b" not in printed


def test_track_stops_waiting_after_forty_five_minutes_and_never_waits_outside_a_terminal(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    looking = view(stage="looking_up", message="Looking up your parcel at Sky King.")
    fake = engine(lambda m, p, b: (201 if m == "POST" else 200, looking, {}))
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    # Every 5 s for 45 minutes (2026-12-09: a first build can take 10 to 20).
    assert len(fake.requests) == 1 + int(cli.Cli.TRACK_FOR_S / cli.Cli.TRACK_EVERY_S) == 1 + 540
    printed = capsys.readouterr().out
    assert f"courier show {REQUEST_ID}" in printed
    # A short line each minute says it is still working, in plain words.
    assert printed.count("Still working on it") == int(cli.Cli.TRACK_FOR_S // cli.Cli.PROGRESS_EVERY_S)
    assert "Still working on it (1 min so far; Ctrl+C stops waiting)." in printed
    monkeypatch.setattr(sys.stdout, "isatty", lambda: False, raising=False)
    fake = engine(lambda m, p, b: (201, looking, {}))
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    assert len(fake.requests) == 1


def test_did_you_mean_asks_in_plain_words(engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any) -> None:
    """B7: the server's sentence names API fields; the person never sees them."""
    fake = engine(_did_you_mean)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: False, raising=False)
    assert cli.main(["track", "SkyKimg", "SK123456"], env(fake)) == 3
    printed = capsys.readouterr().out
    assert "Did you mean one of these couriers?" in printed
    assert "provider_code" not in printed
    assert "new_courier" not in printed


def test_ids_made_within_a_minute_are_listed_as_long_as_it_takes_to_tell_them_apart(
    engine: Any, capsys: Any
) -> None:
    """B5: UUIDv7 ids of one minute share their first 8 characters."""
    ids = [
        "01a2574c-1111-7000-8000-000000000001",
        "01a2574c-1112-7000-8000-000000000002",
        "01a2574c-2000-7000-8000-000000000003",
        "0193a1b2-0000-7000-8000-000000000004",
    ]
    items = [view(id=i, stage="tracked") for i in ids]
    fake = engine(lambda m, p, b: (200, {"items": items, "next_cursor": None}, {}))
    assert cli.main(["list"], env(fake)) == 0
    printed = capsys.readouterr().out
    for shown in ("01a2574c-1111 ", "01a2574c-1112 ", "01a2574c-2 ", "0193a1b2 "):
        assert shown in printed, printed
    shown = cli.short_ids(ids)
    assert len(set(shown.values())) == len(ids)
    for full, short in shown.items():
        assert [i for i in ids if i.startswith(short)] == [full]
        assert len(short) >= 8
        assert not short.endswith("-")


def test_the_picture_file_carries_the_whole_challenge_id(tmp_path: Path) -> None:
    """B5: two challenges of the same minute never share a picture file."""
    one = cli.save_picture(b"a", "png", "01a2574c-1111-7000-8000-000000000001")
    two = cli.save_picture(b"b", "png", "01a2574c-1112-7000-8000-000000000002")
    assert one != two
    assert one.name == "challenge-01a2574c-1111-7000-8000-000000000001.png"


def test_track_stops_waiting_once_nothing_runs_and_says_when_the_next_try_is(
    engine: Any, india: None, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """2026-12-09: the internet dropped, the search failed, and `courier track` waited 30
    minutes printing nothing. Now it stops at the first answer that is no longer in progress."""
    offline = "Sky King: couldn't reach the internet; trying again at 2026-12-09 10:10 UTC."
    later = _soon(180)
    stages = iter([view(stage="looking_up", message=offline, in_progress=False, next_try_at=later)])

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST":
            return (
                201,
                view(stage="looking_up", message="Looking for Sky King's website.", in_progress=True),
                {},
            )
        return 200, next(stages), {}

    fake = engine(route)
    slept: list[float] = []
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(slept.append))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    assert slept == [5.0]
    printed = capsys.readouterr().out
    # Its UTC time said in this computer's local time (2026-12-09: one convention).
    assert "Sky King: couldn't reach the internet; trying again at 2026-12-09 15:40 IST." in printed
    assert "UTC" not in printed
    assert "Nothing more happens until " in printed
    assert "when the system tries again by itself. You get the result then" in printed
    assert f"courier show {REQUEST_ID}" in printed
    # Already not in progress when the request is made, its next try beyond the wait: no
    # waiting at all.
    fake = engine(
        lambda m, p, b: (201, view(stage="looking_up", message=offline, in_progress=False, next_try_at=later), {})
    )
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    assert len(fake.requests) == 1


def test_track_prints_an_early_first_result_the_moment_it_arrives(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    early = view(
        stage="first_result", in_progress=True, last_event_at="2026-12-07T09:05:00Z",
        message="Status: unknown. Early result from Sky King's website; it is confirmed by itself.",
    )  # fmt: skip
    events = [{"occurred_at": "2026-12-07T03:35:00Z", "raw_status": "Out For Delivery", "source": "early",
               "location": {"raw": "AMBALA"}}]  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST":
            return (
                201,
                view(stage="looking_up", message="Looking up your parcel at Sky King.", in_progress=True),
                {},
            )
        if "/events" in path:
            return 200, {"items": events, "next_cursor": None}, {}
        return 200, early, {}

    fake = engine(route)
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "Early result from Sky King's website" in printed
    assert "Out For Delivery  at AMBALA  (early result)" in printed


# --------------------------------------------------------------------------- 2026-12-09: the owner's test

NOT_FOUND_REPLY: Reply = (404, {"error": {"code": "not_found", "message": "intervention not found"}}, {})


def _request_with_challenges(
    challenges: list[dict[str, Any]], others: int = 0, request_id: str = REQUEST_ID
) -> Callable[[str, str, Any], Reply]:
    """An Engine where ``request_id`` is the caller's request and ``challenges`` wait for it;
    no challenge has the request's id."""

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST" and path.endswith("/response"):
            return 202, {"status": "answered"}, {}
        if path.startswith("/v1/interventions?"):
            return 200, {"items": challenges, "next_cursor": None}, {}
        if path == f"/v1/tracking-requests/{request_id}/challenges":
            return 200, {"items": challenges, "answered_by_others": others}, {}
        if path.startswith("/v1/tracking-requests?"):
            return 200, {"items": [view(id=request_id)], "next_cursor": None}, {}
        for item in challenges:
            if path == f"/v1/interventions/{item['id']}":
                return 200, item, {}
        return NOT_FOUND_REPLY

    return route


def test_answer_takes_the_request_id_that_courier_track_showed(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """The owner passed the request's id (courier track's) and got "intervention not found"."""
    fake = engine(_request_with_challenges([_waiting(purpose="build")]))
    monkeypatch.setattr("builtins.input", lambda prompt="": "123456")
    assert cli.main(["answer", REQUEST_ID], env(fake)) == 0
    assert fake.requests[-1]["path"] == f"/v1/interventions/{CHALLENGE_ID}/response"
    assert fake.requests[-1]["body"] == {"response": "123456"}
    assert "Answer sent." in capsys.readouterr().out


def test_answer_takes_the_start_of_a_request_id_too(engine: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    # No challenge starts with it: it is the start of the caller's request's id.
    fake = engine(_request_with_challenges([_waiting(id="01a259c4-63ba-7000-8000-000000000009")]))
    monkeypatch.setattr("builtins.input", lambda prompt="": "123456")
    assert cli.main(["answer", REQUEST_ID[:8]], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/interventions/01a259c4-63ba-7000-8000-000000000009/response"


def test_a_challenge_id_keeps_working_as_before(engine: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    fake = engine(_request_with_challenges([_waiting()]))
    monkeypatch.setattr("builtins.input", lambda prompt="": "123456")
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    assert not any("/challenges" in r["path"] for r in fake.requests), "no request was looked up"
    assert fake.requests[-1]["path"] == f"/v1/interventions/{CHALLENGE_ID}/response"


def test_several_challenges_of_one_request_are_listed_and_none_is_answered(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    second = _waiting(id="0193a1b2-dddd-7000-8000-000000000003", kind="captcha", prompt="Type the digits")
    fake = engine(_request_with_challenges([_waiting(), second]))
    monkeypatch.setattr("builtins.input", lambda prompt="": pytest.fail("nothing is asked"))
    assert cli.main(["answer", REQUEST_ID], env(fake)) == 1
    captured = capsys.readouterr()
    assert CHALLENGE_ID in captured.out
    assert "0193a1b2-dddd-7000-8000-000000000003" in captured.out
    assert "courier answer <challenge id>" in captured.err
    assert not any(r["method"] == "POST" for r in fake.requests)


def test_a_request_whose_challenge_the_staff_answer_says_so(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = engine(_request_with_challenges([], others=1))
    assert cli.main(["answer", REQUEST_ID], env(fake)) == 1
    assert "waits for the service's staff to answer the courier" in capsys.readouterr().err
    fake = engine(_request_with_challenges([], others=0))
    assert cli.main(["answer", REQUEST_ID], env(fake)) == 1
    assert f"no challenge waits for request {REQUEST_ID}" in capsys.readouterr().err
    assert not any(r["method"] == "POST" for r in fake.requests)


def test_another_organizations_request_id_answers_nothing(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """Hostile: an id the caller may not read is unknown, as a challenge and as a request."""
    stranger = "0193a1b2-eeee-7000-8000-00000000000f"
    fake = engine(_request_with_challenges([_waiting()]))
    monkeypatch.setattr("builtins.input", lambda prompt="": pytest.fail("nothing is asked"))
    assert cli.main(["answer", stranger], env(fake)) == 1
    assert "no waiting challenge or request has that id" in capsys.readouterr().err
    assert [r["path"] for r in fake.requests] == [
        f"/v1/interventions/{stranger}",
        f"/v1/tracking-requests/{stranger}/challenges",
        f"/v1/runs/{stranger}/questions",
    ]
    assert cli.main(["answer", "eeeeee"], env(fake)) == 1
    assert "no waiting challenge or request starts with that" in capsys.readouterr().err
    assert not any(r["method"] == "POST" for r in fake.requests)


def test_track_waits_through_a_try_within_the_wait_and_through_a_review(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """A next try minutes away, or a review with no time set: the result may still come within
    the wait, so `courier track` keeps waiting (2026-12-09)."""
    stages = iter(
        [
            view(stage="looking_up", message="Looking up your parcel at Sky King. The last try did not work.",
                 in_progress=False, next_try_at=_soon(10)),
            view(stage="looking_up", message="Looking up your parcel at Sky King.", in_progress=False),
            view(stage="tracked", message="Status: in transit.", last_event_at="2026-12-07T09:05:00Z"),
        ]
    )  # fmt: skip
    events = [{"occurred_at": "2026-12-07T09:05:00Z", "raw_status": "In Transit", "source": "courier"}]

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST":
            return 201, view(stage="looking_up", message="Looking up your parcel at Sky King."), {}
        if "/events" in path:
            return 200, {"items": events, "next_cursor": None}, {}
        return 200, next(stages), {}

    fake = engine(route)
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "In Transit" in printed
    assert "courier show" not in printed


# --------------------------------------------------------------------------- 2026-12-09: one command

PICTURE = base64.b64encode(b"GIF89a-invented-picture").decode()


def _challenge_item(challenge_id: str, kind: str = "captcha", **extra: Any) -> dict[str, Any]:
    item: dict[str, Any] = {
        "id": challenge_id, "kind": kind, "prompt": "Type the letters in the picture",
        "status": "pending", "expires_at": _soon(10), "provider_code": "skyking",
        "tracking_number": "SK123456", "purpose": "lookup", "request_id": REQUEST_ID,
        "response_format": {"min_length": 4, "max_length": 8, "charset": "alphanumeric"},
    }  # fmt: skip
    if kind == "captcha":
        item["has_image"] = True
        item["image"] = {"content_type": "image/gif", "data": PICTURE}
    item.update(extra)
    return item


class Story:
    """An Engine that walks a request through `stages` (one per GET of the request) and offers
    the challenges each stage lists; records every answer sent."""

    def __init__(self, stages: list[tuple[dict[str, Any], list[dict[str, Any]], int]]) -> None:
        self.stages = stages
        self.at = 0
        self.sent: list[tuple[str, Any]] = []
        self.events = [{"occurred_at": "2026-12-07T09:05:00Z", "raw_status": "Out For Delivery",
                        "source": "courier", "location": {"city": "Ambala"}}]  # fmt: skip

    def route(self, method: str, path: str, body: Any) -> Reply:
        # The challenges of the stage the request was last seen at.
        request, challenges, others = self.stages[min(max(self.at - 1, 0), len(self.stages) - 1)]
        if method == "POST" and path == "/v1/tracking-requests":
            return 201, view(stage="looking_up", message="Looking up your parcel at Sky King."), {}
        if method == "POST" and path.endswith("/response"):
            self.sent.append((path.split("/")[3], body))
            return 202, {"status": "answered"}, {}
        if method == "PUT" and path.endswith("/extras"):
            self.sent.append(("extras", body))
            return 200, {"id": REQUEST_ID, "stage": "looking_up", "message": "Looking up your parcel."}, {}
        if path == f"/v1/tracking-requests/{REQUEST_ID}":
            self.at += 1
            return 200, self.stages[min(self.at - 1, len(self.stages) - 1)][0], {}
        if path == f"/v1/tracking-requests/{REQUEST_ID}/challenges":
            return 200, {"items": challenges, "answered_by_others": others}, {}
        if "/events" in path:
            return 200, {"items": self.events, "next_cursor": None}, {}
        for stage in self.stages:
            for item in stage[1]:
                if path == f"/v1/interventions/{item['id']}":
                    return 200, item, {}
        return NOT_FOUND_REPLY


def _terminal(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)


DONE = view(stage="first_result", message="Status: out for delivery. First result.",
            last_event_at="2026-12-07T09:05:00Z")  # fmt: skip


def test_track_asks_the_picture_check_in_place_asks_again_after_a_wrong_answer_and_prints_the_result(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any, home: Path
) -> None:
    """The owner (2026-12-09): the picture check is answered like on a website, and the data is
    shown by itself after it, without another command."""
    first = _challenge_item("0193a1b2-cccc-7000-8000-00000000000a")
    second = _challenge_item("0193a1b2-cccc-7000-8000-00000000000b")
    asking = view(stage="needs_person", message="Sky King asks for a picture check.", in_progress=False,
                  next="courier answer " + REQUEST_ID)  # fmt: skip
    story = Story([(asking, [first], 0), (asking, [first], 0), (asking, [second], 0), (DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    typed = iter(["WRONG1", "R1GHT2"])
    monkeypatch.setattr("builtins.input", lambda prompt="": next(typed))
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert story.sent == [
        (first["id"], {"response": "WRONG1"}),
        (second["id"], {"response": "R1GHT2"}),
    ], "each challenge is asked once, the new one after the wrong answer too"
    assert printed.count("Type the letters in the picture") == 2
    assert "Picture saved" in printed or "challenge-" not in printed
    assert "Out For Delivery  at Ambala" in printed
    assert "courier answer" not in printed and "courier challenges" not in printed


def test_track_asks_a_one_time_code_and_a_login_challenge_with_hidden_secrets(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    otp = _challenge_item("0193a1b2-cccc-7000-8000-00000000000c", kind="otp",
                          prompt="Enter the code sent to your phone",
                          response_format={"min_length": 6, "max_length": 6, "charset": "digits"})  # fmt: skip
    login = _challenge_item("0193a1b2-cccc-7000-8000-00000000000d", kind="login", prompt="Sign in to Sky King",
                            response_format=None,
                            fields=[{"name": "email", "label": "Email", "secret": False},
                                    {"name": "password", "label": "Password", "secret": True}])  # fmt: skip
    asking = view(stage="needs_person", message="Sky King asks for a one-time code sent to you.", in_progress=False)
    story = Story([(asking, [otp], 0), (asking, [otp, login], 0), (DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    shown: list[str] = []
    hidden: list[str] = []
    typed = iter(["12a", "123456", "ops@example.com"])

    def visible(prompt: str = "") -> str:
        shown.append(prompt)
        return next(typed)

    def secret(prompt: str = "") -> str:
        hidden.append(prompt)
        return "INVENTED-PASSWORD"

    monkeypatch.setattr("builtins.input", visible)
    monkeypatch.setattr(cli.getpass, "getpass", secret)
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    assert story.sent == [
        (otp["id"], {"response": "123456"}),
        (login["id"], {"answer": {"email": "ops@example.com", "password": "INVENTED-PASSWORD"}}),
    ]
    assert shown == ["Answer: ", "Answer: ", "Email: "]
    assert hidden == ["Password: "]
    printed = capsys.readouterr().out
    assert "INVENTED-PASSWORD" not in printed
    assert "Not sent: the answer expects 6 digits" in printed
    assert "Out For Delivery" in printed


def test_track_asks_the_login_a_courier_needs_email_first_and_waits_for_the_result(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    needs = view(stage="needs_login", message="Sky King needs your login (email or username, password). "
                 "The lookup starts by itself once it is given.", in_progress=False,
                 credential_kinds=["password", "username"], next="courier login-for " + REQUEST_ID)  # fmt: skip
    looking = view(stage="looking_up", message="Looking up your parcel at Sky King.")
    story = Story([(needs, [], 0), (looking, [], 0), (DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    order: list[str] = []
    monkeypatch.setattr("builtins.input", lambda prompt="": order.append(prompt) or "ops@example.com")
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": order.append(prompt) or "INVENTED-PASSWORD")
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    assert order == ["Username / email: ", "Password (hidden): "]
    assert story.sent == [("extras", {"username": "ops@example.com", "password": "INVENTED-PASSWORD"})]
    printed = capsys.readouterr().out
    assert "Out For Delivery" in printed
    assert "INVENTED-PASSWORD" not in printed
    assert "courier login-for" not in printed
    # Said once (2026-12-09: give_login said it again, with the courier's name in front).
    assert printed.count("needs your login") == 1, printed
    assert "Sky King: Sky King" not in printed


def test_track_says_once_that_the_staff_answer_and_keeps_waiting(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    staff = view(stage="needs_person", in_progress=False,
                 message="Sky King asks the service's staff to solve a picture check; the lookup goes on "
                 "by itself once they do.")  # fmt: skip
    story = Story([(staff, [], 1)] * 4 + [(DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": pytest.fail("nothing is the user's to answer"))
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert printed.count("Waiting for the service's staff") == 1
    assert "Out For Delivery" in printed


def test_an_expired_challenge_is_not_asked_while_waiting(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    gone = _challenge_item("0193a1b2-cccc-7000-8000-00000000000e", expires_at="2020-01-01T00:00:00Z")
    asking = view(stage="needs_person", message="Sky King asks for a picture check.", in_progress=False)
    story = Story([(asking, [gone], 0), (DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": pytest.fail("an expired challenge is not asked"))
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    assert story.sent == []
    assert "expired" in capsys.readouterr().out


def test_the_first_build_of_a_new_courier_asks_its_question_in_place(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    question = _challenge_item("0193a1b2-cccc-7000-8000-00000000000f", kind="otp", purpose="build",
                               tracking_number=None, prompt="Enter the code Demo Portal sent you",
                               response_format={"min_length": 4, "max_length": 8, "charset": "digits"})  # fmt: skip
    asking = view(stage="needs_person", message="Demo Portal asks for a one-time code sent to you.",
                  in_progress=False)  # fmt: skip
    building = view(stage="looking_up", message="Looking up your parcel at Demo Portal.")
    story = Story([(building, [], 0), (asking, [question], 0), (building, [], 0), (DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": "4321")
    assert cli.main(["track", "Demo Portal", "PORTAL-OK-1"], env(fake)) == 0
    assert story.sent == [(question["id"], {"response": "4321"})]
    printed = capsys.readouterr().out
    assert "which anyone could have changed" in printed, "the AI's question carries its warning"
    assert "Out For Delivery" in printed


def test_answer_and_login_for_wait_for_the_result_in_a_terminal_only(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    item = _challenge_item(CHALLENGE_ID)
    story = Story([(view(stage="looking_up", message="Looking up your parcel at Sky King."), [], 0), (DONE, [], 0)])
    route = story.route

    def with_item(method: str, path: str, body: Any) -> Reply:
        if path == f"/v1/interventions/{CHALLENGE_ID}":
            return 200, item, {}
        return route(method, path, body)

    fake = engine(with_item)
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": "ABCD12")
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "Answer sent." in printed and "Out For Delivery" in printed
    # Not a terminal: the answer is sent and nothing more is asked.
    monkeypatch.setattr(sys.stdout, "isatty", lambda: False, raising=False)
    for saved in Path().glob("challenge-*"):
        saved.unlink()
    fake = engine(with_item)
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    assert [r["method"] for r in fake.requests] == ["GET", "GET", "POST"]
    # login-for in a terminal waits too.
    needs = view(stage="needs_login", message="Sky King needs your login.", credential_kinds=["api_key"])
    story = Story([(needs, [], 0), (DONE, [], 0)])
    fake = engine(story.route)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(cli.getpass, "getpass", lambda prompt="": "INVENTED-KEY")
    assert cli.main(["login-for", REQUEST_ID], env(fake)) == 0
    assert story.sent == [("extras", {"api_key": "INVENTED-KEY"})]
    printed = capsys.readouterr().out
    assert "Out For Delivery" in printed
    assert printed.count("needs your login") == 1, printed


def test_a_challenge_is_never_asked_twice_while_the_lookup_keeps_failing(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """2026-12-09 review: after an answer the Engine may still list the same challenge for a
    moment (answered, not yet taken by the courier), and a failing lookup may stay at
    needs_person for many polls; its id is asked once only. `courier answer` passes the id it
    sent on to the waiting, so that one is not asked again either."""
    item = _challenge_item(CHALLENGE_ID)
    asking = view(stage="needs_person", message="Sky King asks for a picture check.", in_progress=False)
    failing = view(stage="looking_up", message="Looking up your parcel at Sky King.", in_progress=True)
    story = Story([(asking, [item], 0)] * 5 + [(failing, [], 0)] * 2 + [(asking, [item], 0)] * 3 + [(DONE, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    asked: list[str] = []
    monkeypatch.setattr("builtins.input", lambda prompt="": asked.append(prompt) or "ABCD12")
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    assert story.sent == [(CHALLENGE_ID, {"response": "ABCD12"})]
    assert asked == ["Answer: "]
    assert "Out For Delivery" in capsys.readouterr().out
    # `courier answer <challenge>` then waits: the same id, still listed, is not asked again.
    for saved in Path().glob("challenge-*"):
        saved.unlink()
    story = Story([(asking, [item], 0)] * 3 + [(DONE, [], 0)])
    route = story.route

    def with_item(method: str, path: str, body: Any) -> Reply:
        if path == f"/v1/interventions/{CHALLENGE_ID}":
            return 200, item, {}
        return route(method, path, body)

    fake = engine(with_item)
    asked.clear()
    assert cli.main(["answer", CHALLENGE_ID], env(fake)) == 0
    assert asked == ["Answer: "]
    assert story.sent == [(CHALLENGE_ID, {"response": "ABCD12"})]
    for saved in Path().glob("challenge-*"):
        saved.unlink()


def test_a_failed_first_build_says_plainly_when_it_tries_again_in_local_time(
    engine: Any, india: None, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """2026-12-09 live test: the build failed and `courier track` ended with "The next try is
    after 2026-12-10 17:45 UTC" and "It goes on by itself". Now: the system could not learn to
    read the courier yet, when it tries again in this computer's time, and where the result
    comes."""
    failed = view(stage="looking_up", in_progress=False, next_try_at="2099-12-10T17:45:00Z",
                  message="The system could not learn to read Demo Portal's tracking yet. It tries again by "
                  "itself after 2099-12-10 17:45 UTC, and your result comes then.")  # fmt: skip
    story = Story([(failed, [], 0)])
    fake = engine(story.route)
    _terminal(monkeypatch)
    assert cli.main(["track", "Demo Portal", "PORTAL-OK-1"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "could not learn to read Demo Portal's tracking yet" in printed
    assert "after 2099-12-10 23:15 IST" in printed
    assert "Nothing more happens until 2099-12-10 23:15 IST" in printed
    assert "webhook" in printed and f"courier show {REQUEST_ID}" in printed
    assert "UTC" not in printed
    assert "It goes on by itself" not in printed


def test_server_times_are_said_in_local_time(india: None) -> None:
    assert cli.localise("trying again at 2026-12-09 10:10 UTC.") == "trying again at 2026-12-09 15:40 IST."
    assert cli.localise("last update 2026-12-09T20:00:00 UTC") == "last update 2026-12-10 01:30 IST"
    assert cli.localise("no time here") == "no time here"
    assert cli.moment_text("2026-12-09T10:10:00Z") == "2026-12-09 15:40 IST"
    assert cli.moment_text(None) == "-"


def test_answer_by_request_id_when_the_staff_answer_waits_instead_of_failing(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    story = Story([(view(stage="needs_person", message="x", in_progress=False), [], 1), (DONE, [], 0)])

    def route(method: str, path: str, body: Any) -> Reply:
        if path.startswith("/v1/interventions/"):
            return NOT_FOUND_REPLY
        return story.route(method, path, body)

    fake = engine(route)
    _terminal(monkeypatch)
    assert cli.main(["answer", REQUEST_ID], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "answered by the service's staff" in printed
    assert "Out For Delivery" in printed


def _unknown(method: str, path: str, body: Any) -> Reply:
    if method == "POST" and path == "/v1/tracking-requests" and not (body or {}).get("new_courier"):
        return 409, {"error": {"code": "unknown_courier", "details": {"name": "Dumy Couer"},
                               "message": "No courier named Dumy Couer is known yet. Add it as a new "
                               "courier? (send new_courier: true)"}}, {}  # fmt: skip
    if method == "POST":
        return 201, view(stage="looking_up", message="Looking for Dumy Couer's website.", in_progress=False,
                         next_try_at=_soon(600)), {}  # fmt: skip
    return 404, {"error": {"code": "not_found", "message": "not found"}}, {}


def test_an_unknown_courier_is_added_at_once_without_a_question(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    # 2026-12-10, the owner: no y/N question for a new courier (a name nearly like a known
    # courier's is still offered as "did you mean" first, by the Engine).
    fake = engine(_unknown)
    _terminal(monkeypatch)
    asked: list[str] = []
    monkeypatch.setattr("builtins.input", lambda prompt="": asked.append(prompt) or "")
    assert cli.main(["track", "Dumy Couer", "SK123456"], env(fake)) == 0
    assert asked == []
    posts = [r["body"] for r in fake.requests if r["method"] == "POST"]
    assert posts[-1] == {"provider_name": "Dumy Couer", "tracking_number": "SK123456", "new_courier": True}
    printed = capsys.readouterr().out
    assert "Dumy Couer is a new courier: the system finds its website" in printed
    assert "new_courier" not in printed


def test_an_unknown_courier_outside_a_terminal_is_added_too(engine: Any, capsys: Any) -> None:
    fake = engine(_unknown)
    assert cli.main(["track", "Dumy Couer", "SK123456"], env(fake)) == 0
    posts = [r["body"] for r in fake.requests if r["method"] == "POST"]
    assert posts[-1]["new_courier"] is True


def test_none_of_these_is_the_confirmation_and_a_suggestion_says_it_is_being_set_up(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    def route(method: str, path: str, body: Any) -> Reply:
        if not (body or {}).get("new_courier") and "provider_code" not in (body or {}):
            return 409, {"error": {"code": "did_you_mean", "message": "Did you mean ...", "details": {
                "candidates": [{"code": "dummy", "name": "Dummy Courier", "status": "live"},
                               {"code": "dummyb", "name": "Dummy Couriers", "status": "building"}]}}}, {}  # fmt: skip
        return 201, view(stage="tracked", message="Status: in transit."), {}

    fake = engine(route)
    _terminal(monkeypatch)
    asked: list[str] = []
    monkeypatch.setattr("builtins.input", lambda prompt="": asked.append(prompt) or "n")
    assert cli.main(["track", "Dumy Couer", "SK123456"], env(fake)) == 0
    assert asked == ["Which one? "], "n) is the confirmation; nothing else is asked"
    assert fake.requests[1]["body"]["new_courier"] is True
    printed = capsys.readouterr().out
    assert "2) Dummy Couriers (dummyb)  (being set up)" in printed
    assert "1) Dummy Courier (dummy)\n" in printed


def test_a_courier_picked_by_its_name_alone_is_sent_with_the_typed_name(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST" and "provider_code" not in (body or {}):
            return 409, {"error": {"code": "did_you_mean", "message": "Did you mean ...", "details": {
                "candidates": [{"code": "dummy", "name": "Dummy Courier", "status": "live"}]}}}, {}  # fmt: skip
        if method == "POST":
            return 200, {"code": "dummy", "name": "Dummy Courier", "state": "ready",
                         "message": "Dummy Courier is ready; send a tracking number to track."}, {}  # fmt: skip
        return 404, {"error": {"code": "not_found", "message": "not found"}}, {}

    fake = engine(route)
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: False, raising=False)
    monkeypatch.setattr("builtins.input", lambda prompt="": "1")
    assert cli.main(["track", "Dumy"], env(fake)) == 3, "outside a terminal no choice is made"
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    fake = engine(route)
    monkeypatch.setattr("builtins.input", answers({"Which": "1", "Tracking": ""}))
    assert cli.main(["track", "Dumy"], env(fake)) == 0
    assert fake.requests[-1]["body"] == {"provider_name": "Dumy", "provider_code": "dummy"}
    assert fake.requests[-1]["path"] == "/v1/couriers/find"


def test_a_platform_admin_finds_any_request_by_the_start_of_its_id(engine: Any, capsys: Any) -> None:
    other = "0193a1b2-dddd-7000-8000-000000000009"

    def route(method: str, path: str, body: Any) -> Reply:
        if path.startswith("/v1/tracking-requests?") and "scope=organization" in path:
            return 422, {"error": {"code": "validation_failed", "message": "platform admins have no organization"}}, {}
        if path.startswith("/v1/tracking-requests?") and "scope=all" in path:
            return 200, {"items": [view(id=other, requested_by="someone@example.com")], "next_cursor": None}, {}
        if path.startswith("/v1/tracking-requests?"):
            return 200, {"items": [], "next_cursor": None}, {}
        if path == f"/v1/tracking-requests/{other}":
            return 200, view(id=other, stage="tracked", message="Status: in transit."), {}
        if path.startswith(f"/v1/tracking-requests/{other}/events"):
            return 200, {"items": [], "next_cursor": None}, {}
        return NOT_FOUND_REPLY

    fake = engine(route)
    assert cli.main(["show", "0193a1b2-dd"], env(fake)) == 0
    assert f"Request   {other}" in capsys.readouterr().out
    assert cli.main(["list", "--all"], env(fake)) == 0
    assert "someone@example.com" in capsys.readouterr().out


def test_show_gives_the_command_for_what_a_request_waits_for(engine: Any, capsys: Any) -> None:
    request = view(stage="needs_person", message="Sky King asks for a picture check.",
                   next=f"courier answer {REQUEST_ID}")  # fmt: skip

    def route(method: str, path: str, body: Any) -> Reply:
        if "/events" in path:
            return 200, {"items": [], "next_cursor": None}, {}
        return 200, request, {}

    fake = engine(route)
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    assert f"Next      courier answer {REQUEST_ID}" in capsys.readouterr().out


def test_json_never_asks_nor_waits(engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any) -> None:
    asking = view(stage="needs_person", message="Sky King asks for a picture check.")
    fake = engine(lambda m, p, b: (201 if m == "POST" else 200, asking, {}))
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": pytest.fail("nothing is asked with --json"))
    assert cli.main(["track", "Sky King", "SK123456", "--json"], env(fake)) == 0
    assert len(fake.requests) == 1
    assert json.loads(capsys.readouterr().out)["stage"] == "needs_person"


def test_show_gives_a_new_couriers_status_as_provisional(engine: Any, capsys: Any) -> None:
    says = {"raw_status": "out-for-delivery", "raw_description": None, "occurred_at": "2026-12-09T08:00:00Z",
            "classified": False, "provisional_status": "OUT_FOR_DELIVERY"}  # fmt: skip
    request = view(stage="first_result", shipment_status="UNKNOWN", courier_says=says)

    def route(method: str, path: str, body: Any) -> Reply:
        if "/events" in path:
            return 200, {"items": [], "next_cursor": None}, {}
        return 200, request, {}

    fake = engine(route)
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    assert 'Status    out for delivery (provisional: Sky King says "out-for-delivery")' in capsys.readouterr().out
    # Classified (an admin approved the mapping): the status as it is, nothing provisional.
    request = view(stage="tracked", shipment_status="OUT_FOR_DELIVERY",
                   courier_says={**says, "classified": True, "provisional_status": None})  # fmt: skip
    assert cli.main(["show", REQUEST_ID], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "Status    out for delivery\n" in printed
    assert "provisional" not in printed


def test_login_for_asks_who_signs_in_before_the_password(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    """The Engine lists a first build's kinds alphabetically: the person is still asked for the
    e-mail first, visibly, and then the password, hidden."""
    message = (
        f"Demo Portal needs your login (email or username, password). Give it with: courier login-for "
        f"{REQUEST_ID} (the lookup then starts by itself)."
    )

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "GET":
            return 200, view(stage="needs_login", message=message, credential_kinds=["password", "username"]), {}
        return 200, {"id": REQUEST_ID, "stage": "looking_up", "message": "Looking up your parcel.",
                     "secrets_held": sorted(body), "released": True}, {}  # fmt: skip

    fake = engine(route)
    asked: list[str] = []

    def typed(prompt: str = "") -> str:
        asked.append(prompt)
        return "S3cret-Portal-pw" if "Password" in prompt else "ops@demo-portal.example"

    monkeypatch.setattr(cli.getpass, "getpass", typed)
    monkeypatch.setattr("builtins.input", typed)
    assert cli.main(["login-for", REQUEST_ID], env(fake)) == 0
    assert asked == ["Username / email: ", "Password (hidden): "]
    assert fake.requests[-1]["body"] == {"username": "ops@demo-portal.example", "password": "S3cret-Portal-pw"}
    printed = capsys.readouterr().out
    assert message in printed
    assert "S3cret-Portal-pw" not in printed


def test_a_moment_without_the_server_is_waited_out(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    replies = iter([(503, None), (503, None), (200, DONE)])
    story = Story([(DONE, [], 0)])

    def route(method: str, path: str, body: Any) -> Reply:
        if path == f"/v1/tracking-requests/{REQUEST_ID}":
            status, answer = next(replies)
            return status, answer, {}
        return story.route(method, path, body)

    fake = engine(route)
    _terminal(monkeypatch)
    assert cli.main(["track", "Sky King", "SK123456"], env(fake)) == 0
    assert "Out For Delivery" in capsys.readouterr().out


# --------------------------------------------------------------------------- 2026-12-10: more details


def _more_engine(engine: Any, more: str | None) -> Any:
    """Sky King shows two scans to anyone and five after the customer's mobile number and code."""
    basic = [{"occurred_at": "2026-12-07T09:05:00Z", "raw_status": "Booked", "source": "courier"}]
    full = [*basic, {"occurred_at": "2026-12-08T09:05:00Z", "raw_status": "Out For Delivery", "source": "courier"}]
    asked = {"details": False}

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST" and path.endswith("/refresh?details=true"):
            asked["details"] = True
            return 202, {"result": "job_created"}, {}
        if method == "POST":
            return 201, view(stage="looking_up", message="Looking up your parcel at Sky King."), {}
        if "/events" in path:
            # The shared history never holds what was behind the customer's details.
            return 200, {"items": basic, "next_cursor": None}, {}
        mine = {"fetched_at": "2026-12-08T10:00:00Z", "events": full} if asked["details"] else None
        return 200, view(stage="tracked", message="Status: in transit.", more_details=more,
                         details=mine, last_event_at="2026-12-08T09:05:00Z"), {}  # fmt: skip

    return engine(route)


def _terminal(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)


def test_the_basic_result_comes_first_then_more_details_are_offered_and_fetched_on_a_yes(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = _more_engine(engine, "mobile")
    _terminal(monkeypatch)
    questions: list[str] = []
    monkeypatch.setattr("builtins.input", lambda prompt="": questions.append(prompt) or "y")
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    printed = capsys.readouterr().out
    # The basic history is printed before the offer; the full one after the yes.
    assert printed.index("Booked") < printed.index("after the mobile number given at booking")
    assert questions == ["Get them now? [y/N] "], "offered once, never again after the details"
    after = printed.split("mobile number given at booking", 1)[1]
    assert "Full history" in after
    assert "Out For Delivery" in after
    assert [r["path"] for r in fake.requests if r["method"] == "POST"][-1].endswith("/refresh?details=true")


def test_a_refused_details_lookup_leaves_the_tracked_result_a_success(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    basic = [{"occurred_at": "2026-12-07T09:05:00Z", "raw_status": "Booked", "source": "courier"}]

    def route(method: str, path: str, body: Any) -> Reply:
        if method == "POST" and "details=true" in path:
            return 409, {"error": {"code": "lookup_running", "message": "a lookup of this number is running"}}, {}
        if method == "POST":
            return 201, view(stage="looking_up", message="Looking up your parcel at Sky King."), {}
        if "/events" in path:
            return 200, {"items": basic, "next_cursor": None}, {}
        return 200, view(stage="tracked", message="Status: booked.", more_details="mobile",
                         last_event_at="2026-12-07T09:05:00Z"), {}  # fmt: skip

    fake = engine(route)
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": "y")
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "No more details now" in printed
    assert f"courier details {REQUEST_ID}" in printed


def test_more_details_declined_are_left_for_later(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = _more_engine(engine, "email")
    _terminal(monkeypatch)
    monkeypatch.setattr("builtins.input", lambda prompt="": "")
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    printed = capsys.readouterr().out
    assert "after the e-mail given at booking" in printed
    assert f"Later, if you like: courier details {REQUEST_ID}" in printed
    assert not any("details=true" in r["path"] for r in fake.requests)


def test_a_courier_that_shows_everything_asks_nothing_more(
    engine: Any, monkeypatch: pytest.MonkeyPatch, capsys: Any
) -> None:
    fake = _more_engine(engine, None)
    _terminal(monkeypatch)

    def no_question(prompt: str = "") -> str:
        raise AssertionError(f"asked: {prompt}")

    monkeypatch.setattr("builtins.input", no_question)
    assert cli.main(["track", "Sky King", "990012345"], env(fake)) == 0
    assert "more details" not in capsys.readouterr().out


# --------------------------------------------------------------------------- DAF Phase 6: lifecycle


def test_the_lifecycle_commands_send_what_the_engine_expects(engine: Any, capsys: Any, tmp_path: Any) -> None:
    charter = tmp_path / "charter.json"
    charter.write_text('{"goal": "Read events."}')

    def route(method: str, path: str, body: Any) -> Reply:
        if path == "/v1/tasks/acme/lifecycle" and method == "GET":
            return 200, {"state": "supervised", "riskClass": "B", "events": [
                {"from": "offline_replay", "to": "supervised", "gate": "G3", "approvedBy": "program"}],
                "paths": [{"pathId": "P-1", "state": "observed"}]}, {}  # fmt: skip
        if path == "/v1/explorations/" + REQUEST_ID + "/decide":
            return 200, {"state": "approved"}, {}
        return 200, {"state": "production"}, {}

    fake = engine(route)
    assert cli.main(["lifecycle", "acme"], env(fake)) == 0
    assert "acme: supervised" in capsys.readouterr().out
    assert cli.main(["lifecycle", "acme", "propose", "--risk", "C"], env(fake)) == 0
    assert cli.main(["lifecycle", "acme", "charter", "--file", str(charter), "--ref", "kept"], env(fake)) == 0
    assert cli.main(["lifecycle", "acme", "ban_path", "--path", "P-pay"], env(fake)) == 0
    assert cli.main(["lifecycle", "acme", "accept_fix", "--repair", REQUEST_ID], env(fake)) == 0
    assert cli.main(["supervised-run", "acme", REQUEST_ID, "--agent-actions", "2", "--no-logout"], env(fake)) == 0
    assert cli.main(["explore", REQUEST_ID, "approve", "P-1,P-2"], env(fake)) == 0
    assert cli.main(["explore", REQUEST_ID, "refuse"], env(fake)) == 0
    sent = [(r["method"], r["path"], r["body"]) for r in fake.requests]
    assert sent[1:] == [
        ("POST", "/v1/tasks/acme/lifecycle", {"riskClass": "C"}),
        ("POST", "/v1/tasks/acme/lifecycle/step", {"step": "charter", "ref": "kept",
                                                   "charter": {"goal": "Read events."}}),  # fmt: skip
        ("POST", "/v1/tasks/acme/lifecycle/step", {"step": "ban_path", "pathId": "P-pay"}),
        ("POST", "/v1/tasks/acme/lifecycle/step", {"step": "accept_fix", "repairId": REQUEST_ID}),
        ("POST", "/v1/tasks/acme/supervised-runs", {"jobId": REQUEST_ID, "agentActions": 2, "humanOverride": False,
                                                    "logoutVerified": False, "accepted": True}),  # fmt: skip
        ("POST", f"/v1/explorations/{REQUEST_ID}/decide", {"approve": ["P-1", "P-2"]}),
        ("POST", f"/v1/explorations/{REQUEST_ID}/decide", {"approve": []}),
    ]


@pytest.mark.parametrize(
    "argv",
    [
        ["lifecycle"],
        ["lifecycle", "Bad Key"],
        ["lifecycle", "acme", "charter", "extra"],
        ["lifecycle", "acme", "charter", "--ref", "charter.json"],
        ["lifecycle", "acme", "charter", "--file", "/nowhere/charter.json"],
        ["lifecycle", "acme", "charter", "--file", "/dev/null"],
        ["supervised-run", "acme", "not-a-job"],
        ["supervised-run", "acme", REQUEST_ID, "--agent-actions", "x"],
        ["explore", REQUEST_ID, "approve"],
        ["explore", REQUEST_ID, "approve", ","],
        ["supervised-run", "a/b", REQUEST_ID],
        ["supervised-run", "acme", REQUEST_ID, "--agent-actions", "\u00b2"],
        ["explore", REQUEST_ID, "maybe"],
        ["explorations", "x"],
    ],
)
def test_a_wrong_lifecycle_command_sends_nothing(argv: list[str], engine: Any) -> None:
    fake = engine(lambda m, p, b: (200, {}, {}))
    assert cli.main(argv, env(fake)) == 2
    assert fake.requests == []


def test_the_transport_view_says_what_was_measured_and_what_to_do_next(engine: Any, capsys: Any) -> None:
    def seen(**said: Any) -> str:
        step = {"task": "bookfinder", "stage": "do_search", "step": "read", "transport": "hybrid:tap",
                "rungs": ["hybrid:tap", "hybrid:inpage"], "state": "candidate", **said}  # fmt: skip
        fake = engine(lambda *_: (200, {"switch": [], "steps": [step], "endpoints": []}, {}))
        assert cli.main(["transport", "bookfinder"], env(fake)) == 0
        return str(capsys.readouterr().out)

    out = seen(reason="adapter_changed\x1b[2J")
    assert "courier transport budget bookfinder do_search read --level L1 --total 20" in out
    assert "L2: ask from inside the page" in out
    assert "\x1b" not in out
    numbers = {"runs": 12, "cheaper": 3, "fallbacks": 1, "browserMs": 900, "cheaperMs": 110}
    out = seen(state="shadowing", shadowEqual=4, shadowRequired=5, last30Days=numbers,
               budget={"level": "L2", "used": 4, "total": 20})  # fmt: skip
    assert "shadow 4/5" in out
    assert "12 runs, 3 without the browser's way, 1 fallbacks; browser 900 ms, the other way 110 ms" in out
    assert "approved: level L2, 4 of 20 probes used" in out
    assert "transport budget" not in out
    assert "to use it: courier transport promote bookfinder do_search read" in seen(state="promotable")
    assert "to use it" not in seen(state="promoted", last30Days=None, budget=None, rungs=None)


def test_the_transport_commands_send_what_the_engine_expects(engine: Any, capsys: Any) -> None:
    def route(method: str, path: str, body: Any) -> Reply:
        if method == "GET":
            return 200, {"switch": [], "steps": [{"task": "acme", "stage": "lookup", "step": "search",
                         "state": "shadowing", "transport": "hybrid:inpage", "shadowEqual": 3, "primaryRuns": 0}],
                         "endpoints": [{"endpointId": "ep_0a0b0c0d", "method": "GET", "origin": "portal.test",
                         "pathTemplate": "/track", "status": "candidate", "stableRuns": 5}]}, {}  # fmt: skip
        if path.endswith("/budget"):
            return 201, {"budget": REQUEST_ID, "state": "approved_shadow"}, {}
        return 200, {"state": "primary_with_fallback"}, {}

    fake = engine(route)
    assert cli.main(["transport", "acme"], env(fake)) == 0
    shown = capsys.readouterr().out
    assert "probing: off" in shown
    assert "acme lookup.search: shadowing hybrid:inpage (shadow 3/10, primary 0/10)" in shown
    assert cli.main(["transport", "switch", "all", "on"], env(fake)) == 0
    budget = ["transport", "budget", "acme", "lookup", "search", "--level", "L2", "--total", "20",
              "--per-day", "5", "--days", "7", "--terms-confirmed"]  # fmt: skip
    assert cli.main(budget, env(fake)) == 0
    assert cli.main(["transport", "promote", "acme", "lookup", "search"], env(fake)) == 0
    sent = [(r["method"], r["path"], r["body"]) for r in fake.requests]
    assert sent == [
        ("GET", "/v1/transport?task=acme", None),
        ("POST", "/v1/transport/switch", {"scope": "all", "probing": True}),
        ("POST", "/v1/tasks/acme/transport/lookup/search/budget",
         {"level": "L2", "total": 20, "perDay": 5, "days": 7, "termsConfirmed": True}),  # fmt: skip
        ("POST", "/v1/tasks/acme/transport/lookup/search/decide", {"action": "promote"}),
    ]


@pytest.mark.parametrize(
    "argv",
    [
        ["transport", "Bad Key"],
        ["transport", "a", "b"],
        ["transport", "switch", "all"],
        ["transport", "switch", "all", "maybe"],
        ["transport", "switch", "../x", "on"],
        ["transport", "budget", "acme", "lookup", "search", "--level", "L3", "--total", "1", "--per-day", "1",
         "--days", "1"],  # fmt: skip
        ["transport", "budget", "acme", "lookup", "--level", "L1", "--total", "1", "--per-day", "1", "--days", "1"],
        ["transport", "budget", "acme", "lookup", "search", "--level", "L1", "--total", "²", "--per-day", "1",
         "--days", "1"],  # fmt: skip
        ["transport", "promote", "acme", "lookup"],
        ["transport", "launch", "acme", "lookup", "search"],
    ],
)
def test_a_wrong_transport_command_sends_nothing(argv: list[str], engine: Any) -> None:
    fake = engine(lambda m, p, b: (200, {}, {}))
    assert cli.main(argv, env(fake)) == 2
    assert fake.requests == []


def test_the_preflight_view_shows_what_is_wrong_and_all_of_one(engine: Any, capsys: Any) -> None:
    bad = {"task": "book_shop", "state": "failed", "mode": "full", "checkedAt": "2026-12-15T10:00:00Z",
           "environment": {"adapter_version": "1.0.0", "runtime_version": "3.13.1"},
           "suites": [{"name": "program", "result": "passed", "dur_ms": 1},
                      {"name": "browser", "result": "failed", "dur_ms": 9, "detail": "no\x1b[2J bubblewrap"}],
           "look": {"result": "changed", "missing": ["form#search"]}, "pageDiffers": True}  # fmt: skip
    quiet = {"task": "acme", "state": "not_reported", "suites": None, "look": None, "environment": None}
    fake = engine(lambda *_: (200, {"items": [bad, quiet], "maxAgeDays": 7}, {}))
    assert cli.main(["preflight"], env(fake)) == 0
    out = capsys.readouterr().out
    assert "book_shop: FAILED" in out
    assert "browser: failed (no" in out
    assert "\x1b" not in out
    assert "program: passed" not in out
    assert "not found: form#search" in out
    assert "acme: nothing reported" in out
    assert cli.main(["preflight", "book-shop"], env(fake)) == 0
    out = capsys.readouterr().out
    assert "program: passed" in out
    assert "Python 3.13.1" in out
    assert [r["path"] for r in fake.requests] == ["/v1/preflight", "/v1/preflight?task=book_shop"]


def test_a_wrong_preflight_command_sends_nothing(engine: Any) -> None:
    fake = engine(lambda *_: (200, {}, {}))
    assert cli.main(["preflight", "a", "b"], env(fake)) == 2
    assert cli.main(["preflight", "../x"], env(fake)) == 2
    assert fake.requests == []
