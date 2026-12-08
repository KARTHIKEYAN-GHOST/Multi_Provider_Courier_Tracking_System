"""The registrable domain of a host, from the public suffix list (Phase 4).

A courier's approved site opens its whole registrable domain to the AI's requests that carry
no secret (``live.skyking.co`` approved: ``skyking.co`` and every host under it). That domain
must be the one a company registered, never a public suffix (``co.in``, ``vercel.app``) that
strangers register under, so it is read from the public suffix list, not guessed.

The Engine has the same code in ``courier-engine/src/services/psl.rs``; both read the same
two files in ``courier-contracts`` and must answer every vector of ``psl_vectors.json``
identically. Only ASCII rules are used: a host with a punycode label (``xn--``) has no
registrable domain here at all, because look-alike names are written that way.
"""

from __future__ import annotations

import functools
import ipaddress
import os
import re
from dataclasses import dataclass
from pathlib import Path

_LABEL = re.compile(r"[a-z0-9-]{1,63}")
#: Names that never leave this machine or its network, as the Engine's ``public_host`` has them.
_INTERNAL_SUFFIXES = (".local", ".internal", ".localhost", ".lan", ".home", ".corp", ".intranet")
#: Services whose names resolve to the address written in them, or to this machine for any
#: name (the Engine's ``names_an_address``).
_RESOLVE_ANYTHING = (
    "nip.io", "sslip.io", "xip.io", "traefik.me", "localtest.me", "lvh.me", "vcap.me", "localho.st",
    "nip.direct",
)  # fmt: skip


def _contracts_dir() -> Path:
    configured = os.environ.get("COURIER_CONTRACTS_DIR")
    return Path(configured) if configured else Path(__file__).resolve().parents[2] / "courier-contracts"


@dataclass(frozen=True)
class _Rules:
    normal: frozenset[str]
    #: ``*.kawasaki.jp`` is kept as ``kawasaki.jp``: any one label under it is a suffix.
    wildcard: frozenset[str]
    #: ``!city.kawasaki.jp`` is kept as ``city.kawasaki.jp``: not a suffix after all.
    exception: frozenset[str]
    denylist: tuple[str, ...]
    #: Paste sites and file-sharing hosts (Phase 6): never a courier's page.
    paste: tuple[str, ...] = ()


def _suffixes(path: Path) -> tuple[str, ...]:
    entries = []
    for line in path.read_text(encoding="utf-8").splitlines():
        entry = line.split("#")[0].strip().lower()
        if entry:
            entries.append(entry)
    return tuple(entries)


@functools.cache
def _rules() -> _Rules:
    directory = _contracts_dir()
    normal: set[str] = set()
    wildcard: set[str] = set()
    exception: set[str] = set()
    for line in (directory / "public_suffix_list.dat").read_text(encoding="utf-8").splitlines():
        rule = line.strip().split(" ")[0] if line.strip() else ""
        # Unicode rules are skipped: a host is ASCII here, and punycode hosts get no answer.
        if not rule or rule.startswith("//") or not rule.isascii():
            continue
        rule = rule.lower()
        if rule.startswith("!"):
            exception.add(rule[1:])
        elif rule.startswith("*."):
            wildcard.add(rule[2:])
        else:
            normal.add(rule)
    return _Rules(
        frozenset(normal),
        frozenset(wildcard),
        frozenset(exception),
        _suffixes(directory / "hosting_denylist.txt"),
        # A missing list is an error, never an empty one: the check must not open silently.
        _suffixes(directory / "paste_denylist.txt"),
    )


def _is_ip(host: str) -> bool:
    try:
        ipaddress.ip_address(host.strip("[]"))
    except ValueError:
        return False
    return True


def _labels(host: str) -> list[str] | None:
    """The labels of a usable host name, or None: lower case, one trailing dot dropped, every
    label made of letters, digits and dashes, no IP address, no punycode and no local name."""
    host = host.lower()
    if host.endswith("."):
        host = host[:-1]
    if not host or len(host) > 253 or _is_ip(host):
        return None
    labels = host.split(".")
    if not all(_LABEL.fullmatch(label) for label in labels):
        return None
    if any(label.startswith("xn--") for label in labels):
        return None
    if host == "localhost" or host.endswith((".local", ".internal", ".localhost")):
        return None
    return labels


def _suffix_length(labels: list[str]) -> int:
    """How many labels at the end of the host form its public suffix."""
    rules = _rules()
    count = len(labels)
    # An exception wins over every other rule; it makes its parent the suffix.
    for start in range(count):
        if ".".join(labels[start:]) in rules.exception:
            return count - start - 1
    # Otherwise the longest rule that matches: the first one found from the left.
    for start in range(count):
        if ".".join(labels[start:]) in rules.normal:
            return count - start
        if start + 1 < count and ".".join(labels[start + 1 :]) in rules.wildcard:
            return count - start
    # The default rule "*": the last label is the suffix.
    return 1


def public_suffix(host: str) -> str | None:
    """The public suffix a host is under (``co.in`` for ``www.acme.co.in``), or None when the
    host is not a usable name."""
    labels = _labels(host)
    if labels is None:
        return None
    return ".".join(labels[len(labels) - _suffix_length(labels) :])


def registrable(host: str) -> str | None:
    """The domain a host was registered as: the public suffix and one label more
    (``live.skyking.co`` -> ``skyking.co``). None when the host is itself a public suffix,
    an IP address, a local or punycode name, or no valid name."""
    labels = _labels(host)
    if labels is None:
        return None
    length = _suffix_length(labels)
    if length >= len(labels):
        return None
    return ".".join(labels[len(labels) - length - 1 :])


def on_denylist(domain: str) -> bool:
    """Whether a domain is shared hosting, a CDN or a big platform: never a courier's own."""
    return any(domain == entry or domain.endswith("." + entry) for entry in _rules().denylist)


def paste_or_file_host(host: str) -> bool:
    """The Engine's ``psl::paste_or_file_host``: a paste site or file-sharing host, or a host
    under one. Anyone can put anything there, instructions written for the AI too. A host that
    is no usable name counts as one (fails closed)."""
    labels = _labels(host)
    if labels is None:
        return True
    name = ".".join(labels)
    return any(name == entry or name.endswith("." + entry) for entry in _rules().paste)


def _names_an_address(host: str) -> bool:
    labels = host.split(".")

    def octet(part: str) -> bool:
        return 0 < len(part) <= 3 and part.isascii() and part.isdigit()

    dotted = any(all(octet(label) for label in labels[i : i + 4]) for i in range(len(labels) - 3))
    dashed = any(
        all(octet(part) for part in parts[i : i + 4])
        for parts in (label.split("-") for label in labels)
        for i in range(len(parts) - 3)
    )
    return dotted or dashed or any(host == d or host.endswith("." + d) for d in _RESOLVE_ANYTHING)


def public_host(host: str) -> bool:
    """The Engine's ``onboarding::public_host``: a public DNS name, no IP address, no internal
    name, no name made to resolve to the address written in it."""
    labels = host.split(".")
    valid = (
        len(host) <= 253
        and len(labels) >= 2
        and all(
            _LABEL.fullmatch(label) and not label.startswith("-") and not label.endswith("-")
            for label in labels
        )
    )
    return (
        valid
        and not _is_ip(host)
        and any("a" <= c <= "z" for c in labels[-1])
        and not _names_an_address(host)
        and not host.endswith(_INTERNAL_SUFFIXES)
    )


def acceptable_domain(domain: str) -> bool:
    """Whether a domain may be a courier's whole reach: exactly a registrable domain (no
    subdomain, no suffix), not shared hosting, and a public name."""
    return registrable(domain) == domain and not on_denylist(domain) and public_host(domain)


def under(host: str, domain: str | None) -> bool:
    """Whether ``host`` is ``domain`` or a host under it. A host with a trailing dot, an IP
    address or a local name is never under a domain: the comparison is of plain names only."""
    if not domain:
        return False
    host = host.lower()
    if not host or host.endswith(".") or _is_ip(host):
        return False
    if host == "localhost" or host.endswith((".local", ".internal", ".localhost")):
        return False
    return host == domain or host.endswith("." + domain)
