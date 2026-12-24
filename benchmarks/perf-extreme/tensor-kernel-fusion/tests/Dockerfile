FROM python:3.12-slim@sha256:df5f432ededef71dda688441d1e57f631b2427541ac6cce5cf65da41745d3f76

# Must match the toolchain in environment/Dockerfile.
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc git libc6-dev make \
    && rm -rf /var/lib/apt/lists/*

COPY . /tests
RUN chmod -R a+rX /tests && mkdir -p /workspace /logs/verifier
WORKDIR /workspace
