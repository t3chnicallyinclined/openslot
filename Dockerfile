# Build a static musl binary, then ship it alone in an empty image.
#
# The builder is pinned by digest (the multi-arch index of rust:1.93-alpine, read from the Docker registry
# on 2026-11-29) so a build is the same build. Only the compiler comes from this image: the final image
# is `scratch`, so a stale base image carries no OS packages into what ships. To update the compiler,
# look up the new digest (`docker buildx imagetools inspect rust:<version>-alpine`) and change it here.
FROM rust:1.93-alpine@sha256:4fec02de605563c297c78a31064c8335bc004fa2b0bf406b1b99441da64e2d2d AS build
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
