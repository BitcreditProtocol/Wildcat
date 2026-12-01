ARG WILDCAT_BASE_IMAGE=wildcat/base-image
FROM ${WILDCAT_BASE_IMAGE} AS rust-builder

##############################
## Create image
##############################
FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install --quiet --no-install-recommends --no-install-suggests --yes openssl curl ca-certificates \
    && apt-get clean \
    && rm --recursive --force /var/lib/apt/lists/*

WORKDIR /quote-service
COPY --from=rust-builder /wildcat/target/release/bcr-wdc-quote-service .
COPY --from=rust-builder /wildcat/target/release/quote-migrate ./migrate

# Expose web server port
EXPOSE 3338

ENTRYPOINT ["/quote-service/bcr-wdc-quote-service"]
