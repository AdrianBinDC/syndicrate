FROM rust:1-bookworm AS build
WORKDIR /src

# Cache dependency compilation separately from source edits
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs && cargo build --release --locked && rm -rf src

COPY src ./src
COPY skills ./skills
RUN touch src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /home/syndicrate syndicrate \
    && mkdir -p /data \
    && chown syndicrate:syndicrate /data

COPY --from=build /src/target/release/syndicrate /usr/local/bin/syndicrate
COPY skills /usr/share/syndicrate/skills

ENV SYNDICRATE_DB_PATH=/data/syndicrate.db
ENV SYNDICRATE_BIND=0.0.0.0:8088
ENV SYNDICRATE_SKILLS_DIR=/usr/share/syndicrate/skills
ENV RUST_LOG=syndicrate=info,warn

VOLUME ["/data"]
EXPOSE 8088
USER syndicrate

ENTRYPOINT ["syndicrate"]
