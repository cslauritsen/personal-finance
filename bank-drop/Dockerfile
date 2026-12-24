# Build from the repository root (the workspace holds Cargo.lock):
#   docker build -f bank-drop/Dockerfile -t bank-drop .
# or use bank-drop/compose.yaml.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY bank-drop ./bank-drop
# rusqlite builds its bundled SQLite with the C compiler that this image already has.
RUN cargo build --release --locked -p bank-drop \
 && strip target/release/bank-drop

FROM debian:bookworm-slim
# Same uid/gid as the compose file's `user:`; change both to match who owns the volumes.
RUN groupadd --system --gid 10001 bankdrop \
 && useradd --system --uid 10001 --gid bankdrop --no-create-home --shell /usr/sbin/nologin bankdrop
COPY --from=build /src/target/release/bank-drop /usr/local/bin/bank-drop
USER bankdrop
# The store (raw files, bank.db, profiles.toml, decisions.toml) lives on a volume.
ENV BANK_DROP_STORE=/data \
    BANK_DROP_HTTP=0.0.0.0:1214
VOLUME ["/data"]
EXPOSE 1214
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/bank-drop", "health"]
ENTRYPOINT ["/usr/local/bin/bank-drop"]
CMD ["serve"]
