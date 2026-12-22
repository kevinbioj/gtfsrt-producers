# À construire depuis la racine du dépôt : docker build -f generators/tcar/Dockerfile .

# L'interface d'administration.
FROM node:26.15.1-alpine AS admin_ui
WORKDIR /app

RUN npm install -g pnpm@12.30.1

COPY generators/tcar/package.json generators/tcar/pnpm-lock.yaml generators/tcar/pnpm-workspace.yaml ./
COPY generators/tcar/web/package.json ./web/
RUN pnpm install --frozen-lockfile --filter ./web

COPY generators/tcar/web/ ./web/
RUN pnpm build:web

# ---

FROM rust:1.100-trixie AS builder
WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends cmake

COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release --locked -p gtfsrt-tcar

# ---

FROM debian:trixie-slim AS runtime
LABEL gtfsrt.generator=tcar
WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/gtfsrt-tcar /app/target/release/build-road-graph /usr/local/bin/
COPY --from=admin_ui /app/dist/admin-ui/ ./dist/admin-ui/

# Une « huge page » pèse jusqu'à 32 Mo sur certains serveurs ARM (pages de 16 Ko) : le noyau en gaspillerait.
ENV MIMALLOC_ALLOW_THP=0

EXPOSE 3000
CMD ["gtfsrt-tcar"]
