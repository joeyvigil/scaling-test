FROM rust:1-slim-trixie AS build
WORKDIR /app
# Cache dependency builds separately from source changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && cargo build --release && rm -rf src
COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM debian:trixie-slim
COPY --from=build /app/target/release/catalog /usr/local/bin/catalog
EXPOSE 8080
CMD ["catalog"]
