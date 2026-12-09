"""Settings of the repair service, read from the environment (and ``.env``)."""

from __future__ import annotations

from pathlib import Path
from typing import Literal

from pydantic import Field, SecretStr
from pydantic_settings import BaseSettings, SettingsConfigDict


class Settings(BaseSettings):
    """The secrets live here and nowhere else: the Engine's repair token, the model supplier's
    key (OpenRouter key, Claude setup token or Anthropic API key) and the GitHub token. None
    of them is ever given to the model, written into the repository or passed into the
    sandbox."""

    # An empty value counts as "not set": Compose passes every listed setting, also the
    # ones the operator left out, and those must fall back to the defaults here.
    model_config = SettingsConfigDict(env_file=(".env", "../.env"), extra="ignore", env_ignore_empty=True)

    #: The Engine's internal API, e.g. http://127.0.0.1:8081
    ai_repair_engine_url: str = "http://127.0.0.1:8081"
    engine_repair_token: SecretStr = SecretStr("")

    #: Who supplies the model: claude-code (the default: Claude with a setup token from
    #: "claude setup-token", for a laptop), anthropic (Claude with an API key, for a server) or
    #: openrouter. Claude is the default because it builds adapters without a person's help
    #: (Phase 8.1); OpenRouter's free models are kept for those who choose them.
    ai_repair_model_supplier: Literal["openrouter", "claude-code", "anthropic"] = "claude-code"

    #: claude-code: the token "claude setup-token" prints (valid one year).
    claude_code_oauth_token: SecretStr = SecretStr("")
    #: anthropic: an API key from platform.claude.com.
    anthropic_api_key: SecretStr = SecretStr("")
    #: The Claude model for both Claude suppliers, and how hard it thinks
    #: (low, medium, high, xhigh, max).
    ai_repair_claude_model: str = "claude-opus-5-5"
    ai_repair_claude_effort: Literal["low", "medium", "high", "xhigh", "max"] = "medium"
    #: The Claude Code program (claude-code supplier).
    ai_repair_claude_command: str = "claude"

    openrouter_api_key: SecretStr = SecretStr("")
    #: The model that writes the code: a name from openrouter.ai/models, or several separated
    #: by commas. The first is used; the next ones only when it is unavailable or rate-limited.
    #: The default is free: the two free models that did best when all free models were tried
    #: on this service's own tasks (docs/phase-9.md), then OpenRouter's pick among free models.
    openrouter_model: str = "baidu/ernie-5.5-flash-preview:free,particle-ai/particle-1:free,openrouter/free"
    #: How often a call is repeated when OpenRouter says "too many requests" (free models
    #: say it often), and how long to wait in between.
    ai_repair_llm_retries: int = Field(default=3, ge=0, le=10)
    ai_repair_llm_retry_wait_s: float = Field(default=30.0, ge=0, le=600)
    openrouter_base_url: str = "https://openrouter.ai/api/v1"
    ai_repair_llm_timeout_s: float = Field(default=240.0, ge=10, le=900)
    #: Room for the answer. Models that think before answering use part of it for that.
    ai_repair_max_output_tokens: int = Field(default=32000, ge=1000, le=128000)

    #: "owner/name" of the GitHub repository the service clones, pushes its branches to and
    #: opens pull requests in.
    ai_repair_github_repo: str = ""
    ai_repair_github_token: SecretStr = SecretStr("")
    #: Overrides the address built from the repository name (used by the tests: a local path).
    ai_repair_repo_url: str = ""
    #: The branch the service clones and opens its pull requests against (S4). The work itself
    #: is pushed only to a branch of its own, <AI_REPAIR_BRANCH_PREFIX><task>-<time>; a person
    #: merges the pull request.
    ai_repair_push_branch: str = "main"
    ai_repair_branch_prefix: str = Field(default="ai-repair/", pattern=r"^[a-z0-9][a-z0-9._-]{0,30}/$")
    ai_repair_github_api_url: str = "https://api.github.com"
    #: How often the service looks for its pull requests that were closed without merging.
    ai_repair_review_check_s: float = Field(default=300.0, ge=30, le=86400)
    #: How often unmapped status wordings are looked for, to propose what they mean (Review_1
    #: part 3c). 0: never.
    ai_repair_mapping_check_s: float = Field(default=1800.0, ge=0, le=86400)
    ai_repair_git_name: str = "courier-ai-repair"
    ai_repair_git_email: str = "courier-ai-repair@users.noreply.github.com"
    #: true = do everything except the push and the pull request (to look at what it would
    #: publish). Off by default (Phase 8.1, hands-free): every change still reaches the
    #: running system only through a pull request the owner merges, since the auto-update
    #: pulls merged pull requests only.
    ai_repair_dry_run: bool = False

    #: How many actions the agent may take on one task, and how many requests it may make
    #: to the courier's site while doing so. 40 were too few for a site whose tracking request
    #: needs a key fetched first (SkyKing, 2026-12-08).
    ai_repair_agent_max_steps: int = Field(default=80, ge=5, le=200)
    #: The hard ceiling: while the trial runs read more lookups right than before, the agent
    #: gets 20 more steps at a time, never more than this many in all.
    ai_repair_agent_step_ceiling: int = Field(default=120, ge=5, le=300)
    ai_repair_agent_max_requests: int = Field(default=60, ge=0, le=500)
    #: false = the agent works without a browser (plain HTTP only).
    ai_repair_agent_browser: bool = True

    #: false = no trial run: the finished adapter is not tried against the courier before it
    #: is published (see ``trial``). Requests one trial run may make to the courier.
    ai_repair_trial: bool = True
    ai_repair_trial_max_requests: int = Field(default=30, ge=1, le=200)
    #: Where the trial run reaches the courier when the workers are pointed elsewhere than the
    #: adapter's own address (a test stack, a container network). ``<KEY>_BASE_URL`` in this
    #: service's environment wins for that adapter, as it does for its worker; this is the
    #: address for every adapter already in the repository without one, never for a new
    #: courier's (it is a real courier's site). Empty: the adapter's own address.
    ai_repair_trial_base_url: str = ""

    #: Finding the site of a courier added by its name only (Phase 9): Wikidata (no key),
    #: domains made from the name, and a keyless web search (DuckDuckGo's HTML page; empty:
    #: off). A Tavily API key is optional: it only adds one more search. None is required.
    tavily_api_key: SecretStr = SecretStr("")
    ai_repair_search_url: str = "https://api.tavily.com/search"
    ai_repair_wikidata_url: str = "https://www.wikidata.org/w/api.php"
    ai_repair_keyless_search_url: str = "https://html.duckduckgo.com/html/"

    #: How long to wait after the Engine had no task. After a task ends the next claim is
    #: made at once (Phase 8.6.7): a person waiting for a new courier is not kept waiting.
    ai_repair_poll_s: float = Field(default=10.0, ge=1, le=3600)
    ai_repair_sandbox_timeout_s: float = Field(default=300.0, ge=10, le=1800)
    #: Where clones are made. Each task gets its own directory, removed afterwards.
    ai_repair_work_dir: Path = Path("/tmp/courier-ai-repair")
    #: A ready Python environment of courier-adapters to run the checks with. Empty: one is
    #: created in every clone with "uv sync --frozen" (needs network or uv's cache).
    ai_repair_adapters_venv: str = ""

    def repo_url(self) -> str:
        if self.ai_repair_repo_url:
            return self.ai_repair_repo_url
        return f"https://github.com/{self.ai_repair_github_repo}.git"

    def model_key(self) -> tuple[str, str]:
        """The name and value of the setting that holds the chosen supplier's secret."""
        if self.ai_repair_model_supplier == "claude-code":
            return "CLAUDE_CODE_OAUTH_TOKEN", self.claude_code_oauth_token.get_secret_value()
        if self.ai_repair_model_supplier == "anthropic":
            return "ANTHROPIC_API_KEY", self.anthropic_api_key.get_secret_value()
        return "OPENROUTER_API_KEY", self.openrouter_api_key.get_secret_value()

    def model_name(self) -> str:
        if self.ai_repair_model_supplier == "openrouter":
            return self.openrouter_model
        return self.ai_repair_claude_model

    def missing(self) -> list[str]:
        """Names of required settings that are not set."""
        key_name, key = self.model_key()
        needed = {
            "ENGINE_REPAIR_TOKEN": self.engine_repair_token.get_secret_value(),
            key_name: key,
            "AI_REPAIR_GITHUB_REPO": self.ai_repair_github_repo or self.ai_repair_repo_url,
        }
        if not self.ai_repair_dry_run:
            # The pull request is opened through GitHub's API, also when the clone comes from
            # another address.
            needed["AI_REPAIR_GITHUB_REPO"] = self.ai_repair_github_repo
            needed["AI_REPAIR_GITHUB_TOKEN"] = self.ai_repair_github_token.get_secret_value()
        return [name for name, value in needed.items() if not value]

    def missing_hint(self) -> str:
        """A line added to the "not configured" message. Claude became the default supplier in
        Phase 8.1, so an install that relied on the old default (OpenRouter) stops at start
        with CLAUDE_CODE_OAUTH_TOKEN missing; this says how to keep OpenRouter (D13)."""
        if (
            self.ai_repair_model_supplier == "claude-code"
            and not self.claude_code_oauth_token.get_secret_value()
        ):
            return " (or set AI_REPAIR_MODEL_SUPPLIER=openrouter to keep using OpenRouter)"
        return ""
