"""Worker configuration, read from environment variables (and a ``.env`` file if present)."""

from __future__ import annotations

from pathlib import Path

from pydantic import Field, SecretStr, field_validator, model_validator
from pydantic_settings import BaseSettings, SettingsConfigDict

# courier-adapters/courier_adapter_sdk/config.py → repository root
_REPO_ROOT = Path(__file__).resolve().parents[2]


class WorkerSettings(BaseSettings):
    model_config = SettingsConfigDict(env_file=(_REPO_ROOT / ".env", ".env"), extra="ignore")

    #: Connection string of the restricted adapter-worker account. A secret: never logged.
    worker_amqp_url: SecretStr
    #: Base URL of the Engine's internal API, e.g. http://engine:8081. Needed only by adapters
    #: that use credentials.
    worker_engine_internal_url: str = ""
    #: This worker's token for the internal API. A secret: never logged.
    worker_token: SecretStr | None = None
    #: Session store for lookups that wait for a human answer, e.g. redis://:password@redis:6379/0.
    #: Needed only by adapters that raise challenges. A secret (it can contain a password).
    worker_session_store_url: SecretStr | None = None
    #: Key that encrypts sessions in that store: 64 hexadecimal characters. A secret. Every
    #: worker of one adapter must use the same key.
    worker_session_key: SecretStr | None = None
    #: Longest time a session is kept, whatever the challenge says.
    worker_session_ttl_s: int = Field(default=4500, ge=60, le=86_400)
    #: A resume lease lasts the job's execution budget plus this margin, which covers
    #: publishing the start notice and the result and acknowledging the message. After that a
    #: lease left behind by a dead worker is gone and another worker may continue.
    worker_resume_lease_margin_s: float = Field(default=60.0, ge=0.05, le=3600)
    #: How often a worker that found the lease taken looks again.
    worker_resume_lease_poll_s: float = Field(default=0.25, ge=0.01, le=30)
    #: How many jobs run at the same time in this process.
    worker_concurrency: int = Field(default=4, ge=1, le=256)
    #: Unacknowledged messages RabbitMQ may hand this worker. Defaults to the concurrency.
    worker_prefetch: int | None = Field(default=None, ge=1, le=1024)
    #: On SIGTERM: how long in-flight jobs may finish before they are cancelled.
    worker_shutdown_grace_s: float = Field(default=30.0, ge=0)
    #: Upper bound for one job's resource cleanup.
    worker_cleanup_timeout_s: float = Field(default=5.0, gt=0)
    #: Tolerated clock difference when deciding that a first delivery has expired.
    worker_expiry_skew_s: float = Field(default=5.0, ge=0)
    #: Stable name for this process in logs and messages. Generated if empty.
    worker_id: str = ""
    #: Lets an adapter simulate a crash, a hang or a duplicated result. Test environments only.
    worker_allow_fault_injection: bool = False
    #: Prefix of exchange and queue names. Empty outside integration tests.
    worker_topology_prefix: str = ""
    topology_path: Path = _REPO_ROOT / "courier-contracts" / "topology.yaml"
    log_format: str = "json"

    @field_validator("worker_id")
    @classmethod
    def _worker_id_fits(cls, value: str) -> str:
        # Every message names the worker in 100 characters at most: a longer name failed every
        # job (bug fixes 9). Refused here, so the worker does not start with it.
        if len(value) > 100:
            raise ValueError(f"WORKER_ID is {len(value)} characters long; it may have at most 100")
        return value

    @model_validator(mode="after")
    def _defaults(self) -> WorkerSettings:
        if self.worker_prefetch is None:
            self.worker_prefetch = self.worker_concurrency
        return self

    @property
    def prefetch(self) -> int:
        return self.worker_prefetch or self.worker_concurrency
