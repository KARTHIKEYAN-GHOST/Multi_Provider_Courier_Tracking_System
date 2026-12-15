# Engine image. Build from the repository root:
#   docker build -f engine/Dockerfile .
# (the Engine embeds contracts/topology.yaml, the public suffix list, the hosting and paste
# denylists, the telemetry registry and the task manifest at compile time)

# pinned (audit L52); the same Debian as below
FROM rust:1.100.0-slim-trixie AS build
WORKDIR /src
COPY contracts/topology.yaml contracts/topology.yaml
COPY contracts/public_suffix_list.dat contracts/hosting_denylist.txt \
     contracts/paste_denylist.txt contracts/
COPY contracts/telemetry/v1/registry.json contracts/telemetry/v1/registry.json
COPY tasks/courier-tracking/task.json tasks/courier-tracking/task.json
COPY engine engine
WORKDIR /src/engine
# Parallel compile jobs: each can take about a gigabyte, and an unlimited build has run a
# 7 GB laptop out of memory. One is the safe default; ENGINE_BUILD_JOBS in .env raises it.
ARG ENGINE_BUILD_JOBS=1
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/engine/target \
    cargo build --release --locked --jobs "${ENGINE_BUILD_JOBS}" \
    && cp target/release/courier-engine /usr/local/bin/courier-engine

# pinned to Debian 13 (audit L52)
FROM debian:trixie-slim
RUN useradd --system --uid 10001 --no-create-home engine
COPY --from=build /usr/local/bin/courier-engine /usr/local/bin/courier-engine
# Every task this system offers, read when the Engine starts (docs/general-tasks.md).
COPY tasks /usr/local/share/engine/tasks
ENV ENGINE_TASKS_DIR=/usr/local/share/engine/tasks
# Where results are delivered to the "folder" (DAF Phase 15); a new volume there takes this owner.
RUN install -d -o engine -g engine -m 0750 /deliveries
USER engine
EXPOSE 8080
# No secrets are baked in: DATABASE_URL and ENGINE_AMQP_URL come from the environment.
ENTRYPOINT ["courier-engine"]
CMD ["serve"]
