ARG BASE=docker.io/library/ubuntu:26.04
FROM ${BASE}

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl libasound2-dev libclang-dev \
        libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev \
        gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-nice \
        libpipewire-0.3-dev pkg-config python3 xz-utils \
    && rm -rf /var/lib/apt/lists/*

ARG NODE_VERSION=24.23.0
RUN curl -fsSLo /var/tmp/node.tar.xz "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" \
    && echo '2fc22187ff0f84142061112bb34fa8e1f5161172f0735b8aa98ba45917fa2369  /var/tmp/node.tar.xz' | sha256sum -c - \
    && tar -xJf /var/tmp/node.tar.xz -C /usr/local --strip-components=1 \
    && rm /var/tmp/node.tar.xz

ENV RUSTUP_TOOLCHAIN=1.99.1 RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
ENV PATH=/opt/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -fsS https://sh.rustup.rs -o /tmp/rustup.sh \
    && sh /tmp/rustup.sh -y --no-modify-path --profile minimal --default-toolchain "$RUSTUP_TOOLCHAIN" \
    && rm /tmp/rustup.sh
