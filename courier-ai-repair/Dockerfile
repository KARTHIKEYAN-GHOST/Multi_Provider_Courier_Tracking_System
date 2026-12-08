# AI repair service with its agent. Build from the repository root:
#   docker build -f courier-ai-repair/Dockerfile .
#
# The image holds four things: the service, a headless browser for the agent, a Python
# environment of courier-adapters with the linter, the type checker and pytest, in which
# generated code is checked inside a bubblewrap sandbox, and the Claude Code program (used
# only as the model when AI_REPAIR_MODEL_SUPPLIER=claude-code; leave it out with
# --build-arg CLAUDE_CODE=false). It holds no source of the
# adapters: every task works on a fresh clone from GitHub.

# pinned to the version the images run (audit L52)
FROM python:3.13.18-slim
COPY --from=ghcr.io/astral-sh/uv:0.11.33 /uv /usr/local/bin/uv
ENV UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy UV_PYTHON_DOWNLOADS=never PYTHONUNBUFFERED=1 \
    PLAYWRIGHT_BROWSERS_PATH=/opt/browsers

RUN apt-get update \
    && apt-get install -y --no-install-recommends git bubblewrap ca-certificates curl libatomic1 \
    && rm -rf /var/lib/apt/lists/*

# (libatomic1: Playwright's driver needs it and the slim image lacks it.)

# The environment the checks run with (development tools included), and Playwright for the
# trial of an adapter that uses a browser (Review_1 part 3d; its browser is the one installed
# below, the same Playwright version).
WORKDIR /app/courier-adapters
COPY courier-adapters/pyproject.toml courier-adapters/uv.lock courier-adapters/.python-version ./
RUN uv sync --frozen --extra browser

WORKDIR /app/courier-ai-repair
COPY courier-ai-repair/pyproject.toml courier-ai-repair/uv.lock courier-ai-repair/.python-version ./
RUN uv sync --frozen --no-dev \
    && .venv/bin/playwright install --with-deps chromium-headless-shell \
    && rm -rf /var/lib/apt/lists/*
COPY courier-ai-repair/ai_repair ai_repair
# The public suffix list and the hosting denylist (ai_repair/psl.py reads them two directories
# up, as in the repository): a courier's registrable domain is computed from them.
COPY courier-contracts/public_suffix_list.dat courier-contracts/hosting_denylist.txt \
     courier-contracts/paste_denylist.txt /app/courier-contracts/

RUN useradd --system --uid 10003 --create-home agent
USER agent
# Claude Code's own installer, into /home/agent/.local/bin. It never updates itself here.
# A fixed version (bug fixes 9, L42): the installer's version argument; the installer checks
# the program it downloads against the release's checksum. The build fails unless exactly
# that version answers. Change it with --build-arg CLAUDE_CODE_VERSION=<version>.
ARG CLAUDE_CODE=true
ARG CLAUDE_CODE_VERSION=2.1.336
RUN if [ "$CLAUDE_CODE" = "true" ]; then \
        curl -fsSL https://claude.ai/install.sh | bash -s "$CLAUDE_CODE_VERSION" \
        && /home/agent/.local/bin/claude --version | grep -qxF "$CLAUDE_CODE_VERSION (Claude Code)"; \
    fi
# No secret is baked in: the tokens come from the environment.
ENV AI_REPAIR_ADAPTERS_VENV=/app/courier-adapters/.venv \
    AI_REPAIR_WORK_DIR=/tmp/courier-ai-repair \
    PATH=/home/agent/.local/bin:$PATH \
    DISABLE_AUTOUPDATER=1
ENTRYPOINT ["/app/courier-ai-repair/.venv/bin/python", "-m", "ai_repair"]
