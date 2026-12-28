FROM rust:1-bookworm AS build
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
RUN useradd --create-home --shell /usr/sbin/nologin imgbridge
COPY --from=build /app/target/release/imgbridge /usr/local/bin/imgbridge
ENV PORT=3000
EXPOSE 3000
USER imgbridge
CMD ["imgbridge"]
