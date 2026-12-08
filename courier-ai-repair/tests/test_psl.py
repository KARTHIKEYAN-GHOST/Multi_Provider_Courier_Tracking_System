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
    if "paste" in vector:
        assert psl.paste_or_file_host(host) == vector["paste"]


def test_paste_denylist_matches_the_rust_reading() -> None:
    """The shared vectors that name the paste list are answered alike in Rust
    (``courier-engine/tests/psl_vectors.rs``); a host and any host under it match, a longer name
    or the name on another domain does not, and anything that is no usable name fails closed."""
    pasted = [v for v in VECTORS if "paste" in v]
    assert sum(1 for v in pasted if v["paste"]) >= 5
    assert sum(1 for v in pasted if not v["paste"]) >= 5
    for vector in pasted:
        assert psl.paste_or_file_host(str(vector["host"])) == vector["paste"], vector["host"]
    assert psl.paste_or_file_host("A.PASTEBIN.COM")
    for hostile in ("", "127.0.0.1", "xn--pastebn-9ya.com", "pastebin.local", "under_score.pastebin.com"):
        assert psl.paste_or_file_host(hostile), hostile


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
    (tmp_path / "paste_denylist.txt").write_text("# none\npaste.test\n", encoding="utf-8")
    monkeypatch.setenv("COURIER_CONTRACTS_DIR", str(tmp_path))
    psl._rules.cache_clear()
    try:
        assert psl.registrable("a.b.test") == "a.b.test"
        assert not psl.acceptable_domain("x.shared.com")
    finally:
        monkeypatch.delenv("COURIER_CONTRACTS_DIR")
        psl._rules.cache_clear()
