FROM rust:1.94.1-bookworm@sha256:6ae102bdbf528294bc79ad6e1fae682f6f7c2a6e6621506ba959f9685b308a55 AS build
RUN apt-get update && apt-get install -y --no-install-recommends clang libclang-dev cmake pkg-config && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src/ ./src/
COPY tests/ ./tests/
COPY vendor/ ./vendor/
ENV CARGO_BUILD_JOBS=3
FROM build AS validation
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/build/target cargo fmt --package ord-metaprotocols -- --check && cargo test --locked --all-targets && cargo clippy --locked --all-targets --no-deps -- -D warnings
FROM build AS release
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/build/target cargo build --locked --release --bin ord-metaprotocols && install -D target/release/ord-metaprotocols /out/ord-metaprotocols
FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libstdc++6 && rm -rf /var/lib/apt/lists/*
COPY --from=release /out/ord-metaprotocols /usr/local/bin/ord-metaprotocols
COPY LICENSE.txt THIRD_PARTY.md /usr/share/doc/ord-metaprotocols/
COPY docs/licenses/ /usr/share/doc/ord-metaprotocols/licenses/
ENTRYPOINT ["/usr/local/bin/ord-metaprotocols"]
CMD ["run"]
