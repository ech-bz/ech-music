FROM docker.io/lukemathwalker/cargo-chef:0.1.77-rust-1.94.1-slim-bookworm AS cargo-chef

FROM docker.io/library/rust:1.100.1-slim-bookworm AS chef
WORKDIR /src
COPY --from=cargo-chef /usr/local/cargo/bin/cargo-chef /usr/local/cargo/bin/cargo-chef

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS server-build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --locked --release --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/
RUN cargo build --locked --release

FROM docker.io/library/python:3.14-slim AS server
WORKDIR /usr/local/share/ech-music
COPY catalogue/requirements.txt ./
RUN python -m pip install --no-cache-dir --disable-pip-version-check -r requirements.txt
COPY catalogue/server.py ./
COPY --from=server-build /src/target/release/ech-music /usr/local/bin/ech-music
USER 65532:65532
ENV ECH_MUSIC_BIND=0.0.0.0 \
    ECH_MUSIC_CATALOGUE_SCRIPT=/usr/local/share/ech-music/server.py \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUTF8=1
EXPOSE 8731
ENTRYPOINT ["/usr/local/bin/ech-music"]
