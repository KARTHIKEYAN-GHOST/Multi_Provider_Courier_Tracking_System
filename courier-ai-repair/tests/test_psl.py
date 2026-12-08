"""The public suffix parser (Phase 4). The vectors in courier-contracts are answered by the
Engine's ``psl.rs`` too (``courier-engine/tests/psl_vectors.rs``): both must agree on every
one, or the AI could reach a domain the Engine never approved."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from ai_repair import psl

VECTORS = json.loads(
    (Path(__file__).resolve().parents[2] / "courier-contracts" / "psl_vectors.json").read_text(
        encoding="utf-8"
    )
)


def test_there_are_enough_shared_vectors() -> None:
    assert len(VECTORS) >= 40


@pytest.mark.parametrize("vector", VECTORS, ids=[v["host"] for v in VECTORS])
def test_every_shared_vector_gets_the_same_answer_as_in_rust(vector: dict[str, object]) -> None:
    host = str(vector["host"])
    assert psl.registrable(host) == vector["registrable"]
    assert psl.public_suffix(host) == vector["public_suffix"]
    assert psl.acceptable_domain(host) == vector["acceptable"]


def test_a_host_is_under_its_domain_only_by_whole_labels() -> None:
    assert psl.under("live.skyking.co", "skyking.co")
    assert psl.under("skyking.co", "skyking.co")
    assert psl.under("LIVE.SKYKING.CO", "skyking.co")
    # Hostile look-alikes: a longer name that ends with the same letters, the courier's name on
    # someone else's domain, a trailing dot, an address and no domain at all.
    assert not psl.under("evilskyking.co", "skyking.co")
    assert not psl.under("skyking.co.evil.com", "skyking.co")
    assert not psl.under("skyking.co.", "skyking.co")
    assert not psl.under("127.0.0.1", "skyking.co")
    assert not psl.under("printer.skyking.co.local", "skyking.co")
    assert not psl.under("live.skyking.co", None)


def test_the_contracts_directory_can_be_named(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """In the image the files are not two directories up; COURIER_CONTRACTS_DIR names them."""
    (tmp_path / "public_suffix_list.dat").write_text("// test\ncom\n*.test\n", encoding="utf-8")
    (tmp_path / "hosting_denylist.txt").write_text("# none\nshared.com\n", encoding="utf-8")
    monkeypatch.setenv("COURIER_CONTRACTS_DIR", str(tmp_path))
    psl._rules.cache_clear()
    try:
        assert psl.registrable("a.b.test") == "a.b.test"
        assert not psl.acceptable_domain("x.shared.com")
    finally:
        monkeypatch.delenv("COURIER_CONTRACTS_DIR")
        psl._rules.cache_clear()
