FROM ghcr.io/actions/actions-runner:2.339.1@sha256:c42d2486c3e48af611257202bf1616cceaa916d5b56d5a1c84a5a138d206e84f
USER root
RUN apt-get update && apt-get install -y --no-install-recommends openssh-client python3 git curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*
USER runner
WORKDIR /home/runner
ENTRYPOINT ["/bin/bash", "./run.sh"]
