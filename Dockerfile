# Every generator but tcar, which has its own: docker build --build-arg GENERATOR=chartres .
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

EXPOSE 3000
ENTRYPOINT ["/app/generator"]
