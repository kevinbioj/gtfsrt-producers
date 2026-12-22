# Every generator but those that manage their disruptions (cf. crates/disruptions/Dockerfile): docker build --build-arg GENERATOR=chartres .
FROM rust:1.100-alpine AS builder
ARG GENERATOR
WORKDIR /app

RUN apk add --no-cache build-base cmake

COPY . .
# Generators configured by file read them from config/; the others get an empty folder.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release --locked -p "gtfsrt-$GENERATOR" \
    && mkdir -p /out/config \
    && cp "target/release/gtfsrt-$GENERATOR" /out/generator \
    && if [ -d "generators/$GENERATOR/config" ]; then cp -r "generators/$GENERATOR/config/." /out/config/; fi

# ---

FROM alpine:3 AS runtime
ARG GENERATOR
LABEL gtfsrt.generator=$GENERATOR
WORKDIR /app

RUN apk add --no-cache ca-certificates

COPY --from=builder /out/ ./

# Huge pages are up to 32 MB each on some ARM servers (16 KB pages): one of them would often back the few megabytes that a
# generator uses.
ENV MIMALLOC_ALLOW_THP=0

EXPOSE 3000
ENTRYPOINT ["/app/generator"]
