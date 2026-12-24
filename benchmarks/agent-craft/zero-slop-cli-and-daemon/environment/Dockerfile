FROM python:3.12-slim
RUN apt-get update && apt-get install -y --no-install-recommends git procps sqlite3 && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY workspace/ /workspace/
