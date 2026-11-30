# Build a static musl binary, then ship it alone in an empty image.
#
# The compiler always runs on the machine doing the build and cross-compiles for the platform asked for
# (the xx helper sets up the C toolchain for it), so the arm64 image is not built under emulation.
#
# Both images are pinned by digest (the multi-arch indexes of rust:1.93-alpine and tonistiigi/xx:1.9.0,
# read from the Docker registry on 2026-11-29 and 2026-11-30) so a build is the same build. Only the
# compiler comes from them: the final image is `scratch`, so a stale base image carries no OS packages
# into what ships. To update one, look up the new digest (`docker buildx imagetools inspect <image>`)
# and change it here.
FROM --platform=$BUILDPLATFORM tonistiigi/xx:1.9.0@sha256:c64defb9ed5a91eacb37f96ccc3d4cd72521c4bd18d5442905b95e2226b0e707 AS xx
FROM --platform=$BUILDPLATFORM rust:1.93-alpine@sha256:4fec02de605563c297c78a31064c8335bc004fa2b0bf406b1b99441da64e2d2d AS build
COPY --from=xx / /
RUN apk add --no-cache musl-dev build-base clang lld
ARG TARGETPLATFORM
RUN xx-apk add --no-cache musl-dev gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN xx-cargo build --release --locked --target-dir /out \
    && cp "/out/$(xx-cargo --print-target-triple)/release/openslot" /openslot \
    && xx-verify --static /openslot
# The data folder, so the volume starts out writable by the non-root user.
RUN mkdir /data

FROM scratch
COPY --from=build /openslot /openslot
COPY --from=build --chown=65532:65532 /data /data
USER 65532:65532
ENV BIND=0.0.0.0:8080 \
    BOOK_FILE=/data/bookings.json
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/openslot", "healthcheck"]
ENTRYPOINT ["/openslot"]
