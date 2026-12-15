"""The Engine's Docker image copies every file the Engine embeds at compile time.

Phase 1 embedded the telemetry registry without copying it into the image, so the image
no longer built while every local build and test passed. This test reads the
`include_str!`/`include_bytes!` paths from engine/src and the COPY lines of engine/Dockerfile.
"""

import posixpath
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
INCLUDE = re.compile(r'include_(?:str|bytes)!\(\s*"([^"]+)"\s*\)')


def embedded() -> set[str]:
    found = set()
    for source in (ROOT / "engine" / "src").rglob("*.rs"):
        for rel in INCLUDE.findall(source.read_text()):
            path = posixpath.normpath(posixpath.join(source.parent.relative_to(ROOT).as_posix(), rel))
            found.add(path)
    return found


def copied() -> set[str]:
    sources = set()
    text = (ROOT / "engine" / "Dockerfile").read_text().replace("\\\n", " ")
    for line in text.splitlines():
        words = line.split()
        if not words or words[0] != "COPY" or any(w.startswith("--from") for w in words):
            continue
        sources.update(w.rstrip("/") for w in words[1:-1] if not w.startswith("--"))
    return sources


def test_every_embedded_file_is_copied_into_the_image():
    files = embedded()
    assert files, "no embedded files found: the pattern is wrong"
    sources = copied()
    missing = [f for f in sorted(files) if not any(f == s or f.startswith(s + "/") for s in sources)]
    assert missing == []


def test_embedded_files_exist():
    for f in embedded():
        assert (ROOT / f).is_file(), f


def test_a_change_of_anything_in_the_image_publishes_a_new_one() -> None:
    """DAF Phase 13: publish-images.sh reuses the last image while its listed inputs are the same.
    A file the image copies but the list lacks (a task, the registry) never reached a server."""
    script = (ROOT / "infrastructure" / "publish-images.sh").read_text()
    inputs = re.search(r'\[engine\]="(engine [^"]+)"', script).group(1).split()
    for source in copied():
        assert any(source == i or source.startswith(i + "/") for i in inputs), source


def test_the_image_holds_every_task() -> None:
    text = (ROOT / "engine" / "Dockerfile").read_text()
    place = re.search(r"^COPY tasks (\S+)$", text, re.M).group(1)
    assert f"ENV ENGINE_TASKS_DIR={place}" in text
