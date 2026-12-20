# syntax=docker/dockerfile:1
# One image with both binaries: mvmeter-agent (the DaemonSet's collector) and
# mvmeter (the /metrics exporter). Build from the repository root:
#
#   docker build -f deploy/Dockerfile -t mvmeter:dev .

ARG RUST_VERSION=1
FROM rust:${RUST_VERSION}-bookworm AS build
# cmake + a C compiler for aws-lc-rs (rustls' crypto backend).
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p mvmeter-agent -p mvmeter \
 && install -D -m 0755 target/release/mvmeter-agent /out/mvmeter-agent \
 && install -D -m 0755 target/release/mvmeter /out/mvmeter

# glibc + libgcc, no shell.
FROM gcr.io/distroless/cc-debian12
COPY --from=build /out/ /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/mvmeter-agent"]
