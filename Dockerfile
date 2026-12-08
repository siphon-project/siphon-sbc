# siphon-sbc in one image: the controller binary on a minimal runtime, run as a non-root user.

FROM rust:1.100.0-bookworm@sha256:75d26c23c24cc6ea1cdabf0714a6bff8fd7bf3248716043fd7ae86dac7f41b94 AS build
# rust-toolchain.toml says `stable`, which would make rustup fetch a toolchain at build time; the
# image's own is the one to use.
ENV RUSTUP_TOOLCHAIN=1.100.0
WORKDIR /src
# Build the dependency graph first, against stub sources and the lockfile, so a source-only change
# reuses this layer.
COPY Cargo.toml Cargo.lock rust-toolchain.toml clippy.toml ./
COPY crates/siphon-sbc/Cargo.toml crates/siphon-sbc/
COPY crates/siphon-sbc-api/Cargo.toml crates/siphon-sbc-api/
COPY crates/siphon-sbc-core/Cargo.toml crates/siphon-sbc-core/
COPY crates/siphon-sbc-routing/Cargo.toml crates/siphon-sbc-routing/
RUN mkdir -p crates/siphon-sbc/src crates/siphon-sbc-api/src crates/siphon-sbc-core/src crates/siphon-sbc-routing/src \
    && echo 'fn main() {}' > crates/siphon-sbc/src/main.rs \
    && touch crates/siphon-sbc-api/src/lib.rs crates/siphon-sbc-core/src/lib.rs crates/siphon-sbc-routing/src/lib.rs \
    && cargo build --release --locked --bin siphon-sbc
COPY crates/ crates/
RUN touch crates/*/src/lib.rs crates/siphon-sbc/src/main.rs \
    && cargo build --release --locked --bin siphon-sbc \
    && strip target/release/siphon-sbc

# distroless/cc rather than debian-slim: the binary is dynamically linked against glibc and libgcc and
# needs nothing else (the database CA comes from a mounted file or the roots compiled into the
# binary), so there is no shell, package manager or other binary in the image to attack or to patch.
FROM gcr.io/distroless/cc-debian12@sha256:e5d81ddde149641e2a9ba55be4545bc125c67de07508b03ba4c22e6eb0ded5aa AS runtime
COPY --from=build /src/target/release/siphon-sbc /usr/local/bin/siphon-sbc
# A numeric user, so a cluster can check runAsNonRoot without reading /etc/passwd.
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/siphon-sbc"]
CMD ["serve", "--config", "/etc/siphon-sbc/config.yaml"]
