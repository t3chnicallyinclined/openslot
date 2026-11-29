# Build a static musl binary, then ship it alone in an empty image.
FROM rust:1.93-alpine AS build
RUN apk add --no-cache musl-dev build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN cargo build --release --locked
# The data folder, so the volume starts out writable by the non-root user.
RUN mkdir /data

FROM scratch
COPY --from=build /src/target/release/openslot /openslot
COPY --from=build --chown=65532:65532 /data /data
USER 65532:65532
ENV BIND=0.0.0.0:8080 \
    BOOK_FILE=/data/bookings.json
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/openslot", "healthcheck"]
ENTRYPOINT ["/openslot"]
