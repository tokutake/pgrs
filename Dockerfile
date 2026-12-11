# pgrs server image with object storage (S3 / R2 / MinIO) support.
#
#   docker build -t pgrs .
#   docker run -p 5432:5432 -p 8080:8080 -e PGRS_STORE=s3://bucket/db \
#     -e AWS_ACCESS_KEY_ID=... -e AWS_SECRET_ACCESS_KEY=... pgrs
#
# The same image is the primary and the read replicas: set PGRS_REPLICA=1
# on the replicas.
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --features s3 --bin pgrs && mkdir /empty

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/pgrs /usr/local/bin/pgrs
# Listen on every interface; 5432 = PostgreSQL protocol, 8080 = HTTP API.
ENV PGRS_HOST=0.0.0.0 \
    PGRS_HTTP_PORT=8080
EXPOSE 5432 8080
# Without PGRS_STORE the data lives in /data (mount a volume there).
COPY --from=build --chown=65532:65532 /empty /data
WORKDIR /
VOLUME /data
ENTRYPOINT ["/usr/local/bin/pgrs"]
