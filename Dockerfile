# Activity Timer — main server image (deploy on your server via Docker). v2.1.2
# Build:  docker build -t doomboom/activitytimer:v2.1.2 .
#         docker tag  doomboom/activitytimer:v2.1.2 doomboom/activitytimer:latest
# Push:   docker push doomboom/activitytimer:v2.1.2 && docker push doomboom/activitytimer:latest
# Run:    docker run -d -p 18445:5600 -v /mnt/apps/apps/activitytimer:/data doomboom/activitytimer:latest
#
# Runtime identity — NO manual host-side ownership commands needed. The container
# starts as root for the entrypoint, which (like the official postgres/mysql/redis
# images) creates + chowns the data dir to the app user 10001:10001 ("activitytimer")
# and then drops privileges via setpriv before exec'ing the server. The SERVER
# process runs as uid/gid 10001, so SQLite can create server.db (+ -wal/-shm) even
# on a root-owned bind mount. A clear error is printed only if the dir is still
# unwritable after the self-fix (e.g. read-only mount / NFS root_squash).
#
# Multi-stage: compile the Rust server, ship a slim runtime with the embedded UI.
FROM rust:1-bookworm AS builder
WORKDIR /build

# The server crate embeds ../ui via rust-embed, so both must sit side by side.
COPY server/ ./server/
COPY ui/     ./ui/

RUN cargo build --release --manifest-path server/Cargo.toml

FROM debian:bookworm-slim
# util-linux provides setpriv (privilege drop — same role gosu plays in the
# official postgres image); curl backs the HEALTHCHECK. Kept minimal.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl util-linux \
    && rm -rf /var/lib/apt/lists/*

# App user — UID/GID pinned explicitly to 10001:10001 so the entrypoint's
# self-chown is deterministic. The container itself starts as ROOT; only the
# server process drops to this identity (see entrypoint below).
RUN groupadd --gid 10001 activitytimer \
    && useradd --create-home --uid 10001 --gid 10001 activitytimer

COPY --from=builder /build/server/target/release/activity-timer-server /usr/local/bin/activity-timer-server

# Entrypoint (docker-library/postgres pattern): run as root, mkdir + best-effort
# chown of the data dir to the app user, verify it is writable AS that user, then
# drop privileges (setpriv --reuid/--regid) and exec the server.
COPY <<'ENTRYPOINT' /usr/local/bin/docker-entrypoint.sh
#!/bin/sh
# Activity Timer container entrypoint — self-fixes data-dir ownership at startup,
# then drops to uid/gid 10001 before exec'ing the server. No host chown needed.
set -eu

RUN_UID=10001
RUN_GID=10001
SERVER=/usr/local/bin/activity-timer-server

# Parse --data-dir out of the args (default /data).
DATA_DIR="/data"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--data-dir" ]; then
        DATA_DIR="$arg"
    fi
    prev="$arg"
done

# Create the data dir as root (works on fresh/empty mounts).
if ! mkdir -p "$DATA_DIR" 2>/dev/null; then
    echo "ERROR: cannot create data directory '$DATA_DIR' (uid=$(id -u) gid=$(id -g))." >&2
    echo "The mount appears read-only, or its parent path is not writable." >&2
    exit 1
fi

# Root entrypoint: best-effort self-fix of ownership — exactly what the official
# postgres image does for PGDATA ("find $PGDATA \! -user postgres -exec chown ...")
# before dropping privileges. Failures are ignored here (e.g. NFS root_squash);
# the write probe below decides whether we can proceed.
if [ "$(id -u)" = "0" ]; then
    chown -R "$RUN_UID":"$RUN_GID" "$DATA_DIR" 2>/dev/null || true
fi

# Verify the SERVER user can actually write here AFTER the self-chown. If this
# still fails, no in-container fix exists (read-only mount / root_squash export).
probe="$DATA_DIR/.write-probe.$$"
if [ "$(id -u)" = "0" ]; then
    if ! setpriv --reuid="$RUN_UID" --regid="$RUN_GID" --clear-groups touch "$probe" 2>/dev/null; then
        rm -f "$probe" 2>/dev/null || true
        echo "============================================================" >&2
        echo " ERROR: data directory '$DATA_DIR' is still NOT writable by the" >&2
        echo " server user (uid=$RUN_UID gid=$RUN_GID) after the automatic" >&2
        echo " ownership fix. This usually means the mount is read-only, or an" >&2
        echo " NFS export with root_squash — remount it writable (or disable" >&2
        echo " root_squash); no command inside the container can change that." >&2
        echo "============================================================" >&2
        exit 1
    fi
else
    if ! touch "$probe" 2>/dev/null; then
        rm -f "$probe" 2>/dev/null || true
        echo "ERROR: data directory '$DATA_DIR' is not writable (uid=$(id -u) gid=$(id -g))." >&2
        exit 1
    fi
fi
rm -f "$probe"

# Drop privileges and exec the server — postgres does `exec gosu postgres ...`;
# we use setpriv from util-linux (no extra download, same effect). If the
# container was started with --user already non-root, just exec directly.
if [ "$(id -u)" = "0" ]; then
    exec setpriv --reuid="$RUN_UID" --regid="$RUN_GID" --clear-groups "$SERVER" "$@"
fi
exec "$SERVER" "$@"
ENTRYPOINT
RUN chmod 0755 /usr/local/bin/docker-entrypoint.sh

# NOTE: no USER directive — the container starts as root so the entrypoint can
# chown the data dir; the server process itself drops to 10001:10001 via setpriv.

ENV DATA_DIR=/data
VOLUME /data
EXPOSE 5600

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:5600/api/v2/health || exit 1

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["--host", "0.0.0.0", "--port", "5600", "--data-dir", "/data"]