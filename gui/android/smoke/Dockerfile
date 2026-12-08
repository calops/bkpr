FROM ubuntu:24.04
ARG FIXTURE_UID
ARG FIXTURE_GID
RUN apt-get -qq update && DEBIAN_FRONTEND=noninteractive apt-get -qq install --no-install-recommends \
        ca-certificates openssh-server python3-pil tesseract-ocr tesseract-ocr-eng \
    && rm -rf /var/lib/apt/lists/* /etc/ssh/ssh_host_* \
    && userdel ubuntu && groupadd --non-unique --gid "$FIXTURE_GID" bkpr-fixture \
    && useradd --uid "$FIXTURE_UID" --gid bkpr-fixture --no-create-home --home-dir /tmp/bkpr-fixture-home \
        --shell /tmp/bkpr-fixture-home/login bkpr-fixture \
    && mkdir -p /run/sshd
USER bkpr-fixture
WORKDIR /src
ENTRYPOINT ["/usr/bin/python3", "-I", "gui/transport-smoke/run.py", "--container-fixture", "--sshd", "/usr/sbin/sshd"]
