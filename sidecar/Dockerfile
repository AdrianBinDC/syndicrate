FROM rust:1-bookworm AS build
WORKDIR /src

# Cache dependency compilation separately from source edits
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && echo "" > src/lib.rs \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
RUN touch src/lib.rs src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /home/syndicrate syndicrate \
    && mkdir -p /models \
    && chown syndicrate:syndicrate /models

COPY --from=build /src/target/release/syndicrate-ner /usr/local/bin/syndicrate-ner

ENV SYNDICRATE_NER_BIND=0.0.0.0:8090
ENV XDG_CACHE_HOME=/models
ENV RUST_LOG=syndicrate_ner=info,warn

VOLUME ["/models"]
EXPOSE 8090
USER syndicrate

ENTRYPOINT ["syndicrate-ner"]
