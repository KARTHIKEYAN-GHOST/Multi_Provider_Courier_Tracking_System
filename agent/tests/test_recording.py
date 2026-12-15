"""DAF Phase 6 (M13, 12 §3): the recorded agentic run. The recording driver's guardrails, the
fail-closed sanitiser, gate G1 and the procedure lint, the replay harness, and the
script-writer's session without live access."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from ai_repair import recording
from ai_repair.agent.actions import Action
from ai_repair.recording import PROCEDURE_HEADINGS, Recorder, RecordingRefused, lint_bundle, replay

SAMPLE = Path(__file__).parent / "fixtures" / "recording-bundle.sample.json"
NUMBER = "ACME4711REAL"
SECRET = "hunter-two-secret"
PAGE = """<html><head><script>var token = 'hunter-two-secret';</script></head><body>
<form name="track"><label>Tracking number</label><input name="awb" value="ACME4711REAL">
<input type="hidden" name="csrf" value="hunter-two-secret"><button>Track</button></form>
<p>Shipment ACME4711REAL delivered to Jane Doe, 221B Baker Street</p>
<a href="https://courier.example/track/ACME4711REAL">details</a></body></html>"""


def recorder(tmp_path: Path) -> Recorder:
    return Recorder(tmp_path, "demo", deny=[SECRET, NUMBER], numbers=[NUMBER])


def full_procedure(rec: Recorder) -> None:
    for heading in PROCEDURE_HEADINGS:
        rec.write_procedure(heading, f"{heading}: written during the run.")


def test_an_action_without_a_why_is_refused(tmp_path: Path) -> None:
    rec = recorder(tmp_path)
    with pytest.raises(RecordingRefused, match="why"):
        rec.intent("click", why="  ", target="#go")
    assert rec.actions == []


def test_a_literal_value_is_never_typed_and_a_number_is_recorded_by_reference(tmp_path: Path) -> None:
    rec = recorder(tmp_path)
    with pytest.raises(RecordingRefused, match="reference"):
        rec.intent("type", why="fill the search", target="#q", typed="Jane Doe")
    seq = rec.intent("type", why="the task's number into the search box", target="#awb", typed=NUMBER)
    assert rec.actions[-1]["valueRef"] == "param:tracking_number"
    rec.effect(seq, outcome="ok")
    seq = rec.intent("type", why="the stored login", target="#pw", typed="{{login.password}}")
    assert rec.actions[-1]["valueRef"] == "{{login.password}}"
    assert NUMBER not in json.dumps(rec.actions)


def test_a_second_irreversible_action_is_refused(tmp_path: Path) -> None:
    rec = recorder(tmp_path)
    seq = rec.intent("type", why="the person's code", target="#otp", typed="{{answer.code}}")
    rec.effect(seq, outcome="ok")
    # The click after a person's answer is its submit: irreversible, once.
    seq = rec.intent("click", why="submit the code", target="#send")
    assert rec.actions[-1]["irreversible"] is True
    rec.effect(seq, outcome="ok")
    seq = rec.intent("type", why="the code again", target="#otp", typed="{{answer.code}}")
    rec.effect(seq, outcome="ok")
    with pytest.raises(RecordingRefused, match="at most once"):
        rec.intent("click", why="submit it again", target="#send")
    # Straight after the refusal the page still holds the code: any click on it may submit it.
    with pytest.raises(RecordingRefused, match="at most once"):
        rec.intent("click", why="try once more", target="#other")
    rec.effect(rec.intent("open_page", why="start over", target="https://a.example/"), outcome="ok")
    # A declared one too.
    rec.intent("click", why="confirm", target="#confirm", irreversible=True)
    rec.effect(rec._seq, outcome="ok")
    with pytest.raises(RecordingRefused, match="at most once"):
        rec.intent("click", why="confirm again", target="#confirm", irreversible=True)


def test_the_page_skeleton_keeps_structure_and_never_a_value(tmp_path: Path) -> None:
    observation = recording.sanitise_page(1, PAGE, "https://courier.example/track/ACME4711REAL?x=1", [])
    text = json.dumps(observation)
    for value in (SECRET, NUMBER, "Jane", "Baker", "x=1"):
        assert value not in text
    assert observation["urlTemplate"] == "https://courier.example/track/:x"
    assert "Track" in observation["uiVocabulary"]
    form = observation["skeleton"][0]
    assert {c.get("value") for c in form["controls"] if c["tag"] == "input"} == {"<blank>", "<omitted>"}


def test_a_seeded_secret_refuses_the_bundle(tmp_path: Path) -> None:
    # A label that is the secret itself: the sanitiser fails closed.
    with pytest.raises(RecordingRefused):
        recording.sanitise_page(1, "<button>hunter-two-secret</button>", "https://a.example/", [SECRET])
    with pytest.raises(RecordingRefused):
        recorder(tmp_path).note(f"the password is {SECRET}")
    rec = recorder(tmp_path)
    seq = rec.intent("open_page", why="open the tracking page", target="https://a.example/")
    rec.effect(seq, outcome="ok")
    full_procedure(rec)
    rec.procedure["Goal"].append(f"leaked {SECRET}")  # bypassing the lint: the close still refuses
    with pytest.raises(RecordingRefused):
        rec.close(outcome="success", usage={"steps": 3})
    assert not (tmp_path / rec.rec_id).exists()


def test_a_clean_recording_passes_g1_and_replays_its_actions(tmp_path: Path) -> None:
    rec = recorder(tmp_path)
    steps: list[tuple[str, Any, Any]] = []
    seq = rec.intent(
        "open_page", why="the tracking page", expect=["track_form"], target="https://courier.example/"
    )
    rec.effect(
        seq,
        outcome="ok",
        html=PAGE,
        url="https://courier.example/",
        requests=[("GET", "https://courier.example/", 200)],
    )
    seq = rec.intent("type", why="the number", target="input[name=awb]", typed=NUMBER)
    rec.effect(seq, outcome="ok", html=PAGE, url="https://courier.example/")
    seq = rec.intent("click", why="search", expect=["results"], target="button")
    rec.effect(seq, outcome="ok", html=PAGE, url="https://courier.example/track/ACME4711REAL",
               requests=[("POST", "https://courier.example/api/track/ACME4711REAL", 200)])  # fmt: skip
    rec.asked("captcha")
    full_procedure(rec)
    bundle = rec.close(outcome="success", usage={"steps": 3, "input_tokens": 10})
    assert bundle["g1"]["passed"], bundle["g1"]
    folder = tmp_path / rec.rec_id
    names = {p.relative_to(folder).as_posix() for p in folder.rglob("*") if p.is_file()}
    assert {"bundle.json", "actions.jsonl", "network.jsonl", "procedure.md", "agent-session.json"} <= names
    everything = "".join(p.read_text() for p in folder.rglob("*") if p.is_file())
    assert NUMBER not in everything
    assert SECRET not in everything
    actions = [json.loads(line) for line in (folder / "actions.jsonl").read_text().splitlines()]
    replay(actions, lambda *step: steps.append(step))
    assert steps == [
        ("open_page", "https://courier.example/", None),
        ("type", "input[name=awb]", "param:tracking_number"),
        ("click", "button", None),
    ]


def test_g1_fails_on_what_the_lint_checks(tmp_path: Path) -> None:
    rec = recorder(tmp_path)
    seq = rec.intent("click", why="go", target="#x")
    rec.effect(seq, outcome="ok")
    rec.write_procedure("Goal", "a goal")  # the other sections are empty
    bundle = rec.close(outcome="failure", usage=None)
    failed = {c["name"] for c in bundle["g1"]["criteria"] if not c["pass"]}
    assert failed == {"clean_success_per_request_type", "procedure_lint", "usage_from_host"}


def test_the_specs_sample_bundle_passes_g1() -> None:
    sample = json.loads(SAMPLE.read_text())
    result = lint_bundle(sample)
    assert result["passed"], result


def test_the_procedure_lint_wants_the_fixed_headings_in_order() -> None:
    good = "\n".join(f"## {h}\nsomething" for h in PROCEDURE_HEADINGS)
    assert recording.lint_procedure(good) == []
    swapped = "\n".join(f"## {h}\nsomething" for h in reversed(PROCEDURE_HEADINGS))
    assert recording.lint_procedure(swapped)
    assert recording.lint_procedure(good + "\ncall 0123456789") != []


# ----------------------------------------------------------------------------- the toolbox


def toolbox(tmp_path: Path, **options: Any) -> Any:
    from ai_repair.agent.net import Net
    from ai_repair.agent.tools import Toolbox

    from .test_agent import Folder

    return Toolbox(Folder(tmp_path), "demo", Net({"courier.example"}), lambda saved: None,
                   known_numbers=[NUMBER], **options)  # fmt: skip


def test_the_toolbox_records_every_browser_action_and_refuses_one_without_why(tmp_path: Path) -> None:
    rec = Recorder(tmp_path, "demo")
    tools = toolbox(tmp_path, recorder=rec)
    reply, done = tools.run(Action("click", {"selector": "#go"}))
    assert reply.startswith("Refused:")
    assert "why" in reply
    assert not done
    assert rec.actions == []
    # With a why it is recorded (here no browser: the action itself is refused, and recorded so).
    reply, _ = tools.run(Action("click", {"selector": "#go", "why": "open the form"}))
    assert [a["phase"] for a in rec.actions] == ["intent", "effect"]
    assert rec.actions[1]["outcome"] in ("refused", "error")


def test_the_script_writers_session_has_no_live_access(tmp_path: Path) -> None:
    tools = toolbox(tmp_path, synthesis=True)
    for name, args in (
        ("open_page", {"url": "https://courier.example/"}),
        ("http", {"method": "GET", "url": "https://courier.example/"}),
        ("ask_person", {"kind": "otp", "prompt": "code?"}),
        ("run_checks", {}),
    ):
        reply, done = tools.run(Action(name, args))
        assert reply.startswith("Refused:"), name
        assert "no browser, network or person" in reply, name
        assert not done


def test_the_g1_summary_goes_to_the_engine_with_the_claim_and_never_a_value(tmp_path: Path) -> None:
    import httpx

    from ai_repair.engine import EngineClient, Task

    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, json={"g1_passed": True, "state": "synthesising", "path_id": None})

    engine = EngineClient("http://engine:8081", "t" * 40, transport=httpx.MockTransport(handler))
    task = Task(id="t1", kind="new_provider", adapter_key="demo", adapter_version=None, attempts=1,
                request={}, claim_token="claim-1")  # fmt: skip
    rec = recorder(tmp_path)
    seq = rec.intent("type", why="the number", target="#awb", typed=NUMBER)
    rec.effect(seq, outcome="ok", html=PAGE, url="https://courier.example/")
    full_procedure(rec)
    bundle = rec.close(outcome="success", usage={"steps": 1})
    assert engine.recording(task, bundle) == {"g1_passed": True, "state": "synthesising", "path_id": None}
    (request,) = seen
    assert request.url.path == "/internal/v1/repairs/t1/recording"
    assert request.headers["x-claim-token"] == "claim-1"
    body = json.loads(request.content)
    assert set(body) == {"recId", "purpose", "outcome", "criteria", "counts"}
    assert len(body["criteria"]) == len(recording.G1_CRITERIA)
    assert NUMBER not in request.content.decode()


def test_each_answer_is_its_own_submit_and_a_failed_one_can_be_redone(tmp_path: Path) -> None:
    rec = recorder(tmp_path)

    def submit(instance: int, outcome: str = "ok") -> None:
        rec.answer_instance = instance
        seq = rec.intent("type", why="the code", target="#otp", typed="{{answer.code}}")
        rec.effect(seq, outcome="ok")
        seq = rec.intent("click", why="send it", target="#send")
        rec.effect(seq, outcome=outcome)

    submit(1, outcome="error")  # the click failed: not done, so it may be done once more
    submit(1)
    submit(2)  # a fresh answer after a wrong one: its own submit
    rec.answer_instance = 2
    with pytest.raises(RecordingRefused, match="at most once"):
        rec.intent("http", why="send it again", target="https://a.example/otp", submits_answer="code")
    # The selector's spelling does not reset a declared counter.
    seq = rec.intent("click", why="confirm", target="button[name='ok']", irreversible=True)
    rec.effect(seq, outcome="ok")
    with pytest.raises(RecordingRefused, match="at most once"):
        rec.intent("click", why="confirm", target='button[name="OK"]', irreversible=True)


def test_escaped_values_identifiers_and_empty_text(tmp_path: Path) -> None:
    rec = Recorder(tmp_path, "demo", deny=['pa"ss\\wörd'], numbers=[])
    with pytest.raises(RecordingRefused):
        recording.check_clean(json.dumps({"x": 'pa"ss\\wörd'}), rec.deny, what="t")
    with pytest.raises(RecordingRefused, match="identifier"):
        rec.intent("click", why="search AWB 123456789", target="#go")
    with pytest.raises(RecordingRefused, match="identifier"):
        rec.intent("click", why="open the row", target="#row-98765432")
    seq = rec.intent("type", why="clear the field", target="#q", typed="")
    assert rec.actions[-1]["valueRef"] == "literal:empty"
    rec.effect(seq, outcome="ok")


def test_recordings_are_kept_beside_the_work_dir_never_in_it(tmp_path: Path) -> None:
    assert recording.recordings_dir(tmp_path / "work") == tmp_path / "work-recordings"


def test_a_page_the_sanitiser_refused_fails_g1(tmp_path: Path) -> None:
    # 12 §3.3-3.4: a page change with no observation (the page was refused) and a deny-list hit
    # never pass G1, though the action itself is recorded.
    rec = recorder(tmp_path)
    seq = rec.intent("open_page", why="the tracking page", expect=["track_form"], target="https://a.example/")
    rec.effect(seq, outcome="ok", html=f"<button>{SECRET}</button>", url="https://a.example/")
    assert rec.actions[-1]["observationBlocked"] is True
    full_procedure(rec)
    bundle = rec.close(outcome="success", usage={"steps": 1})
    assert not bundle["g1"]["passed"]
    criteria = {c["name"]: c["pass"] for c in bundle["g1"]["criteria"]}
    assert criteria["observation_at_every_page_change"] is False
    assert criteria["sanitiser_zero_hits"] is False


def test_the_login_is_submitted_at_most_once(tmp_path: Path) -> None:
    # 12 §3.2 guardrail 2: the click after typing the login is its submit, irreversible, once.
    rec = recorder(tmp_path)
    for _ in range(2):
        seq = rec.intent("type", why="the stored login", target="#pw", typed="{{login.password}}")
        rec.effect(seq, outcome="ok")
        if rec._counters:
            with pytest.raises(RecordingRefused, match="at most once"):
                rec.intent("click", why="sign in", target="#signin")
            return
        seq = rec.intent("click", why="sign in", target="#signin")
        assert rec.actions[-1]["irreversible"] is True
        rec.effect(seq, outcome="ok")
    raise AssertionError("the second sign-in was not refused")
