ARG BASE_IMAGE=ubuntu:26.04
FROM ${BASE_IMAGE}

RUN apt-get update && \
    apt-get install -y --no-install-recommends btrfs-progs jq util-linux && \
    rm -rf /var/lib/apt/lists/* && useradd --create-home proof

COPY bin/ /usr/local/bin/
COPY proof/ /proof/

# Detect a runtime image older than the glibc used by the host builds.
RUN oxidepm --version && oxidepmd --version && guard-status-schema-test --list

USER proof
WORKDIR /home/proof
ENTRYPOINT ["bash", "/proof/run-scenarios.sh"]
