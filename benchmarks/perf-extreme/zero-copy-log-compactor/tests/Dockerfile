FROM python:3.12-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev make \
    && rm -rf /var/lib/apt/lists/*
# The slim image ships no bytecode, so every interpreter start would recompile json.
RUN python3 -m compileall -q /usr/local/lib/python3.12
COPY . /tests
RUN chmod 700 /tests
WORKDIR /workspace
