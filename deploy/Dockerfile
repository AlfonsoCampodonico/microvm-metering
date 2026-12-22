# syntax=docker/dockerfile:1
# One image with both binaries: mvmeter-agent (the DaemonSet's collector) and
# mvmeter (the /metrics exporter). Build from the repository root:
#
#   docker build -f deploy/Dockerfile -t mvmeter:dev .

# Base images are pinned by digest (multi-arch index). To move one, change the
# tag and the digest together:
#   docker buildx imagetools inspect rust:<version>-bookworm
FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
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
FROM gcr.io/distroless/cc-debian12:latest@sha256:e5d81ddde149641e2a9ba55be4545bc125c67de07508b03ba4c22e6eb0ded5aa
COPY --from=build /out/ /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/mvmeter-agent"]
