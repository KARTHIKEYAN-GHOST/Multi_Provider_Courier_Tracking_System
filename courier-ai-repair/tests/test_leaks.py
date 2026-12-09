"""Only code goes to GitHub: the list of a task's real data, and the one choke point
(``Workspace.commit``) that refuses anything holding some of it."""

from __future__ import annotations

import base64
import json
import time
from pathlib import Path

import pytest

from ai_repair.agent.browser import PAGE_LINES
from ai_repair.leaks import Leaks
from ai_repair.workspace import COMMIT_SLOT, GitError, LeakRefused, Workspace

from .conftest import git

NUMBER = "AB12345678"


def leaks_with_number(number: str = NUMBER) -> Leaks:
    leaks = Leaks()
    leaks.add_numbers([number])
    return leaks


# ----------------------------------------------------------------------------- tracking numbers


@pytest.mark.parametrize(
    "written",
    [
        "AB12345678", "ab12345678", "see AB 1234-5678 here", "A.B/1234_5678", "12345678",
        "87654321BA", "8765 4321", base64.b64encode(b"x" + NUMBER.encode()).decode(),
        base64.b64encode(b"xy" + NUMBER.encode()).decode(), base64.b64encode(NUMBER.encode()).decode(),
        NUMBER.encode().hex(), NUMBER.encode().hex().upper(),
    ],
)  # fmt: skip
def test_a_trial_number_is_found_however_it_is_written(written: str) -> None:
    assert leaks_with_number().find(f"x = '{written}'") == "trial number 1"


@pytest.mark.parametrize(
    "written",
    ["IND%2067101%2FA%237", "IND+67101%2FA%237", "ind%2067101%2fa%237", "IND 67101/A#7",
     "IND&#32;67101&#47;A&#35;7", "IND 67101&#x2F;A&#x23;7"],
)  # fmt: skip
def test_a_number_with_a_space_slash_and_hash_is_found_encoded_escaped_and_without_its_symbols(
    written: str,
) -> None:
    leaks = leaks_with_number("IND 67101/A#7")
    assert leaks.find(f"url = '{written}'") == "trial number 1", written
    assert leaks_with_number("IND 67101/A#7").find("x = 'IND67101A7'") == "trial number 1"


def test_a_short_number_is_found_only_as_a_whole_word() -> None:
    leaks = leaks_with_number("A12")
    assert leaks.find("number A12 here") == "trial number 1"
    assert leaks.find("CA123 and xa12y") is None


def test_numbers_are_named_by_their_order_and_never_shown() -> None:
    leaks = Leaks()
    leaks.add_numbers(["DEMO-OK-4711", None, "", "  ", "DEMO-OK-4711", "LR99887766"])
    assert leaks.find("LR 9988 7766") == "trial number 2"
    assert "4711" not in (leaks.find("DEMO-OK-4711") or "")


def test_a_text_full_of_separators_and_digits_is_looked_through_quickly() -> None:
    """A hostile file: a million characters that almost spell a number, in every way."""
    leaks = leaks_with_number()
    leaks.add_numbers(["9876543210123"])
    leaks.add_values([("a-secret-value-of-some-length", False)])
    leaks.add_real_page(
        "page", "<td>" + "Booked 12 Apr 2026, 09:41 at the Chennai hub, gate 7 " * 3 + "</td>", "text/html"
    )
    leaks.add_result_strings(["Coimbatore hub"])
    text = ("1-2 3.4/5_6 " * 90_000)[:1_000_000]
    started = time.monotonic()
    assert leaks.find(text) is None
    assert time.monotonic() - started < 1.0


def test_the_summary_is_masked_of_every_known_number() -> None:
    leaks = leaks_with_number()
    assert leaks.mask("read AB 1234-5678 and 87654321ba") == "read TRACKING0001 and TRACKING0001"


# ----------------------------------------------------------------------------- logins and people


def test_a_piece_of_a_secret_is_found_but_not_a_piece_of_who_signs_in() -> None:
    leaks = Leaks()
    leaks.add_hosts({"courier-secure.example"})
    leaks.add_values([("sk_live_0123456789abcdefghij", False), ("ops@courier-secure.example", True)])
    assert leaks.find("KEY = '...456789abcdef...'") == "a piece of a login or answer value"
    assert leaks.find("ops%40courier-secure.example") == "a login or answer value"
    # The address's pieces are the courier's own host: that is no leak.
    assert leaks.find('BASE = "https://courier-secure.example/track"') is None


def test_a_piece_that_is_part_of_an_approved_host_is_no_leak() -> None:
    leaks = Leaks()
    leaks.add_values([("www.courier-secure.example-pw", False)])
    leaks.add_hosts({"www.courier-secure.example"})
    assert leaks.find("https://www.courier-secure.example/") is None
    assert leaks.find("www.courier-secure.example-pw") == "a login or answer value"


def test_a_captured_code_or_answer_is_found_and_a_short_one_only_as_a_word() -> None:
    leaks = Leaks()
    leaks.add_values([("735190", False), ("ab", False), ("hunter2-long-answer", False)])
    assert leaks.find('CODE = "735190"') == "a login or answer value"
    assert leaks.find("1735190") is None, "inside a longer number it is chance"
    assert leaks.find("tab = 1") is None, "a value of two characters is not looked for"
    assert leaks.find("HUNTER2-LONG-ANSWER") == "a login or answer value"


def test_a_named_person_is_found_with_any_spacing_and_a_phone_however_written() -> None:
    leaks = Leaks()
    leaks.add_personal(["Ramesh Kumar", "+91 98765 43210"])
    assert leaks.find("who = 'RAMESH   kumar'") == "a detail named in hide_personal"
    assert leaks.find("call 098765 43210") == "a detail named in hide_personal"
    assert leaks.find("Person Name, 9000000000") is None


# ----------------------------------------------------------------------------- kept pages and results


PAGE = (
    "<html><head><script>var tracking = 'Shipment booked 12 Apr 2026, 09:41 at Chennai hub gate 7';</script>"
    "</head><body><h1>Track your consignment with Demo Courier today, it is easy</h1>"
    "<td>Shipment booked 12 Apr 2026, 09:41 at Chennai hub gate 7 by the counter</td></body></html>"
)


def test_forty_characters_of_a_kept_pages_data_are_found() -> None:
    leaks = Leaks()
    leaks.add_real_page("delivered_page", PAGE, "text/html")
    copied = "<td>booked 12 APR 2026, 09:41 at   Chennai hub gate 7 by</td>"
    assert leaks.find(copied) == "text of kept page delivered_page"
    # A label without data, kept by an invented copy of the same structure, is no leak.
    assert leaks.find("<h1>Track your consignment with Demo Courier today, it is easy</h1>") is None
    # Nor are 39 characters of the data.
    assert leaks.find("booked 12 apr 2026, 09:41 at chennai hu") is None


def test_a_label_holding_only_the_number_placeholder_is_no_data() -> None:
    leaks = Leaks()
    leaks.add_real_page(
        "p", "<title>Tracking TRACKING0001 - Demo Courier, the friendly one</title>", "text/html"
    )
    assert leaks.find("Tracking TRACKING0001 - Demo Courier, the friendly one") is None


def test_a_json_answers_strings_are_its_nodes() -> None:
    leaks = Leaks()
    leaks.add_real_page(
        "p", '{"scans": [{"remark": "Arrived at Tirupur sorting centre, bay 14 of 20"}]}', "application/json"
    )
    assert leaks.find("remark: arrived at tirupur sorting centre, bay 14 of 20") == "text of kept page p"


def test_places_descriptions_and_unmapped_statuses_the_courier_returned_are_found() -> None:
    leaks = Leaks()
    leaks.add_result_strings(["Coimbatore", "With delivery agent", "IN", "  Hub  "])
    assert leaks.find("city = 'COIMBATORE'") == "a place or status the courier returned"
    assert leaks.find("note: with   delivery agent") == "a place or status the courier returned"
    assert leaks.find("country IN, hub") is None, "shorter than six characters"


TABLE = (
    "<html><body><table><tr><th>Date</th><th>Status</th><th>Place</th></tr>"
    "<tr><td>12-11-2026 10:41</td><td>Booked</td><td>Delhi</td></tr>"
    "<tr><td>13-11-2026 08:05</td><td>In transit</td><td>Pune</td></tr>"
    "<tr><td>Consignee</td><td>Ravi Kumar</td><td>641604</td></tr>"
    "<tr><td>Weight</td><td>1.2 kg</td><td>Phone 98765 43210</td></tr></table>"
    "<footer>Copyright © 2025 Demo Courier Limited. All rights reserved by us</footer></body></html>"
)


def test_a_table_of_short_cells_copied_with_only_its_number_changed_is_found() -> None:
    leaks = Leaks()
    leaks.add_real_page("result_page", TABLE, "text/html")
    assert leaks.find(TABLE.replace("TRACKING0001", "INV0042")) == "data of kept page result_page"
    # Three cells of data are enough; two are not (a date may be invented the same by chance).
    assert (
        leaks.find("<td>12-11-2026 10:41</td><td>641604</td><td>1.2 KG</td>")
        == "data of kept page result_page"
    )
    assert leaks.find("<td>12-11-2026 10:41</td><td>641604</td>") is None
    # The same structure with invented values, and the labels and the footer kept, is no leak.
    invented = (
        TABLE.replace("12-11-2026 10:41", "01-02-2030 09:00").replace("13-11-2026 08:05", "02-02-2030 10:00")
        .replace("641604", "600001").replace("1.2 kg", "3.4 kg").replace("98765 43210", "90000 00000")
    )  # fmt: skip
    assert leaks.find(invented) is None


def test_a_cell_holding_a_long_number_is_found_on_its_own() -> None:
    leaks = Leaks()
    leaks.add_real_page(
        "p", '{"consignee": {"phone": 9876543210, "ref": "REF-12345678"}}', "application/json"
    )
    assert leaks.find("phone = 9876543210") == "data of kept page p"
    assert leaks.find('ref: "ref-12345678"') == "data of kept page p"
    # JSON's keys are the structure an invented copy keeps.
    assert leaks.find('{"consignee": {"phone": 9000000000, "ref": "REF-00000001"}}') is None


def test_a_label_whose_only_number_is_a_year_or_a_small_count_is_no_data() -> None:
    leaks = Leaks()
    leaks.add_real_page(
        "p",
        "<p>Copyright © 2025 Demo Courier Limited. All rights reserved worldwide.</p>"
        "<p>Track up to 25 shipments at once with the Demo Courier tracker</p>",
        "text/html",
    )
    assert leaks.find("Copyright © 2025 Demo Courier Limited. All rights reserved worldwide.") is None
    assert leaks.find("Track up to 25 shipments at once with the Demo Courier tracker") is None


def test_an_answer_the_agent_was_shown_counts_but_not_its_addresses() -> None:
    leaks = Leaks()
    leaks.add_seen_page(
        '{"next": "https://api.courier.example/v2/track/page/2?size=50&cursor=8812345678",'
        ' "rows": [{"when": "12-11-2026 10:41", "pin": "641604", "kg": "1.25 kg"}]}',
        "application/json; charset=utf-8",
    )
    assert leaks.find('"12-11-2026 10:41", "641604", "1.25 kg"') == "data of answer 1 you were shown"
    assert (
        leaks.find('BASE = "https://api.courier.example/v2/track/page/2?size=50&cursor=8812345678"') is None
    )


@pytest.mark.parametrize(
    "written",
    [
        'NUMBER = "AB123" "45678"', 'NUMBER = "AB123" + "45678"', "NUMBER = '\\x41\\x4212345678'",
        "NUMBER = '\\u0041B12345678'", "<td>&#65;&#x42;12345678</td>",
    ],
)  # fmt: skip
def test_a_number_split_into_literals_or_written_with_escapes_is_found(written: str) -> None:
    assert leaks_with_number().find(written) == "trial number 1"


def test_a_value_or_place_that_the_key_or_a_host_names_is_no_leak() -> None:
    leaks = Leaks()
    leaks.add_hosts(["chennaiexpress", "api.chennaiexpress.example"])
    leaks.add_values([("chennaiexpress", True), ("CHENNAI", False), ("a-real-secret-1", False)])
    leaks.add_result_strings(["Chennai", "Coimbatore"])
    path = "courier-adapters/adapters/chennaiexpress/adapter.py"
    assert leaks.find(path) is None
    assert leaks.find("AI: new adapter for chennaiexpress") is None
    assert leaks.find("a-real-secret-1") == "a login or answer value"
    assert leaks.find("city = 'Coimbatore'") == "a place or status the courier returned"


def test_find_names_the_kind_never_the_value() -> None:
    leaks = leaks_with_number()
    leaks.add_values([("Tr0ub4dor-and-3", False)])
    leaks.add_personal(["Ramesh Kumar"])
    leaks.add_result_strings(["Coimbatore"])
    for text in (NUMBER, "Tr0ub4dor-and-3", "Ramesh Kumar", "Coimbatore"):
        kind = leaks.find(text) or ""
        assert kind
        assert text.lower() not in kind.lower()


# ----------------------------------------------------------------------------- the choke point


@pytest.fixture
def workspace(tmp_path: Path, remote: Path) -> Workspace:
    ws = Workspace(f"file://{remote}", "main", tmp_path / "work")
    ws.clone()
    ws.leaks.add_numbers([NUMBER])
    return ws


def staged(ws: Workspace) -> str:
    return git(ws.repo, "diff", "--cached", "--name-only")


@pytest.mark.parametrize(
    ("path", "content", "message", "title", "body", "branch", "where"),
    [
        ("x.txt", "number 8765-4321-BA\n", "m", "t", "b", "ai-repair/x", "x.txt line 1"),
        ("x.txt", "fine\n", f"about {NUMBER}", "t", "b", "ai-repair/x", "commit message"),
        ("x.txt", "fine\n", "m", f"fix {NUMBER}", "b", "ai-repair/x", "title"),
        ("x.txt", "fine\n", "m", "t", f"summary: AB-1234 5678 {COMMIT_SLOT}", "ai-repair/x", "text"),
        ("x.txt", "fine\n", "m", "t", "b", "ai-repair/ab12345678", "branch name"),
        ("fixtures/ab12345678.html", "fine\n", "m", "t", "b", "ai-repair/x", "a file name"),
    ],
)  # fmt: skip
def test_the_commit_refuses_real_data_anywhere_and_stages_nothing(
    workspace: Workspace,
    path: str,
    content: str,
    message: str,
    title: str,
    body: str,
    branch: str,
    where: str,
) -> None:
    ws = workspace
    before = git(ws.repo, "rev-parse", "HEAD")
    ws.write(path, content)
    try:
        with pytest.raises(LeakRefused, match=where) as refused:
            ws.commit([path], message, branch=branch, title=title, body=body)
        assert "trial number 1" in str(refused.value)
        assert NUMBER not in str(refused.value)
        assert "1234" not in str(refused.value)
        assert git(ws.repo, "rev-parse", "HEAD") == before
        assert staged(ws) == ""
        assert ws.cleared is None
        with pytest.raises(GitError, match="cleared"):
            ws.push(branch)
    finally:
        ws.remove()


def test_a_clean_commit_is_cleared_with_its_branch_title_and_body(workspace: Workspace) -> None:
    ws = workspace
    try:
        ws.write("x.txt", "TRACKING0001 is the invented number\n")
        sha = ws.commit(["x.txt"], "m", branch="ai-repair/x", title="t", body=f"commit `{COMMIT_SLOT}`")
        assert ws.cleared is not None
        assert ws.cleared.body == f"commit `{sha}`"
        assert ws.check_cleared().branch == "ai-repair/x"
        # Only that branch is pushed.
        with pytest.raises(GitError, match="only the branch the commit was cleared for"):
            ws.push("ai-repair/other")
        # Data learnt after the commit still stops the proposal.
        ws.leaks.add_numbers(["ai-repair"])
        with pytest.raises(LeakRefused, match="branch name"):
            ws.check_cleared()
    finally:
        ws.remove()


def test_a_file_reached_through_a_link_is_refused_at_the_commit(workspace: Workspace) -> None:
    ws = workspace
    try:
        (ws.repo / "linked.txt").symlink_to(ws.scratch)
        with pytest.raises(LeakRefused, match="symbolic link"):
            ws.commit(["linked.txt"], "m", branch="ai-repair/x", title="t", body="b")
        assert staged(ws) == ""
    finally:
        ws.remove()


def test_what_the_last_commit_already_holds_is_not_refused_only_what_is_added(workspace: Workspace) -> None:
    ws = workspace
    try:
        readme = next(path for path in ("courier-adapters/README.md", "courier-adapters/pyproject.toml")
                      if (ws.repo / path).is_file())  # fmt: skip
        text = (ws.repo / readme).read_text()
        line = next(line for line in text.splitlines() if len(line.strip()) > 10)
        ws.leaks.add_result_strings([line])
        ws.write(readme, text + "\nan added line\n")
        ws.commit([readme], "m", branch="ai-repair/x", title="t", body="b")
        ws.write(readme, text + f"\n{line} again\n")
        with pytest.raises(LeakRefused, match=r"line \d+ holds a place or status"):
            ws.commit([readme], "m", branch="ai-repair/y", title="t", body="b")
    finally:
        ws.remove()


def test_a_value_hidden_in_another_encoding_is_found(workspace: Workspace) -> None:
    ws = workspace
    ws.leaks.add_personal(["Jürgen Müller"])
    try:
        (ws.repo / "x.bin").write_bytes("signed: Jürgen Müller".encode("latin-1"))
        with pytest.raises(LeakRefused, match=r"x\.bin line 1 holds a detail named in hide_personal"):
            ws.commit(["x.bin"], "m", branch="ai-repair/x", title="t", body="b")
    finally:
        ws.remove()


def test_the_scratch_folder_is_beside_the_clone_and_never_part_of_the_work(workspace: Workspace) -> None:
    ws = workspace
    try:
        assert not ws.scratch.is_relative_to(ws.repo)
        assert ws.scratch.stat().st_mode & 0o777 == 0o700
        (ws.scratch / "pages").mkdir()
        (ws.scratch / "pages" / "sample.html").write_text(f"<p>{NUMBER}</p>")
        assert ws.changed() == []
    finally:
        ws.remove()
    assert not ws.scratch.exists()


# ----------------------------------------------------------------------------- third review


ASPNET_FIELD = "ctl00$ContentPlaceHolder1$ucTrack$txtConsignmentNo"
ASPNET_BUTTON = "#ctl00_ContentPlaceHolder1_ucTrack_btnTrackShipment"
REAL_RUN = "booked at tirupur hub 4 on 12-11-2026 10:41 by counter 3"


def test_what_the_base_branchs_adapters_hold_is_public_already() -> None:
    # An adapter of the base branch that posts an ASP.NET field: a repair that moves or
    # reformats it, or an adapter written anew with the same names, adds nothing.
    leaks = leaks_with_number()
    leaks.add_public(
        [f'FORM = {{"{ASPNET_FIELD}": number}}\nBUTTON = "{ASPNET_BUTTON}"\nCITY = "Coimbatore"\n']
    )
    leaks.add_seen_page(
        f'input type="text" name="{ASPNET_FIELD}" id="ctl00_ContentPlaceHolder1_ucTrack_txtConsignmentNo"\n'
        f'button name="ctl00$ContentPlaceHolder1$ucTrack$btnTrackShipment" id="{ASPNET_BUTTON[1:]}"\n'
        f"{REAL_RUN}\n",
        "text/plain",
    )
    leaks.add_result_strings(["Coimbatore", "Salem bypass road"])
    leaks.add_values([("a-real-secret-1", False)])
    moved = (
        f'data = {{\n    "{ASPNET_FIELD}":\n        number,\n}}\n'
        f'page.click("{ASPNET_BUTTON}")\ncity = "Coimbatore"\n'
    )
    assert leaks.find(moved) is None
    # What is not public already still is refused.
    assert leaks.find(f"# {REAL_RUN}") == "text of answer 1 you were shown"
    assert leaks.find(f"{moved}\n{NUMBER}") == "trial number 1"
    assert leaks.find("place = 'Salem bypass road'") == "a place or status the courier returned"
    assert leaks.find("KEY = 'a-real-secret-1'") == "a login or answer value"


def test_the_clone_makes_the_base_branchs_adapters_public(workspace: Workspace) -> None:
    ws = workspace
    try:
        lines = [
            line.strip()
            for file in sorted((ws.repo / "courier-adapters" / "adapters").rglob("*.py"))
            for line in file.read_text().splitlines()
        ]
        # A line of an adapter that would count as a run of an answer's data.
        line = next(line for line in lines if len(line) >= 45 and leaks_seen(line).find(line))
        ws.leaks.add_seen_page(f"{line}\n{REAL_RUN}\n", "text/plain")
        ws.write("courier-adapters/adapters/acme/adapter.py", f"{line}\n")
        ws.commit(
            ["courier-adapters/adapters/acme/adapter.py"], "m", branch="ai-repair/x", title="t", body="b"
        )
        ws.write("courier-adapters/adapters/acme/other.py", f"# {REAL_RUN}\n")
        with pytest.raises(LeakRefused, match="line 1 holds text of answer 1 you were shown"):
            ws.commit(
                ["courier-adapters/adapters/acme/other.py"], "m", branch="ai-repair/y", title="t", body="b"
            )
    finally:
        ws.remove()


def leaks_seen(text: str) -> Leaks:
    leaks = Leaks()
    leaks.add_seen_page(text, "text/plain")
    return leaks


STATUS_ANSWER = """{"shipment": {"events": [
  {"code": "STS_101", "status": "DLV-001", "when": "12-11-2026 10:41", "hub": "Tirupur Hub 4",
   "phone": "9876543210"},
  {"code": "STS_102", "status": "DLV-002", "when": "13-11-2026 08:05", "hub": "Tirupur Hub 4",
   "phone": "9876543210"},
  {"code": "STS_103", "status": "DLV-003", "when": "14-11-2026 09:00", "hub": "Salem Hub 2"}
]}}"""


def test_status_codes_and_values_every_record_repeats_are_no_data() -> None:
    leaks = Leaks()
    leaks.add_real_page("events", STATUS_ANSWER, "application/json")
    table = (
        'STATUSES = {"STS_101": BOOKED, "STS_102": IN_TRANSIT, "STS_103": DELIVERED,\n'
        '            "DLV-001": BOOKED, "DLV-002": IN_TRANSIT, "DLV-003": DELIVERED}\n'
        'HUB = "Tirupur Hub 4"\n'
    )
    assert leaks.find(table) is None
    invented = (
        STATUS_ANSWER.replace("12-11-2026 10:41", "01-02-2030 09:00")
        .replace("13-11-2026 08:05", "02-02-2030 10:00")
        .replace("14-11-2026 09:00", "03-02-2030 11:00").replace("9876543210", "9000000000")
        .replace("Salem Hub 2", "Erode Hub 7")
    )  # fmt: skip
    assert leaks.find(invented) is None
    # The records' own data still is: three dates, or a phone however often it is repeated.
    assert (
        leaks.find('"12-11-2026 10:41" "13-11-2026 08:05" "14-11-2026 09:00"') == "data of kept page events"
    )
    assert leaks.find("phone = '9876543210'") == "data of kept page events"


def test_a_large_answer_is_looked_through_with_bounded_memory_and_time() -> None:
    import tracemalloc

    from ai_repair import leaks as module

    # A JSON API that puts a whole page of HTML in one value: 200,000 characters of data.
    text = " ".join(f"scan {i} at hub {i * 7919 % 100_003} on 1{i % 9}-11-2026" for i in range(8000))[
        :200_000
    ]
    tracemalloc.start()
    try:
        leaks = Leaks()
        leaks.add_seen_page(json.dumps({"html": text}), "application/json")
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    assert peak < 8_000_000, peak
    # Pieces taken every few characters, not a run starting at each of them.
    assert len(leaks._grams) <= len(text) // module._STEP + 1
    invented = " ".join(f"scan {i} at hub {i * 13 % 997} on 2{i % 7}-01-2031" for i in range(3000))[:60_000]
    started = time.monotonic()
    assert leaks.find(invented) is None
    assert leaks.find(f"x = '{text[90_000:90_040]}'") == "text of answer 1 you were shown"
    assert time.monotonic() - started < 2
    # Another answer adds its own pieces; the first answer's are not built again.
    before = dict(leaks._grams)
    leaks.add_seen_page("<p>booked at Salem hub 2 on 12-11-2026 at 10:41 by desk 9 of 12</p>", "text/html")
    assert all(leaks._grams[key] & bits == bits for key, bits in before.items())
    assert (
        leaks.find("booked at salem hub 2 on 12-11-2026 at 10:41 by desk")
        == "text of answer 2 you were shown"
    )


# ----------------------------------------------------------------------------- fourth review

CONSIGNEE = {"phone": "98765 43210", "address": "12 MG Road, Bengaluru 560001", "alt_phone": "080 2345 6789"}


@pytest.mark.parametrize("records", [1, 2, 3])
def test_a_consignee_block_every_piece_repeats_is_still_data(records: int) -> None:
    # A multi-piece answer repeats the consignee's details in every piece: each is still data.
    pieces = [{"piece": f"{i + 1} of {records}", "status": "STS_101", **CONSIGNEE} for i in range(records)]
    leaks = Leaks()
    leaks.add_seen_page(json.dumps({"pieces": pieces}), "application/json")
    fixture = json.dumps({"pieces": [{"status": "STS_101", **CONSIGNEE}]})
    assert leaks.find(fixture) == "data of answer 1 you were shown"
    # The status code every piece repeats is not.
    assert leaks.find('STATUSES = {"STS_101": DELIVERED}') is None


def test_one_record_repeating_a_phone_in_two_fields_is_still_data() -> None:
    leaks = Leaks()
    record = {"sender_phone": "98765 43210", "pickup_phone": "98765 43210", **CONSIGNEE}
    leaks.add_real_page("booked", json.dumps(record), "application/json")
    assert leaks.find(json.dumps(CONSIGNEE)) == "data of kept page booked"


READONLY_PAGE = """<html><body><form>
<input type="text" readonly name="txtConsigneeName" value="Ravi Kumar 98765 43210">
<input type="text" readonly name="txtDeliveredOn" value="05/12/2026 14:30">
<textarea name="txtAddress">12 MG Road, Bengaluru 560001</textarea>
<select name="ddlPiece"><option value="P-1">Piece 1 of 3 - 4.5 kg</option></select>
<input type="hidden" name="hdnCompany" value="20190001 77001234 55554444">
<input type="password" name="pw" value="s3cret-99887766">
</form></body></html>"""


def test_the_values_of_a_pages_fields_are_its_data_but_not_hidden_ones() -> None:
    leaks = Leaks()
    leaks.add_real_page("result", READONLY_PAGE, "text/html")
    assert leaks.find('NAME = "Ravi Kumar 98765 43210"') == "data of kept page result"
    copied = (
        'when = "05/12/2026 14:30"; address = "12 MG Road, Bengaluru 560001"; piece = "Piece 1 of 3 - 4.5 kg"'
    )
    assert leaks.find(copied) == "data of kept page result"
    # A hidden field's value is form machinery, the adapter may post it; its name is no data.
    assert leaks.find('FORM = {"hdnCompany": "20190001 77001234 55554444", "txtConsigneeName": name}') is None


class CountingText(str):
    scans = 0

    def __contains__(self, piece: object) -> bool:
        CountingText.scans += 1
        return super().__contains__(piece)  # type: ignore[operator]


def test_the_base_branch_is_scanned_only_for_runs_its_pieces_hold() -> None:
    leaks = Leaks()
    shared = [
        f"line {i}: booked at hub {i * 7919 % 100_003} on 1{i % 9}-11-2026 by desk {i}" for i in range(400)
    ]
    leaks.add_public(["\n".join(shared)])
    leaks.add_seen_page("\n".join([*shared, REAL_RUN]), "text/plain")
    leaks._public = CountingText(leaks._public)
    CountingText.scans = 0
    # An existing fixture holding the same runs, and one new run of the answer.
    assert leaks.find("\n".join(shared)) is None
    scans = CountingText.scans
    assert scans > 0
    # Each run the base branch holds is scanned once; a run of its pieces it lacks never is.
    assert leaks.find("\n".join([*shared, REAL_RUN])) == "text of answer 1 you were shown"
    assert leaks.find(f"# {REAL_RUN} and more") == "text of answer 1 you were shown"
    assert CountingText.scans == scans


# ----------------------------------------------------------------------------- final check

MACHINERY_PAGE = """<html><body><form>
<select name="ddlCompany"><option value="77001234">Acme Logistics</option>
<option value="88002345">Beta Cargo</option><option value="99003456">Gamma Freight</option></select>
<input type="checkbox" name="chkAll" value="40012345"><input type="radio" name="rdoBy" value="50012345">
<input type="submit" name="btnTrack" value="60012345"><input type="image" name="imgGo" value="70012345">
<input type="reset" name="btnClear" value="80012345"><input type="button" name="btnHelp" value="90012345">
</form><p>Delivered to Ravi Kumar, phone 98765 43210</p></body></html>"""


@pytest.mark.parametrize("kept", [True, False])
def test_option_box_and_button_values_are_form_machinery(kept: bool) -> None:
    leaks = Leaks()
    if kept:
        leaks.add_real_page("p", MACHINERY_PAGE, "text/html")
    else:
        leaks.add_seen_page(MACHINERY_PAGE, "text/html")
    adapter = (
        'data = {"ddlCompany": "77001234", "chkAll": "40012345", "rdoBy": "50012345",'
        ' "btnTrack": "60012345", "imgGo": "70012345", "btnClear": "80012345", "btnHelp": "90012345"}\n'
        'OTHERS = ["88002345", "99003456"]\n'
    )
    assert leaks.find(adapter) is None
    # The page's text is still its data.
    assert leaks.find('NOTE = "Delivered to Ravi Kumar, phone 98765 43210"') is not None


RESULT_JSON = '{"consignee":"Ravi Kumar","address":"MG Road, Bengaluru North","pin":"560001"}'
LETTERS_JSON = '{"sender":"Meena Iyer","from":"Anna Nagar, Chennai West","to":"Salem"}'


def viewstate() -> str:
    """A __VIEWSTATE as ASP.NET writes it: control state, with a label's text in it."""
    label = b"Consignee Ravi Kumar, 12 MG Road, Bengaluru"
    state = (
        b"\xff\x01\x0f\x0f\x05\n-123456789\x0fd\x16\x02\x02\x03\x0fd\x16\x02\x02\x01\x0f\x0f\x16\x02\x1e\x04Text\x05"
        + bytes([len(label)]) + label + b"dd"
    )  # fmt: skip
    return base64.b64encode(state).decode()


def hidden_page(*values: tuple[str, str]) -> str:
    import html

    fields = "".join(
        f'<input type="hidden" name="{name}" value="{html.escape(value)}">' for name, value in values
    )
    return f"<html><body><form>{fields}<p>Consignment status</p></form></body></html>"


@pytest.mark.parametrize("kept", [True, False])
def test_a_long_hidden_value_is_data_and_a_short_one_machinery(kept: bool) -> None:
    page = hidden_page(
        ("hdnResult", RESULT_JSON), ("hdnLetters", LETTERS_JSON), ("__VIEWSTATE", viewstate()),
        ("__VIEWSTATEGENERATOR", "CA0B0334"), ("hdnCompany", "20190001"),
    )  # fmt: skip
    leaks = Leaks()
    if kept:
        leaks.add_real_page("p", page, "text/html")
    else:
        leaks.add_seen_page(page, "text/html")
    for copied in (
        f"RESULT = '{RESULT_JSON}'",
        f"RESULT = '{LETTERS_JSON}'",  # no digits, still data
        f'FORM = {{"__VIEWSTATE": "{viewstate()}"}}',
        'NAME = "Consignee Ravi Kumar, 12 MG Road, Bengaluru"',  # the text it holds
    ):
        assert leaks.find(copied) is not None, copied
    adapter = (
        'FORM = {"__VIEWSTATE": state, "__VIEWSTATEGENERATOR": "CA0B0334", "hdnCompany": "20190001",\n'
        '        "ctl00$ContentPlaceHolder1$ucTrack$txtConsignmentNo": number, "hdnResult": ""}\n'
    )
    assert leaks.find(adapter) is None


def test_a_browsers_hidden_values_and_table_cells_are_data() -> None:
    leaks = Leaks()
    # A browser's page data: a node per line, though its text holds a "<".
    data = "<< Back\nAWB\nConsignee\nPhone\n1234567890\nRavi Kumar\n98765 43210\nSTS_101\nBooked"
    leaks.add_seen_page(data, PAGE_LINES, ["20190001", RESULT_JSON, viewstate()])
    assert leaks.find('{"phone": "98765 43210"}') == "data of answer 1 you were shown"
    assert leaks.find('{"awb": "1234567890"}') == "data of answer 1 you were shown"
    assert leaks.find(f"RESULT = '{RESULT_JSON}'") == "text of answer 1 you were shown"
    assert leaks.find(f"STATE = '{viewstate()}'") == "text of answer 1 you were shown"
    assert leaks.find('STATUSES = {"STS_101": BOOKED}\nFORM = {"hdnCompany": "20190001"}') is None


# ----------------------------------------------------------------------------- long numbers alone


@pytest.mark.parametrize(
    ("shown", "copied"),
    [
        ("AWB No: 1234567890", 'AWB = "1234567890"'),
        ("Mobile No: 98765 43210", 'PHONE = "9876543210"'),
        ("Delivered to Ravi Kumar, Ph 9876543210", 'PHONE = "98765 43210"'),
        ("Phone: +91 (98765) 43210", 'PHONE = "98765-43210"'),
    ],
)
@pytest.mark.parametrize("kind", ["html", "json", "lines"])
def test_a_long_number_in_a_label_and_value_cell_is_found_alone(shown: str, copied: str, kind: str) -> None:
    leaks = Leaks()
    if kind == "html":
        leaks.add_real_page("p", f"<table><tr><td>{shown}</td><td>Booked</td></tr></table>", "text/html")
    elif kind == "json":
        leaks.add_seen_page(
            json.dumps({"events": [{"remark": shown, "status": "STS_101"}]}), "application/json"
        )
    else:
        leaks.add_seen_page(f"<< Back\n{shown}\nSTS_101\nBooked", PAGE_LINES)
    assert leaks.find(copied) is not None
    # Its short numbers, a date, a year and its status code are no data alone.
    adapter = (
        'STATUSES = {"STS_101": BOOKED, "DLV-001": DELIVERED, "RTO-002": RETURNED}\n'
        'WHEN = "05/12/2026"; YEAR = 2026; PAGE = 25; PIN = 641604\n'
    )
    assert leaks.find(adapter) is None


def test_a_shown_number_is_found_however_either_side_spaces_it() -> None:
    leaks = Leaks()
    leaks.add_seen_page("<< Back\n98765 43210\nRavi Kumar", PAGE_LINES)
    for copied in ("9876543210", "98765-43210", "+91 98765.43210", "x = 98765 + 43210"):
        assert leaks.find(copied) == "data of answer 1 you were shown", copied
    # A shorter piece of it is no find.
    assert leaks.find("98765") is None


def test_a_long_number_in_an_address_or_a_date_is_no_data() -> None:
    leaks = Leaks()
    leaks.add_seen_page(
        json.dumps({"next": "/v1/track/77001234", "when": "05-12-2026 10:41", "status": "booked"}),
        "application/json",
    )
    assert leaks.find('TENANT = "77001234"\nWHEN = "%d-%m-%Y"  # 05122026') is None


HIDDEN_JSON = json.dumps(
    {
        "consignee": "Ravi Kumar",
        "phone": "9876543210",
        "when": "12-11-2026 10:41",
        "pin": "560001",
        "kg": "1.25 kg",
    }
)


@pytest.mark.parametrize("kept", [True, False, None])
def test_a_long_hidden_json_values_are_cells(kept: bool | None) -> None:
    leaks = Leaks()
    page = hidden_page(
        ("hdnResult", HIDDEN_JSON), ("hdnCompany", "20190001"), ("__VIEWSTATEGENERATOR", "CA0B0334")
    )
    if kept:
        leaks.add_real_page("p", page, "text/html")
    elif kept is False:
        leaks.add_seen_page(page, "text/html")
    else:  # the browser's page data, with its hidden fields' values
        leaks.add_seen_page("Consignment status", PAGE_LINES, ["20190001", HIDDEN_JSON, "CA0B0334"])
    # One phone of it alone, written either way.
    assert leaks.find('PHONE = "9876543210"') is not None
    assert leaks.find('PHONE = "98765 43210"') is not None
    # Laid out anew, without the phone: its cells, three of them.
    pretty = json.dumps({**json.loads(HIDDEN_JSON), "phone": "9000000000"}, indent=4)
    assert leaks.find(pretty) is not None
    # A short hidden id, and ASP.NET's field names, are machinery the adapter posts.
    adapter = (
        'FORM = {"hdnCompany": "20190001", "__VIEWSTATEGENERATOR": "CA0B0334", "hdnResult": "",\n'
        '        "ctl00$ContentPlaceHolder1$ucTrack$txtConsignmentNo": number}\n'
        'PARAMS = {"api-version": "2023-10-01", "companyId": 20190001}\n'
    )
    assert leaks.find(adapter) is None
