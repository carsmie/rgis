# syntax=docker/dockerfile:1
# Build: docker build -t rgis .            (GDAL version: --build-arg GDAL_VERSION=3.13.3)
# Run:   docker run --rm -p 8000:8000 rgis            (serves demo/earth_local.qgs)
#        docker run --rm -p 8000:8000 -v /data:/data rgis -p /data/project.qgs 0.0.0.0:8000
#        GCS: -e GS_ACCESS_KEY_ID -e GS_SECRET_ACCESS_KEY … rgis --projects-dir /vsigs/bucket/prefix/ 0.0.0.0:8000

# Official GDAL images carry headers + gdal.pc, so build and runtime share one GDAL.
ARG GDAL_VERSION=3.13.3
FROM ghcr.io/osgeo/gdal:ubuntu-small-${GDAL_VERSION} AS build
ARG RUST_VERSION=1.98.1
# libclang-dev: bindgen for gdal-sys needs clang's builtin headers (stddef.h).
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential libclang-dev libssl-dev pkg-config curl ca-certificates \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain ${RUST_VERSION}
WORKDIR /src
# Dependencies in their own layer, rebuilt only on Cargo.toml/Cargo.lock or GDAL base changes: CI's
# cache (cache-to: gha) keeps layers, not cache mounts; with mounts every release recompiled them
# (~5 of ~6 min).
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src
COPY . .
# Only rgis itself compiles here; target/ is dropped so this layer stays small in the cache.
RUN touch src/main.rs src/lib.rs \
 && cargo build --release --locked \
 && cp target/release/rgis /usr/local/bin/rgis \
 && rm -rf target

# Extra fonts, empty unless a build supplies them: `docker build --build-context extra-fonts=<dir>
# .` (tnt-rgis passes Kartverket's map fonts, which aren't in this repository).
FROM scratch AS extra-fonts

FROM ghcr.io/osgeo/gdal:ubuntu-small-${GDAL_VERSION}
# Cache-buster for the upgrade below: unchanged instruction + base digest let a layer cache (CI's
# cache-from: gha) replay a months-old upgrade, so Trivy saw fixed CVEs. CI passes the build date.
ARG APT_UPGRADE_STAMP=
# The tnt-qgis image's font packages (minus CJK), so labels resolve to the same faces; Kartverket's
# own come via extra-fonts. Qt falls back to fontconfig's sans-serif (Noto Sans), rgis to
# RGIS_LABEL_FONT.
# Python (GDAL's Python bindings + numpy) is unused: rgis links libgdal only, which doesn't need it.
RUN echo "apt upgrade ${APT_UPGRADE_STAMP:-uncached}" \
 && apt-get update \
 && apt-get purge -y --auto-remove python-is-python3 python3 python3-minimal python3-numpy \
      python3-numpy-dev python3.14 python3.14-minimal libpython3-stdlib libpython3.14 \
      libpython3.14-minimal libpython3.14-stdlib \
 && rm -rf /usr/lib/python3 /usr/lib/python3.14 /usr/local/lib/python3* \
 && apt-get upgrade -y --no-install-recommends \
 && apt-get install -y --no-install-recommends libtcmalloc-minimal4t64 \
      fonts-dejavu fonts-dejavu-core fonts-dejavu-extra \
      fonts-liberation fonts-liberation2 fonts-open-sans fonts-noto-core fonts-noto-extra \
      fonts-noto-mono fonts-noto-ui-core fonts-noto-ui-extra fonts-roboto fonts-vollkorn fonts-ebgaramond \
 && rm -rf /var/lib/apt/lists/* \
 && rm -rf /usr/bin/pebble /var/lib/pebble
RUN apt-get update \
 && apt-get install -y --only-upgrade --no-install-recommends ca-certificates libbrotli1 \
 && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' ca-certificates)" ge 20260816 \
 && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libbrotli1)" ge 1.2.0-3ubuntu0.1 \
 && rm -rf /var/lib/apt/lists/*
ENV RGIS_LABEL_FONT="Noto Sans"
# tcmalloc, explicit rather than via the GDAL base image: Oslo replay on 7 cores 180 req/s / 640 MB
# vs glibc 154 / 1205 (default arenas), 85 / 695 (2 arenas). The build fails if it goes missing.
RUN ldconfig -p | grep -q libtcmalloc_minimal.so.4
ENV LD_PRELOAD=libtcmalloc_minimal.so.4
# GDAL (rasters, /vsigs/): the block cache defaults to 5 % of the RAM GDAL sees, possibly the node's
# rather than the pod's limit (a GEBCO read kept ~500 MB); the rest matches tnt-qgis: HTTP/2, no
# sidecar probing on open, retries.
ENV GDAL_CACHEMAX=256 \
    GDAL_HTTP_VERSION=2 \
    GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR \
    GDAL_HTTP_MAX_RETRY=3 \
    GDAL_HTTP_RETRY_DELAY=1 \
    GDAL_PAM_ENABLED=NO
COPY --from=extra-fonts / /usr/local/share/fonts/rgis/
COPY --from=build /usr/local/bin/rgis /usr/local/bin/rgis
COPY demo /opt/rgis/demo
RUN useradd --uid 10001 --no-create-home rgis
USER rgis
WORKDIR /opt/rgis
EXPOSE 8000
ENTRYPOINT ["rgis"]
CMD ["-p", "demo/earth_local.qgs", "0.0.0.0:8000"]
