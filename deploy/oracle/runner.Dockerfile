FROM ghcr.io/actions/actions-runner:2.338.2@sha256:6d0b2d80d80f143f77dcb676e50920100bbb547e39e883454d57f45ab8c31300
USER root
RUN apt-get update && apt-get install -y --no-install-recommends openssh-client python3 git curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*
USER runner
WORKDIR /home/runner
ENTRYPOINT ["/bin/bash", "./run.sh"]
