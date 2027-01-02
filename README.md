# gtfsrt

Les générateurs GTFS-RT de Bus Tracker, en Rust.

| Générateur | Port (serveur) | Variables |
|---|---|---|
| `chartres` | 50017 | |
| `cts` | 50004 | `API_TOKEN` (obligatoire) |
| `dunkerque` | 50018 | |
| `hawk` : `ficibus`, `amelys`, `chateauroux`, `niort`, `dreux`, `morlaix`, `vitre`, `roanne` | 50005, 50007, 50010, 50011, 50012, 50014, 50015, 50021 | |
| `lia` | 50002 | facultatives |
| `limoges` | 50019 | |
| `nomad3d` | 50022 | facultatives, dont `BOUBET_API_KEY` |
| `star` (métro) | 50023 | |
| `tango` | 50009 | facultatives |
| `tcar` | 50001 | facultatives, dont `ANTHROPIC_API_KEY` et l'accès à `/admin` |
| `tcl` | 50008 | `API_CREDENTIALS` (obligatoire) |
| `twisto` | 50020 | `SIRI_ENDPOINT`, `REQUESTOR_REF`, `SIRI_API_KEY` |

- `crates/common` : ce qu'ils partagent (encodage GTFS-RT, serveur, limiteur, client HTTP, lecture du GTFS, exécution).
- `crates/disruptions` : la gestion des perturbations et son administration, pour ceux qui en ont une
  (`tcar`). Leur image se construit avec son `Dockerfile` ; celle des autres, avec celui de la racine.
- `generators/<nom>` : ce qui est propre à chacun.
- `Cargo.toml` : toutes les versions des dépendances. Un générateur ne choisit que les fonctionnalités qu'il ajoute.
- `env/<nom>.env.example` : les variables, à copier dans `env/<nom>.env`.

## Développer

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run --release -p gtfsrt-chartres
cargo run --release -p gtfsrt-hawk -- vitre      # depuis generators/hawk, pour son dossier config/
docker compose up --build chartres
```

`tcar` publie aussi l'état des ascenseurs et escalators du métro sur `/equipments.json`, d'après le code que portent les
titres des infos trafic. L'inventaire est dans `generators/tcar/src/equipments.rs` ; une alerte sans code connu est
signalée dans les logs.

L'interface d'administration est commune, dans `crates/disruptions/web` :

```sh
cd crates/disruptions && pnpm install && pnpm build:web
ADMIN_UI_DIR=crates/disruptions/dist/admin-ui cargo run --release -p gtfsrt-tcar    # depuis la racine, puis /admin
```

Pour la modifier, `pnpm dev` la sert sur <http://localhost:5173/admin/> et relaie l'API au générateur lancé à côté.

Toujours compiler un exécutable avec `-p` : sans cela, il embarque aussi les fonctionnalités que demandent les autres.

### Ajouter un générateur

1. Le dossier `generators/<nom>`, avec un paquet nommé `gtfsrt-<nom>`.
2. Son service dans `compose.yaml`, avec l'image `ghcr.io/kevinbioj/gtfsrt-<nom>:${<NOM>_TAG:-local}` et
   `logging: *logging` pour la rotation des logs.

La CI le trouve d'elle-même.

### Gérer les perturbations d'un réseau

L'administration (`/admin`) règle les infos trafic, les déviations et les arrêts provisoires. Seul `tcar` l'a pour
l'instant ; [ce guide](docs/perturbations.md) explique comment en doter un autre générateur.

## CI/CD

À chaque push sur `main`, une fois les tests passés, `scripts/images.py` calcule l'empreinte de chaque générateur : ses
fichiers, les crates communes et les dépendances qu'il utilise, son Dockerfile. Cette empreinte est le tag de son image.
Seules les images absentes de GHCR sont construites : modifier `tcl` ne reconstruit que `tcl`, modifier `crates/common`
les reconstruit toutes, et revenir en arrière ne reconstruit rien.

Le déploiement envoie ensuite `compose.yaml` et les tags au serveur, où Compose ne recrée que les conteneurs dont
l'image ou les réglages ont changé. Il ne touche qu'aux générateurs **déjà lancés** : le premier démarrage se fait à la
main.

Les conteneurs tournent sous l'utilisateur 1001, `bustracker` sur le serveur (`user` dans `compose.yaml`).

Pour rafraîchir les images de base sans rien changer d'autre : lancer le workflow à la main avec « rebuild ».

### Réglages du dépôt GitHub

Sans `DEPLOY_HOST`, les images sont publiées mais rien n'est déployé.

| | Nom | Valeur |
|---|---|---|
| Variable | `DEPLOY_HOST`, `DEPLOY_USER` | le serveur, et un utilisateur qui a accès à Docker |
| Variable | `DEPLOY_PATH` | un dossier existant, réservé à ce dépôt (son `.env` est réécrit à chaque fois) |
| Variable | `DEPLOY_PORT` | facultative, 22 par défaut |
| Variable | `DEPLOY_KNOWN_HOSTS` | la sortie de `ssh-keyscan <serveur>`, à vérifier |
| Secret | `DEPLOY_SSH_KEY` | la clé privée |

Les images sont en `linux/arm64`, comme le serveur : en changer se fait dans `scripts/images.py` (`PLATFORM`) et dans le
workflow (`runs-on` de `build`). Elles sont publiques : le serveur n'a pas besoin de s'identifier auprès de GHCR.

### Reprendre un producteur depuis son ancien dépôt

Une fois le premier déploiement passé, dans `DEPLOY_PATH` :

1. Créer `env/<nom>.env` à partir de l'ancien `.env`.
2. Arrêter l'ancien : `docker compose down` dans son dossier (les noms de conteneurs et les ports sont les mêmes).
3. Une fois l'ancien arrêté, copier ses données :
   - `nomad3d` : `data/` vers `data/nomad3d/` ;
   - `tcar` : `.cache/` en entier, fichiers `-wal` compris, vers `data/tcar/.cache/`, et `.state.json` vers
     `data/tcar/.state.json`. Pour partir de zéro, `touch data/tcar/.state.json`.
4. Donner ces données à l'utilisateur des conteneurs : `sudo chown -R 1001:1001 data`.
5. `docker compose up -d <nom>`.

Les huit réseaux Hawk se lancent chacun sous leur nom : `docker compose up -d vitre`.
