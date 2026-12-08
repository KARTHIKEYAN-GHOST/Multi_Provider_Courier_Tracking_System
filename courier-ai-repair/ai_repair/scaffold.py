"""The files a new provider needs besides its adapter. Written by fixed rules, not by the model.

A provider is more than adapter code: a queue and a dead-letter queue in the topology, rows
in the Engine's database, a worker service. The model is not allowed near any of that. This
module derives them from the operator's request with templates, the same way the existing
providers were set up, so the result does not depend on what the model says.

A new provider starts switched off, like every other: an API provider needs its credential
stored, a website provider needs its owner's permission recorded.
"""

from __future__ import annotations

import re
import unicodedata
import uuid
from dataclasses import dataclass
from pathlib import Path

import yaml

from . import psl
from .guard import valid_key

TOPOLOGY = "courier-contracts/topology.yaml"
MIGRATIONS = "courier-engine/migrations"
COMPOSE = "infrastructure/docker-compose.yml"
_HOST = re.compile(
    r"^(?=.{1,253}$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$"
)
_NAME = re.compile(r"^[^\'\"\\\n\r]{1,100}$")

# The status codes of adapters/india.py: status_code(), which new adapters are told to use.
_MAPPINGS = (
    ("booked", "CREATED"),
    ("picked-up", "PICKED_UP"),
    ("in-transit", "IN_TRANSIT"),
    ("out-for-delivery", "OUT_FOR_DELIVERY"),
    ("delivered", "DELIVERED"),
    ("undelivered", "EXCEPTION"),
    ("returned", "RETURNED"),
)


class ScaffoldError(Exception):
    """The request or the repository is not what the templates expect."""


#: Zero-width non-joiner and joiner: format characters, but part of how Malayalam, Hindi and
#: other Indian scripts are written.
_JOINERS = "\u200c\u200d"


def valid_name(name: str) -> bool:
    """A courier's name as the templates may write it: 1-100 characters, no quotes or
    backslashes, and no control, format, private or unassigned character (a NUL breaks the
    migration; a zero-width or right-to-left mark makes a name look like another; bug fixes 4b).
    No line or paragraph separator nor any space other than " " either: YAML takes U+2028 as a
    line break, so a name in the worker service's comment wrote a service of its own (5a)."""
    return bool(_NAME.match(name)) and not any(
        (unicodedata.category(char) in ("Cc", "Cf", "Co", "Cs", "Cn", "Zl", "Zp") and char not in _JOINERS)
        or (char.isspace() and char != " ")
        for char in name
    )


@dataclass(frozen=True)
class ProviderSpec:
    code: str
    name: str
    #: "api", "scrape" or "browser"; "" when nobody said: the agent finds out and reports it
    #: (Phase 13).
    method: str
    hosts: tuple[str, ...]
    needs_credential: bool
    notes: str
    sample: str | None = None
    tracking_url: str | None = None
    #: A login was given, but nobody said every lookup needs one: an organization's own login
    #: is its own, and other organizations look the courier up without one (bug fixes 4c1).
    login_optional: bool = False
    #: The registrable domain of the approved site (Phase 4): requests without secrets may go
    #: to any host under it written literally in the code. None: the exact hosts only.
    domain: str | None = None
    #: The site was approved automatically: the trial also tries a made-up number, which the
    #: site must answer with "not found" (the negative control).
    verify_site: bool = False
    #: Phase 6: none, optional or required, as the trial proved ("": decided from
    #: ``needs_credential`` and ``login_optional`` as before), and the kinds of login it asks.
    credential_mode: str = ""
    credential_kinds: tuple[str, ...] = ()
    #: Hosts outside the domain a platform admin approved for reading only (``read_doc``).
    doc_hosts: tuple[str, ...] = ()

    @property
    def topology_domain(self) -> str | None:
        """The domain the deploy gate checks every host of the adapter against: none when an
        admin-approved API host lies outside it (the gate would refuse that host)."""
        if self.domain is None or not all(psl.under(h, self.domain) for h in self.hosts):
            return None
        return self.domain

    @classmethod
    def from_request(cls, request: dict[str, object]) -> ProviderSpec:
        """Checks the request again: it arrives over the network and ends up in SQL and YAML."""
        code, name, method = (str(request.get(k) or "") for k in ("code", "name", "method"))
        hosts_value = request.get("hosts")
        hosts = tuple(str(h) for h in hosts_value) if isinstance(hosts_value, list) else ()
        sample = request.get("sample")
        if not valid_key(code):
            raise ScaffoldError("the provider code is not valid")
        if not valid_name(name.strip()):
            raise ScaffoldError("the provider name is not valid")
        if method not in ("", "api", "scrape", "browser"):
            raise ScaffoldError("the method must be api, scrape or browser, or not given")
        mode = str(request.get("credential_mode") or "")
        if mode not in ("", "none", "optional", "required"):
            raise ScaffoldError("the credential mode must be none, optional or required, or not given")
        docs_value = request.get("doc_hosts")
        doc_hosts = tuple(str(h) for h in docs_value) if isinstance(docs_value, list) else ()
        if len(doc_hosts) > 5 or not all(_HOST.match(h) and psl.public_host(h) for h in doc_hosts):
            raise ScaffoldError("doc_hosts must be at most five public host names")
        if not 1 <= len(hosts) <= 5 or not all(_HOST.match(h) for h in hosts):
            raise ScaffoldError("hosts must be one to five host names")
        domain_value = request.get("domain")
        domain = str(domain_value) if domain_value else None
        # Checked here again: the domain opens every host under it to the AI and the adapter.
        # Another host may sit outside it only when a platform admin approved it as an API
        # host (Phase 6: it joins ``hosts``, the domain stays); the guard and the fence take
        # hosts OR domain, and the topology then names no domain (``topology_domain``).
        if domain is not None and (psl.registrable(hosts[0]) != domain or not psl.acceptable_domain(domain)):
            raise ScaffoldError("the domain must be the registrable domain of the first host")
        return cls(
            code=code,
            name=name.strip(),
            method=method,
            hosts=hosts,
            # A website may need a login too (Phase 12): the worker then gets it from the Engine.
            needs_credential=bool(request.get("needs_credential")) or bool(request.get("login")),
            # A NUL is refused by PostgreSQL and cuts text short elsewhere (bug fixes 4b).
            notes=str(request.get("notes", "")).replace("\x00", "")[:4000],
            sample=sample.replace("\x00", "")[:100_000] if isinstance(sample, str) and sample else None,
            tracking_url=_tracking_url(request.get("tracking_url"), hosts),
            login_optional=bool(request.get("login")) and not bool(request.get("needs_credential")),
            domain=domain,
            verify_site=request.get("verify_site") is True,
            credential_mode=mode,
            doc_hosts=doc_hosts,
        )


def _tracking_url(value: object, hosts: tuple[str, ...]) -> str | None:
    """The tracking address, if it is an http(s) address on one of the approved hosts.

    Its whole authority must be the host and perhaps a port: with a user part in it, readers
    disagree on the host. In http://c.example@169.254.169.254:80@c.example/ this check saw
    c.example while the agent's net approved 169.254.169.254:80 (5a)."""
    origin = tracking_origin(value)
    return value if isinstance(value, str) and origin is not None and origin[0] in hosts else None


def tracking_origin(value: object) -> tuple[str, int | None] | None:
    """The host (lower case) and port of a tracking address, read from its authority alone.

    The agent's approved origin is this, never what the whole text names: a query such as
    ?u=http://169.254.169.254:80/ named another one (5a)."""
    if not isinstance(value, str) or len(value) > 500 or not value.isascii() or not value.isprintable():
        return None
    match = re.match(r"https?://([A-Za-z0-9.-]+)(?::(\d{1,5}))?(?=[/?#]|$)", value)
    if match is None or "\\" in value or " " in value:
        return None
    port = int(match.group(2)) if match.group(2) else None
    if port is not None and not 1 <= port <= 65535:
        return None
    return match.group(1).lower(), port


def _insert_before(text: str, anchor: str, block: str, path: str) -> str:
    if text.count(anchor) != 1:
        raise ScaffoldError(f"{path} does not have the expected structure")
    return text.replace(anchor, block + anchor)


def _topology(text: str, code: str, domain: str | None = None) -> str:
    """The topology with the courier's queues. Its job queue names the courier's ``domain``
    when it has one (Phase 4): the deploy gate checks every host of the adapter against it. The
    loaders (the Engine's and the SDK's) ignore the key."""
    if f"adapter.{code}.jobs" in text:
        raise ScaffoldError(f"the topology already has queues for '{code}'")
    if domain is not None and not psl.acceptable_domain(domain):
        raise ScaffoldError("the domain is not a registrable domain of its own")
    domain_line = f"    domain: {domain}\n" if domain else ""
    job = f"""  - name: adapter.{code}.jobs
    durable: true
    consumer: adapter-worker
{domain_line}    arguments:
      x-queue-type: quorum
      x-delivery-limit: 3
      x-dead-letter-exchange: courier.dlx
      x-dead-letter-routing-key: adapter.{code}.jobs
    bindings:
      - exchange: courier.jobs
        routing_key: job.track.v1.{code}
      # A lookup continued after a human answer; same queue, same delivery limit.
      - exchange: courier.jobs
        routing_key: job.resume.v1.{code}

"""
    dlq = f"""  - name: adapter.{code}.jobs.dlq
    durable: true
    consumer: engine-dead-letter-consumer
    arguments:
      x-queue-type: quorum
    bindings:
      - exchange: courier.dlx
        routing_key: adapter.{code}.jobs

"""
    text = _insert_before(text, "  - name: engine.events\n", job, TOPOLOGY)
    text = _insert_before(text, "  # Events the Engine itself rejected as malformed.", dlq, TOPOLOGY)
    names = [queue["name"] for queue in yaml.safe_load(text)["queues"]]
    if len(names) != len(set(names)):
        raise ScaffoldError("the topology would have a queue twice")
    return text


#: What a courier gives its customers, as the intake names it (the Engine's
#: ``repairs::CANONICAL_KINDS`` and the 0054 check on ``providers.credential_kinds``).
CANONICAL_KINDS = ("api_key", "token", "username", "password", "client_id", "client_secret", "account_code")


def credential_mode(spec: ProviderSpec) -> str:
    """The mode the migration writes: the trial's (Phase 6), or, without one, as before: a
    login only some organizations have (`login_optional`) still needs the worker's token, but
    does not make every lookup need one (bug fixes 4c1)."""
    if spec.credential_mode:
        return spec.credential_mode
    return "required" if spec.needs_credential and not spec.login_optional else "optional"


def _migration(spec: ProviderSpec) -> str:
    if spec.method not in ("api", "scrape", "browser"):
        raise ScaffoldError("the migration needs the method the adapter uses: api, scrape or browser")
    if spec.credential_mode not in ("", "none", "optional", "required"):
        raise ScaffoldError("the credential mode must be none, optional or required")
    unknown = [kind for kind in spec.credential_kinds if kind not in CANONICAL_KINDS]
    if unknown:
        raise ScaffoldError(f"unknown credential kinds: {', '.join(sorted(unknown))[:200]}")
    provider_id, adapter_id = uuid.uuid4(), uuid.uuid4()
    mode = credential_mode(spec)
    required = mode == "required"
    kinds = "ARRAY[" + ", ".join(f"'{kind}'" for kind in sorted(set(spec.credential_kinds))) + "]::text[]"
    gate = (
        "\n-- Elsewhere the provider cannot be used until its credential is stored (admin set-credential)."
        if required
        else ""
    )
    rows = ",\n".join(f"    ('{uuid.uuid4()}', '{raw}', '{normalized}')" for raw, normalized in _MAPPINGS)
    return f"""-- Provider '{spec.code}' ({spec.name}), added by the AI repair service on request.
-- Generated from a template; the adapter code itself is in courier-adapters/adapters/{spec.code}/.
-- On a database where somebody added the courier already (Phase 12: status 'building'), its
-- row is kept as it is (with its login) and only the adapter is added; elsewhere the row is
-- created here. Either way the courier is live afterwards, with the method its adapter uses
-- ({spec.method}): nobody had to know it when the courier was added.{gate}
INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
                       max_attempts, retry_base_ms, retry_max_ms, requires_credential,
                       credential_mode, credential_kinds, min_dispatch_interval_ms)
VALUES ('{provider_id}', '{spec.code}', '{spec.name}', '{spec.method}',
        20000, 900000, 30000, 3, 5000, 300000, {"true" if required else "false"},
        '{mode}', {kinds}, 2000)
ON CONFLICT (code) DO NOTHING;

INSERT INTO adapters (id, provider_id, key, method, queue_name)
SELECT '{adapter_id}', id, '{spec.code}', '{spec.method}', 'adapter.{spec.code}.jobs'
  FROM providers WHERE code = '{spec.code}'
ON CONFLICT (key) DO NOTHING;

-- The status codes of courier-adapters/adapters/india.py. Wording the adapter does not
-- recognize arrives unchanged and appears in the list of unmapped statuses.
INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status)
SELECT m.id::uuid, p.id, m.raw_status, m.normalized_status::shipment_status
  FROM providers p, (VALUES
{rows}
  ) AS m (id, raw_status, normalized_status)
 WHERE p.code = '{spec.code}'
ON CONFLICT (provider_id, raw_status) DO NOTHING;

UPDATE providers SET status = 'live', tracking_method = '{spec.method}', build_failure = NULL,
       requires_credential = {"true" if required else "false"}, credential_mode = '{mode}',
       credential_kinds = {kinds}, updated_at = now()
 WHERE code = '{spec.code}';
"""


def _compose(text: str, spec: ProviderSpec) -> str:
    if f"  adapter-{spec.code}:" in text:
        raise ScaffoldError(f"the Compose file already has a worker for '{spec.code}'")
    lines = [
        f"      WORKER_CONCURRENCY: ${{{spec.code.upper()}_WORKER_CONCURRENCY:-2}}",
        # Where the worker reaches the courier, if not at the adapter's own address (a test
        # courier on this machine is "demo-site" inside Docker). Empty: the adapter's own.
        f"      {spec.code.upper()}_BASE_URL: ${{{spec.code.upper()}_BASE_URL:-}}",
    ]
    # Every worker gets the Engine's internal address and its token, not only one with a
    # login: a worker fetches a person's answer (a one-time code, a CAPTCHA) the same way, so
    # an adapter without a login can still continue after one (Review_1 part 2). The token
    # comes from infrastructure/worker-tokens/<code>.env, which `make worker-tokens` writes
    # (the automatic update runs it); it is never in Git.
    lines.append("      WORKER_ENGINE_INTERNAL_URL: http://engine:8081")
    lines.append("      LOG_FORMAT: json")
    block = (
        f"""
  # {spec.name} (adapter written by the AI repair service). Started only on request.
  adapter-{spec.code}:
    profiles: ["couriers", "{spec.code}"]
    build: *worker-build
    image: *worker-image
    <<: *worker-hardening
    command: ["-m", "adapters.{spec.code}"]
    restart: unless-stopped
    stop_grace_period: 40s
"""
        # Its own broker and session-store accounts and session key
        # (infrastructure/worker-accounts.sh, run by make deploy).
        + f"""    env_file:
      - path: ./worker-accounts/{spec.code}.env   # its own accounts (make worker-accounts)
        required: false   # without it the worker does not start
"""
        + f"""      - path: ./worker-tokens/{spec.code}.env
        required: false
"""
        + """    environment:
"""
        + "\n".join(lines)
        + """
    depends_on:
      engine:
        condition: service_healthy
      redis:
        condition: service_healthy
"""
    )
    return _insert_before(text, "\nvolumes:\n", block, COMPOSE)


#: The lines of a worker's service that name its image, and those of a browser worker. The
#: image is the one every worker shares (the Compose file's x-worker-image), which CI publishes
#: and a server pulls: a new courier needs no image of its own and nothing built on the server.
_PLAIN_WORKER = (
    "    build: *worker-build\n",
    "    image: *worker-image\n",
    "    <<: *worker-hardening\n",
)
_BROWSER_WORKER = (
    "    build: *browser-worker-build\n",
    "    image: *browser-worker-image\n",
    "    <<: *browser-worker-hardening\n",
)


def use_browser_worker(text: str, code: str) -> str | None:
    """The Compose file with the worker of ``code`` on the browser image (Review_1 part 3d):
    its adapter says ``uses_browser = True``. None: it is on it already."""
    start = text.find(f"\n  adapter-{code}:\n")
    if start < 0:
        raise ScaffoldError(f"the Compose file has no worker for '{code}'")
    following = re.search(r"\n  [a-z]|\n\S", text[start + 1 :])
    end = start + 1 + following.start() if following else len(text)
    block = text[start:end]
    if all(line in block for line in _BROWSER_WORKER):
        return None
    if not all(line in block for line in _PLAIN_WORKER):
        raise ScaffoldError(f"the worker of '{code}' is set up by hand: move it to the browser image there")
    for plain, browser in zip(_PLAIN_WORKER, _BROWSER_WORKER, strict=True):
        block = block.replace(plain, browser, 1)
    return text[:start] + block + text[end:]


def scaffold(repo: Path, spec: ProviderSpec) -> list[str]:
    """Adds the provider's queues, database rows and worker service. Returns the changed paths.

    The migration (the last path) is written here only if the method is known; otherwise
    with ``write_migration`` once the agent has said how its adapter tracks the courier.
    """
    if (repo / "courier-adapters" / "adapters" / spec.code).exists():
        raise ScaffoldError(f"an adapter named '{spec.code}' already exists")
    numbers = [int(p.name[:4]) for p in (repo / MIGRATIONS).glob("[0-9][0-9][0-9][0-9]_*.sql")]
    if not numbers:
        raise ScaffoldError("the Engine's migrations were not found")
    migration = f"{MIGRATIONS}/{max(numbers) + 1:04d}_provider_{spec.code}.sql"

    topology = _topology((repo / TOPOLOGY).read_text(), spec.code, spec.topology_domain)
    compose = _compose((repo / COMPOSE).read_text(), spec)
    (repo / TOPOLOGY).write_text(topology)
    (repo / COMPOSE).write_text(compose)
    if spec.method:
        write_migration(repo, migration, spec)
    return [TOPOLOGY, COMPOSE, migration]


def write_migration(repo: Path, path: str, spec: ProviderSpec) -> None:
    """Writes (or rewrites) the provider's migration; ``spec.method`` must be api or scrape."""
    (repo / path).write_text(_migration(spec))
