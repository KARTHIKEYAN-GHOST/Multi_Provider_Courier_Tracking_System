# Engine image. Build from the repository root:
#   docker build -f courier-engine/Dockerfile .
# (the Engine embeds courier-contracts/topology.yaml, the public suffix list and the hosting
# denylist at compile time)

# pinned (audit L52); the same Debian as below
FROM rust:1.100.0-slim-trixie AS build
WORKDIR /src
COPY courier-contracts/topology.yaml courier-contracts/topology.yaml
COPY courier-contracts/public_suffix_list.dat courier-contracts/hosting_denylist.txt \
     courier-contracts/paste_denylist.txt courier-contracts/
COPY courier-engine courier-engine
WORKDIR /src/courier-engine
# Parallel compile jobs: each can take about a gigabyte, and an unlimited build has run a
# 7 GB laptop out of memory. One is the safe default; ENGINE_BUILD_JOBS in .env raises it.
ARG ENGINE_BUILD_JOBS=1
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/courier-engine/target \
    cargo build --release --locked --jobs "${ENGINE_BUILD_JOBS}" \
    && cp target/release/courier-engine /usr/local/bin/courier-engine

# pinned to Debian 13 (audit L52)
FROM debian:trixie-slim
RUN useradd --system --uid 10001 --no-create-home engine
COPY --from=build /usr/local/bin/courier-engine /usr/local/bin/courier-engine
USER engine
EXPOSE 8080
# No secrets are baked in: DATABASE_URL and ENGINE_AMQP_URL come from the environment.
ENTRYPOINT ["courier-engine"]
CMD ["serve"]
