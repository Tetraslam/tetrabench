FROM python:3.12-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc gdb libc6-dev make \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY workspace/ /workspace/
