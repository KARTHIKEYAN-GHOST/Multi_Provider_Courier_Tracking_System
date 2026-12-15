"""Any task end to end (DAF Phase 13): the demo desk is no courier. Real Engine, broker, worker."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from harness import Stack, User, redis_required, wait_until


@pytest.fixture(autouse=True)
def _worker(stack: Stack) -> Any:
    if stack.redis_url is None:
        if redis_required():
            pytest.fail("no Redis reachable, and E2E_REQUIRE_REDIS=1 forbids skipping")
        pytest.skip("no Redis reachable: start it with `make up-deps`")
    # Its token fetches a person's answer from the Engine.
    said = stack.admin("create-worker-token", "--adapter", "demo_desk", "--name", "e2e-desk")
    stack.start_worker(adapter="demo_desk", WORKER_TOKEN=said.split("worker_token: ")[1].split()[0])
    yield
    stack.stop_worker("demo_desk")


def start(user: User, request: str, **inputs: Any) -> dict[str, Any]:
    reply = user.http.post("/tasks/demo-desk/runs", json={"request": request, "inputs": inputs})
    assert reply.status_code == 201, reply.text
    return reply.json()


def reaches(user: User, run_id: str, state: str) -> dict[str, Any]:
    def probe() -> dict[str, Any] | None:
        run = user.http.get(f"/runs/{run_id}").json()
        return run if run["state"] == state else None

    return wait_until(probe, 20, f"run {run_id} to be {state}")


def test_a_task_gives_its_own_result(user: User) -> None:
    run = start(user, "summary", text="one three five")
    done = reaches(user, run["id"], "done")
    assert done["result"] == {"words": 3, "characters": 14, "longest_word": "three"}


def test_what_is_not_possible_is_said(user: User) -> None:
    run = start(user, "order", item="pen", quantity=101)
    said = reaches(user, run["id"], "not_possible")
    assert said["message"] == "This cannot be done: The desk sells at most 100 of one item."


def test_a_question_is_answered_wrong_then_right_and_the_order_is_placed_once(stack: Stack, user: User) -> None:
    run = start(user, "order", item="pen", quantity=2)
    seen: set[str] = set()
    for code in ("000000", "123456"):

        def fresh() -> dict[str, Any] | None:
            items = user.http.get(f"/runs/{run['id']}/questions").json()["items"]
            return next((i for i in items if i["id"] not in seen), None)

        question = wait_until(fresh, 20, "the desk's question")
        seen.add(question["id"])
        sent = user.http.post(f"/interventions/{question['id']}/response", json={"response": code})
        assert sent.status_code < 300, sent.text
    done = reaches(user, run["id"], "done")
    assert done["result"]["confirmation"].startswith("DD-")
    assert done["result"]["quantity"] == 2
    attempts = stack.query(
        "SELECT count(*) AS n FROM job_attempts a JOIN tracking_jobs j ON j.id = a.job_id "
        "JOIN tracking_requests r ON r.shipment_id = j.shipment_id WHERE r.id = %s",
        run["id"],
    )
    assert attempts[0]["n"] == 1


def test_a_file_goes_in_and_a_checked_report_comes_out_and_is_delivered(stack: Stack, user: User) -> None:
    """DAF Phase 15: the whole way of a file, and the folder, with proof of both."""
    orders = b"item,quantity,price\npen,2,1.50\ncup,1,4\n"
    kept = user.http.post("/files", params={"name": "orders.csv"}, content=orders)
    assert kept.status_code == 201, kept.text
    run = user.http.post(
        "/tasks/demo-desk/runs",
        json={
            "request": "report",
            "inputs": {"orders": kept.json()["id"], "week_ending": "2026-12-13"},
            "deliver": ["folder"],
        },
    )
    assert run.status_code == 201, run.text
    done = reaches(user, run.json()["id"], "done")
    assert done["result"] == {"lines": 2, "total": 7.0}
    report = user.http.get(f"/files/{done['files'][0]['id']}").content
    assert report == b"week_ending,item,quantity,total\n2026-12-13,cup,1,4.00\n2026-12-13,pen,2,3.00\n"
    delivered = Path(done["deliveries"][0]["receipt"]["path"])
    assert delivered.is_relative_to(stack.deliveries)
    assert (delivered / "orders-2026-12-13.csv").read_bytes() == report


def test_a_schedule_is_kept_paused_and_removed(user: User) -> None:
    made = user.http.post(
        "/schedules",
        json={"task": "demo-desk", "request": "summary", "inputs": {"text": "a b"},
              "cron": "0 8 * * 1", "timezone": "Asia/Kolkata"},
    )  # fmt: skip
    assert made.status_code == 201, made.text
    path = f"/schedules/{made.json()['id']}"
    assert user.http.post(f"{path}/pause").json()["next_run_at"] is None
    assert user.http.post(f"{path}/resume").json()["next_run_at"]
    assert user.http.delete(path).status_code == 204
    assert user.http.get(path).status_code == 404
