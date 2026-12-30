FROM rust:1.88-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/tautog-relay /usr/local/bin/tautog-relay
ENV TAUTOG_LISTEN=0.0.0.0:8080
EXPOSE 8080
USER 65534
ENTRYPOINT ["/usr/local/bin/tautog-relay"]
