# Activity Timer — main server image (deploy on your server via Docker).
# Build:  docker build -t doomboom/activitytimer:latest .
# Push:   docker push doomboom/activitytimer:latest
# Run:    docker run -d -p 18445:5600 -v /mnt/apps/apps/activitytimer:/data doomboom/activitytimer:latest
#
# IMPORTANT — runtime identity: the container runs as NON-ROOT uid/gid
# 10001:10001 (user "activitytimer"). Any host directory bind-mounted at
# /data MUST be owned by (or writable for) that UID/GID, otherwise SQLite
# cannot create server.db (+ -wal/-shm). One-time host-side fix:
#   chown -R 10001:10001 /mnt/apps/apps/activitytimer
#   # or, keeping root ownership: setfacl -R -m u:10001:rwx <host-dir>
# A chmod inside the container CANNOT change host-side ownership/ACLs. The
# entrypoint pre-flight check below prints this hint on failure instead of
# letting SQLite die with a raw "unable to open database file".
#
# Multi-stage: compile the Rust server, ship a slim runtime with the embedded UI.
FROM rust:1-bookworm AS builder
WORKDIR /build

# The server crate embeds ../ui via rust-embed, so both must sit side by side.
COPY server/ ./server/
COPY ui/     ./ui/

RUN cargo build --release --manifest-path server/Cargo.toml

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Non-root runtime user — UID/GID pinned explicitly to 10001:10001 so the
# host-side ownership fix is deterministic (chown -R 10001:10001 <host-dir>).
RUN groupadd --gid 10001 activitytimer \
    && useradd --create-home --uid 10001 --gid 10001 activitytimer

COPY --from=builder /build/server/target/release/activity-timer-server /usr/local/bin/activity-timer-server

# Pre-flight entrypoint: verify the SQLite data dir is usable by uid 10001
# BEFORE the server starts; on failure print the exact host-side fix.
COPY <<'ENTRYPOINT' /usr/local/bin/docker-entrypoint.sh
#!/bin/sh
# Activity Timer container entrypoint — data-dir pre-flight check.
set -eu

DATA_DIR="/data"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--data-dir" ]; then
        DATA_DIR="$arg"
    fi
    prev="$arg"
done

if ! mkdir -p "$DATA_DIR" 2>/dev/null; then
    echo "ERROR: cannot create data directory '$DATA_DIR' as uid=$(id -u) gid=$(id -g)." >&2
    echo "Fix ownership of the HOST directory mounted here, e.g.:" >&2
    echo "  chown -R $(id -u):$(id -g) <host-dir>" >&2
    exit 1
fi

probe="$DATA_DIR/.write-probe.$$"
if ! touch "$probe" 2>/dev/null; then
    rm -f "$probe" 2>/dev/null || true
    echo "============================================================" >&2
    echo " ERROR: data directory '$DATA_DIR' is NOT writable by this container." >&2
    echo " The container runs as NON-ROOT uid=$(id -u) gid=$(id -g)." >&2
    echo " SQLite would fail with 'unable to open database file'. Instead," >&2
    echo " fix ownership/permissions of the HOST directory mounted at" >&2
    echo " '$DATA_DIR' (a chmod inside the container cannot change host ACLs):" >&2
    echo "" >&2
    echo "   chown -R $(id -u):$(id -g) <host-dir>" >&2
    echo "   # or, keeping root ownership:" >&2
    echo "   setfacl -R -m u:$(id -u):rwx <host-dir>" >&2
    echo "============================================================" >&2
    exit 1
fi
rm -f "$probe"

exec /usr/local/bin/activity-timer-server "$@"
ENTRYPOINT
RUN chmod 0755 /usr/local/bin/docker-entrypoint.sh

USER 10001:10001

ENV DATA_DIR=/data
VOLUME /data
EXPOSE 5600

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:5600/api/v2/health || exit 1

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["--host", "0.0.0.0", "--port", "5600", "--data-dir", "/data"]