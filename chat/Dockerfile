FROM rust:1-slim-trixie AS build
WORKDIR /app
# Cache dependency builds separately from source changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src/bin && echo "fn main() {}" | tee src/main.rs src/bin/chat-load.rs && cargo build --release && rm -rf src
COPY src ./src
RUN touch src/main.rs src/bin/chat-load.rs && cargo build --release

FROM debian:trixie-slim
COPY --from=build /app/target/release/chat /app/target/release/chat-load /usr/local/bin/
CMD ["chat"]
