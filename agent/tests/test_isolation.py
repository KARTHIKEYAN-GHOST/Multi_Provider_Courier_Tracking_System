"""DAF Phase 5 (M10b): the agent runs apart from the controller (09 §11). Checked from the
deployment files, as the agent container would be started: its own unprivileged user, only
the network it shares with the Engine and the demo site (never the database, the broker, the
cache or a worker's browser), no secret of the controller, no capability."""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

import yaml

from .conftest import ROOT

COMPOSE = ROOT / "infrastructure" / "docker-compose.yml"
#: Names of the controller's secrets and stores: none of them in the agent's environment.
CONTROLLER_SECRETS = re.compile(
    r"MASTER_KEY|DATABASE_URL|POSTGRES|AMQP|RABBITMQ|REDIS|WORKER_TOKEN|SESSION_KEY|WEBHOOK_SECRET",
)


def services() -> dict[str, Any]:
    loaded = yaml.safe_load(COMPOSE.read_text())
    assert isinstance(loaded, dict)
    found = loaded["services"]
    assert isinstance(found, dict)
    return found


def dockerfile_user(path: Path) -> tuple[str, int]:
    text = path.read_text()
    uid = re.search(r"useradd [^\n]*--uid (\d+)[^\n]* (\w+)\n", text)
    user = re.findall(r"^USER (\S+)$", text, re.MULTILINE)
    assert uid, path
    assert user, path
    return user[-1], int(uid.group(1))


def test_the_agent_runs_as_its_own_unprivileged_user() -> None:
    user, uid = dockerfile_user(ROOT / "agent" / "Dockerfile")
    assert user == "agent"
    assert uid != 0
    for other in ("engine/Dockerfile", "workers/Dockerfile", "workers/Dockerfile.browser"):
        _, other_uid = dockerfile_user(ROOT / other)
        assert other_uid != uid, other


def test_the_agent_reaches_only_the_engine_and_the_demo_site() -> None:
    every = services()
    agent = every["ai-repair"]
    assert agent["networks"] == ["ai"]
    on_ai = sorted(name for name, s in every.items() if "ai" in (s.get("networks") or []))
    assert on_ai == ["ai-repair", "demo-site", "engine"]
    # The stores and the workers (their browsers) are never on the agent's network.
    for name in ("postgres", "rabbitmq", "redis", "adapter-dummy", "adapter-demosite"):
        assert "ai" not in (every[name].get("networks") or []), name


def test_the_agent_holds_no_secret_of_the_controller_and_no_capability() -> None:
    agent = services()["ai-repair"]
    names = list((agent.get("environment") or {}).keys())
    assert names, "the agent's environment is listed"
    leaked = [name for name in names if CONTROLLER_SECRETS.search(name)]
    assert leaked == []
    assert "env_file" not in agent, "no file of the controller's settings"
    assert "volumes" not in agent, "no mounted store or runtime folder"
    assert agent["cap_drop"] == ["ALL"]
    assert "no-new-privileges:true" in agent["security_opt"]
    assert "privileged" not in agent
