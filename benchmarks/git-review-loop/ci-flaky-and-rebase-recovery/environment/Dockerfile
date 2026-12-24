FROM python:3.12-slim
RUN apt-get update && apt-get install -y --no-install-recommends git util-linux \
    && rm -rf /var/lib/apt/lists/* && useradd -m developer
WORKDIR /workspace
COPY workspace/ ./
ENTRYPOINT ["/bin/bash", "/workspace/entrypoint"]
CMD ["bash"]
