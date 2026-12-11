from __future__ import annotations

import copy
import pickle
import re

import pytest

from courier_adapter_sdk.value_fp import REDACTED, RunKey, denied


def test_the_same_value_matches_within_a_run_and_differs_across_runs() -> None:
    with RunKey() as first, RunKey() as second:
        a = first.fingerprint("consignmentRef", "ABC123")
        assert re.fullmatch(r"h:[0-9a-f]{8}", a)
        assert first.fingerprint("other", "ABC123") == a
        assert first.fingerprint("consignmentRef", "ABC124") != a
        assert second.fingerprint("consignmentRef", "ABC123") != a


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("password", "x"),
        ("userName", "x"),
        ("first_name", "x"),
        ("otp-code", "x"),
        ("captchaAnswer", "x"),
        ("X-Api-Key", "x"),
        ("email", "x"),
        ("ref", "1234 5678 9"),
        ("ref", "123-456-789"),
    ],
)
def test_denied_fields_are_redacted_never_fingerprinted(field: str, value: str) -> None:
    assert denied(field, value)
    with RunKey() as key:
        assert key.fingerprint(field, value) == REDACTED


def test_ordinary_fields_are_fingerprinted() -> None:
    for field, value in [("trackingStage", "12345678"), ("lang", "en"), ("view", "summary")]:
        assert not denied(field, value)


def test_the_key_is_never_shown_written_or_kept_after_the_run() -> None:
    key = RunKey()
    assert "hidden" in repr(key)
    with pytest.raises(TypeError):
        pickle.dumps(key)
    with pytest.raises(TypeError):
        copy.deepcopy(key)
    key.close()
    with pytest.raises(RuntimeError):
        key.fingerprint("ref", "ABC123")
    assert key.fingerprint("password", "x") == REDACTED
