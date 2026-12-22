# Les générateurs qui gèrent leurs perturbations, avec leur interface d'administration. À construire depuis la racine :
# docker build -f crates/disruptions/Dockerfile --build-arg GENERATOR=tcar .

# L'interface d'administration, la même pour tous.
FROM node:26.15.1-alpine AS admin_ui
WORKDIR /app

RUN npm install -g pnpm@12.30.1

COPY crates/disruptions/package.json crates/disruptions/pnpm-lock.yaml crates/disruptions/pnpm-workspace.yaml ./
COPY crates/disruptions/web/package.json ./web/
RUN pnpm install --frozen-lockfile --filter ./web

COPY crates/disruptions/web/ ./web/
RUN pnpm build:web

# ---

FROM rust:1.100-trixie AS builder
ARG GENERATOR
WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends cmake

COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release --locked -p "gtfsrt-$GENERATOR" -p gtfsrt-disruptions \
    && mkdir /out \
    && cp "target/release/gtfsrt-$GENERATOR" /out/generator \
    && cp target/release/build-road-graph /out/

# ---

FROM debian:trixie-slim AS runtime
ARG GENERATOR
LABEL gtfsrt.generator=$GENERATOR
WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /out/build-road-graph /usr/local/bin/
COPY --from=builder /out/generator ./
COPY --from=admin_ui /app/dist/admin-ui/ ./dist/admin-ui/

# Une « huge page » pèse jusqu'à 32 Mo sur certains serveurs ARM (pages de 16 Ko) : le noyau en gaspillerait.
ENV MIMALLOC_ALLOW_THP=0

EXPOSE 3000
CMD ["/app/generator"]
