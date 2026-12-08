"""The public suffix list snapshot and the hosting denylist (Phase 4). Both the Engine and the
AI service read these files; an old snapshot misses suffixes registered since (a new hosting
service's domain would be taken for one company's), so its age is warned about."""

from __future__ import annotations

import datetime as dt
import json
import re
import warnings
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
#: After this many days the snapshot should be replaced (a warning, never a failure: CI must not
#: break on a date).
MAX_AGE_DAYS = 180


def snapshot_date() -> dt.date:
    first = (ROOT / "public_suffix_list.dat").read_text(encoding="utf-8").splitlines()[0]
    found = re.fullmatch(r"// snapshot: (\d{4}-\d{2}-\d{2})", first)
    assert found, "the first line of public_suffix_list.dat names the snapshot's date"
    return dt.date.fromisoformat(found.group(1))


def warn_if_old(taken: dt.date, today: dt.date) -> None:
    if (today - taken).days > MAX_AGE_DAYS:
        warnings.warn(
            f"public_suffix_list.dat is from {taken}; replace it with a fresh copy of "
            "https://publicsuffix.org/list/public_suffix_list.dat (keep the snapshot line)",
            UserWarning,
            stacklevel=2,
        )


def test_the_snapshot_keeps_its_licence_header_and_both_sections() -> None:
    text = (ROOT / "public_suffix_list.dat").read_text(encoding="utf-8")
    assert "Mozilla Public" in text.splitlines()[1]
    assert "===BEGIN ICANN DOMAINS===" in text
    assert "===BEGIN PRIVATE DOMAINS===" in text


def test_an_old_snapshot_is_warned_about() -> None:
    taken = snapshot_date()
    with pytest.warns(UserWarning, match="public_suffix_list.dat is from"):
        warn_if_old(taken, taken + dt.timedelta(days=MAX_AGE_DAYS + 1))
    # Today's age: a warning when it is old, nothing otherwise.
    warn_if_old(taken, dt.date.today())


def test_the_denylist_holds_plain_suffixes() -> None:
    for name in ("hosting_denylist.txt", "paste_denylist.txt"):
        for line in (ROOT / name).read_text(encoding="utf-8").splitlines():
            entry = line.split("#")[0].strip()
            if entry:
                assert re.fullmatch(r"[a-z0-9-]+(\.[a-z0-9-]+)+", entry), entry


def test_the_vectors_are_well_formed() -> None:
    vectors = json.loads((ROOT / "psl_vectors.json").read_text(encoding="utf-8"))
    assert len(vectors) >= 40
    for vector in vectors:
        # "paste" (Phase 6) is given where the paste list is what a vector checks.
        assert set(vector) - {"paste"} == {"host", "registrable", "public_suffix", "acceptable"}
