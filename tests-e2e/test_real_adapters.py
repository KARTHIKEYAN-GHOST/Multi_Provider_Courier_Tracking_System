"""Phase 6 end to end: the scraping adapter (demo site), provider rate limiting and the
dummy-provider switch. (The login path through a worker is covered by the Engine's and the
SDK's tests: no shipped adapter uses a login any more.)"""

from __future__ import annotations

from itertools import pairwise

from harness import Stack, User, number, wait_until

# ----------------------------------------------------------------------------- scraping adapter


def test_a_page_of_the_demo_courier_website_is_scraped_and_normalized(stack: Stack, user: User) -> None:
    request_id = user.submit(number("OK", "DEMO"), "demosite")
    view = user.wait_for(request_id)
    job = view["latest_job"]
    assert (job["status"], job["outcome"], job["attempt"]) == ("COMPLETED", "SUCCESS", 1)
    assert view["shipment_status"] == "DELIVERED"
    assert [(e["raw_status"], e["normalized_status"]) for e in user.events(request_id)] == [
        ("Booked", "CREATED"),
        ("Picked up", "PICKED_UP"),
        ("In transit", "IN_TRANSIT"),
        ("Out for delivery", "OUT_FOR_DELIVERY"),
        ("Delivered", "DELIVERED"),
    ]
    (raw,) = stack.query("SELECT content_type, body FROM raw_tracking_responses WHERE job_id = %s", job["id"])
    assert raw["content_type"] == "text/html"
    assert '<table id="history">' in raw["body"], "the page is kept exactly as received"


def test_scraping_outcomes_are_classified(stack: Stack, user: User) -> None:
    with stack.provider("demosite", retry_base_ms=200, max_attempts=2):
        requests = {
            kind: user.submit(number(kind, "DEMO"), "demosite")
            for kind in ("TRANSIT", "NOTFOUND", "SCRAMBLED", "BADDATE", "BLOCKED", "BUSY", "LIMIT")
        }
        jobs = {kind: user.wait_for(request_id, timeout_s=30) for kind, request_id in requests.items()}

    def summary(kind: str) -> tuple[str, str | None, int]:
        job = jobs[kind]["latest_job"]
        return job["status"], job["last_error_class"] or job["outcome"], job["attempt"]

    assert summary("TRANSIT") == ("COMPLETED", "SUCCESS", 1)
    assert jobs["TRANSIT"]["shipment_status"] == "IN_TRANSIT"
    assert summary("NOTFOUND") == ("COMPLETED", "NOT_FOUND", 1)
    # (Not the redesigned page DEMO-NEWLAYOUT: whether it is readable depends on whether an AI
    # repair has taught the adapter its layout. And two unreadable answers here, not three: a
    # third shipment would open a repair and pause the courier for the tests that follow.)
    # A page no adapter version knows, or an unreadable value, will not fix itself: no retry.
    assert summary("SCRAMBLED") == ("FAILED", "SCHEMA_DRIFT", 1)
    assert summary("BADDATE") == ("FAILED", "PARSE_ERROR", 1)
    assert summary("BLOCKED") == ("FAILED", "BLOCKED", 1)
    # An overloaded or rate-limiting site may recover: retried up to the limit.
    assert summary("BUSY") == ("FAILED", "HTTP_5XX", 2)
    assert summary("LIMIT") == ("FAILED", "RATE_LIMITED", 2)


def test_the_site_asks_for_a_pause_and_the_engine_waits_that_long(stack: Stack, user: User) -> None:
    with stack.provider("demosite", retry_base_ms=100, max_attempts=2):
        job = user.wait_for(user.submit(number("LIMIT", "DEMO"), "demosite"), timeout_s=30)["latest_job"]
    first, second = stack.query(
        "SELECT dispatched_at, closed_at FROM job_attempts WHERE job_id = %s ORDER BY attempt", job["id"]
    )
    waited = (second["dispatched_at"] - first["closed_at"]).total_seconds()
    assert waited >= 1.9, "Retry-After: 2 from the site outweighs the 100 ms back-off"


def test_a_site_that_is_down_is_a_retryable_network_error(stack: Stack, user: User) -> None:
    with stack.provider("demosite", retry_base_ms=200, max_attempts=2):
        stack.site.stop()
        try:
            job = user.wait_for(user.submit(number("OK", "DEMO"), "demosite"), timeout_s=30)["latest_job"]
        finally:
            stack.start_site()
    assert (job["status"], job["last_error_class"], job["attempt"]) == ("FAILED", "NETWORK_CONNECT", 2)


def test_a_website_is_looked_up_without_a_recorded_permission(stack: Stack, user: User) -> None:
    """Phase 13: nobody records a website owner's permission; the old flag has no effect."""
    stack.execute("UPDATE providers SET scraping_authorized = false WHERE code = 'demosite'")
    try:
        assert user.track(number("OK", "DEMO"), "demosite").status_code == 201
    finally:
        stack.execute("UPDATE providers SET scraping_authorized = true WHERE code = 'demosite'")


# ----------------------------------------------------------------------------- rate limiting


def test_calls_to_a_rate_limited_provider_are_spaced_out(stack: Stack, user: User) -> None:
    with stack.provider("dummy", min_dispatch_interval_ms=700, queue_wait_max_ms=20_000):
        requests = [user.submit(number("OK")) for _ in range(4)]
        jobs = []
        for request_id in requests:
            job = user.wait_for(request_id, timeout_s=20)["latest_job"]
            assert (job["status"], job["attempt"], job["last_error_class"]) == ("COMPLETED", 1, None)
            jobs.append(job["id"])
    # When the worker started each lookup (it calls the courier right then).
    rows = stack.query(
        "SELECT started_at FROM adapter_execution_logs WHERE job_id = ANY(%s::uuid[]) ORDER BY started_at", jobs
    )
    times = [row["started_at"].timestamp() for row in rows]
    gaps = [later - earlier for earlier, later in pairwise(times)]
    assert len(times) == 4
    assert all(gap >= 0.6 for gap in gaps), gaps  # 700 ms slots, minus scheduling tolerance


# ----------------------------------------------------------------------------- dummy-provider switch


def test_with_the_switch_off_the_test_providers_are_not_offered(stack: Stack, user: User) -> None:
    def offered() -> list[str]:
        return sorted(p["code"] for p in user.http.get("/providers").json()["items"])

    # Real couriers stay listed whatever the switch says. (The list grows with new adapters.)
    real = [row["code"] for row in stack.query("SELECT code FROM providers WHERE NOT is_test AND kind = 'courier' ORDER BY code")]
    # The test couriers: dummy, demosite and the demo couriers the AI built (migration 0051).
    test = [row["code"] for row in stack.query("SELECT code FROM providers WHERE is_test AND kind = 'courier' ORDER BY code")]
    assert {"democargo", "demosecure", "demosite", "dummy"} <= set(test)

    assert offered() == sorted([*real, *test])
    stack.engine.stop()
    stack.engine.start(ENABLE_DUMMY_PROVIDER="false")
    wait_until(stack._ready, 30, "the Engine to become ready")
    try:
        assert offered() == real
        assert user.track(number("OK")).status_code == 404
        # A test task neither (DAF Phase 13).
        assert [t["task"] for t in user.http.get("/tasks").json()["items"]] == ["courier_tracking"]
    finally:
        stack.engine.stop()
        stack.engine.start(ENABLE_DUMMY_PROVIDER="true")
        wait_until(stack._ready, 30, "the Engine to become ready")
    assert offered() == sorted([*real, *test])
    assert user.wait_for(user.submit(number("OK")))["latest_job"]["status"] == "COMPLETED"
