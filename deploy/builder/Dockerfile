FROM rust:1.99-bookworm AS recipe
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY deploy/builder/skeleton.sh /usr/local/bin/skeleton.sh
RUN sh /usr/local/bin/skeleton.sh /src /skeleton

FROM scratch AS skeleton
COPY --from=recipe /skeleton /

FROM rust:1.99-bookworm

ARG CARGO_ZIGBUILD_VERSION=0.24.0
ARG ZIGLANG_VERSION=0.17.1
ARG NEXTEST_VERSION=0.9.150
ARG NEXTEST_SHA256_AMD64=b0959bc64232974224cf9fb22c915845398c0e8668fa7831eb5b43fb1eef781f
ARG NEXTEST_SHA256_ARM64=9164568e9840c6509177086828ac7d3178c2d8feb0658b4d2bff62fa620e98c8

RUN echo 'Acquire::Retries "5";' >/etc/apt/apt.conf.d/80-build-retries \
 && apt-get update \
 && apt-get install -y --no-install-recommends jq python3-pip \
 && pip install --break-system-packages --no-cache-dir \
      "cargo-zigbuild==${CARGO_ZIGBUILD_VERSION}" "ziglang==${ZIGLANG_VERSION}" \
 && rm -rf /var/lib/apt/lists/* /etc/apt/apt.conf.d/80-build-retries

RUN rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
 && rustup component add clippy rustfmt

RUN case "$(dpkg --print-architecture)" in \
      amd64) arch=x86_64; sha=$NEXTEST_SHA256_AMD64 ;; \
      arm64) arch=aarch64; sha=$NEXTEST_SHA256_ARM64 ;; \
      *) echo "unsupported arch" >&2; exit 1 ;; \
    esac \
 && url="https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST_VERSION}/cargo-nextest-${NEXTEST_VERSION}-${arch}-unknown-linux-gnu.tar.gz" \
 && curl -fsSL --retry 5 --retry-all-errors -o /tmp/nextest.tar.gz "$url" \
 && echo "${sha}  /tmp/nextest.tar.gz" | sha256sum -c - \
 && tar -xzf /tmp/nextest.tar.gz -C /usr/local/bin cargo-nextest \
 && rm /tmp/nextest.tar.gz

RUN useradd --create-home --uid 1000 --shell /bin/bash builder \
 && chown builder:builder /usr/local/cargo \
 && install -d -o builder -g builder /cache/target

USER builder
RUN --mount=type=bind,from=skeleton,source=/,target=/opt/skeleton \
    cd /opt/skeleton \
 && CARGO_NET_RETRY=10 cargo fetch --locked
USER root

WORKDIR /src
