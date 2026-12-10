# Adapter worker image. Build from the repository root:
#   docker build -f workers/Dockerfile .
# (the worker reads contracts/topology.yaml at start-up)

# pinned to the version the images run (audit L52)
FROM python:3.13.18-slim
COPY --from=ghcr.io/astral-sh/uv:0.11.33 /uv /usr/local/bin/uv
ENV UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy UV_PYTHON_DOWNLOADS=never PYTHONUNBUFFERED=1

WORKDIR /app/workers
COPY workers/pyproject.toml workers/uv.lock workers/.python-version ./
RUN uv sync --frozen --no-dev
COPY contracts/topology.yaml /app/contracts/topology.yaml
COPY workers/courier_adapter_sdk courier_adapter_sdk
COPY workers/adapters adapters
COPY workers/demo_site demo_site

RUN useradd --system --uid 10001 --no-create-home worker
USER worker
# No secrets are baked in: WORKER_AMQP_URL and WORKER_TOKEN come from the environment.
# Which adapter runs is chosen by the command, e.g. "-m adapters.dummy".
ENTRYPOINT ["/app/workers/.venv/bin/python"]
CMD ["-m", "adapters.dummy"]
