# Gérer les perturbations d'un réseau

`crates/disruptions` donne à un générateur une administration, sur `/admin`, pour régler ce qu'il publie des
perturbations : infos trafic, déviations dessinées sur la carte, arrêts provisoires, arrêts et départs supprimés.

Seul `tcar` s'en sert aujourd'hui. Ce guide explique comment en doter un autre générateur. Il a été suivi pour `lia` en
décembre 2026, puis LiA a été remis comme avant : le module y fonctionnait, rien ne s'y oppose.

- [Avant de commencer](#avant-de-commencer)
- [Le code](#le-code)
- [L'image et le service](#limage-et-le-service)
- [Sur le serveur](#sur-le-serveur)
- [L'analyse par l'IA](#lanalyse-par-lia)
- [Vérifier](#vérifier)
- [Pièges connus](#pièges-connus)
- [Réseaux candidats](#réseaux-candidats)

## Avant de commencer

Il faut :

- **un GTFS** avec `trips.txt`, `stop_times.txt`, `routes.txt`, un calendrier et, pour dessiner des déviations,
  `shapes.txt` ;
- **des trip updates** dont les `trip_id` et les `stop_id` sont ceux de ce GTFS ;
- au mieux, **une source d'infos trafic**. Sans elle, tout se saisit à la main.

Ce que cela coûte : le GTFS y est lu bien plus en détail. LiA (10 000 courses) est passé de 5,5 à 25 Mo au repos, et à une
soixantaine après le premier accrochage d'un tracé aux rues. Les générateurs qui n'utilisent pas la crate ne paient rien :
ni leur image ni leur empreinte n'en dépendent.

## Le code

Les exemples forment un générateur complet, `exemple`, qui relaie les trip updates d'un exploitant.

### 1. Les dépendances

Dans `generators/exemple/Cargo.toml` :

```toml
[dependencies]
anyhow.workspace = true
axum.workspace = true
gtfsrt-common = { workspace = true, features = ["gtfs"] }
gtfsrt-disruptions.workspace = true
prost.workspace = true
reqwest.workspace = true
rustc-hash.workspace = true
tokio = { workspace = true, features = ["sync"] }
```

C'est cette dépendance, et elle seule, qui fait embarquer le module et son interface dans l'image.

### 2. L'identité du réseau

```rust
// generators/exemple/src/config.rs
use gtfsrt_disruptions::{ActivePeriod, Logo, Settings, network::Networks};

/// L'`agency_id` du GTFS.
pub const NETWORK: &str = "EXEMPLE";
pub const NETWORKS: Networks = Networks::Single(NETWORK);

pub const SETTINGS: Settings = Settings {
    name: "Exemple",
    logo: Logo::Url("https://storage.googleapis.com/bus-tracker-assets/networks/default/lia.svg"),
    center: [49.4944, 0.1079],
    sections: &[],
    active_period: ActivePeriod::Impact,
    alert_prompt: include_str!("alert-prompt.md"),
    served_stops: &[],
};

pub const GTFS_URL: &str = "https://gtfs.bus-tracker.fr/076-lia.zip";
pub const TRIP_UPDATES_URL: &str = "https://opendata.transports-lia.fr/gtfs-rt/TripUpdate.pb";
/// Les pictogrammes des lignes, d'après Bus Tracker.
pub const LINE_CARTRIDGES_URL: &str = "https://bus-tracker.fr/api/networks/3?withDetails=true";
```

| Réglage | Ce qu'il faut y mettre |
|---|---|
| `NETWORKS` | `Single("AGENCE")` si le GTFS ne décrit qu'un réseau, dont les identifiants sont nus (`C1`, `FUNI`). `Prefixed` si chaque identifiant porte le sien (`TCAR:90`, `TAE:F9`). |
| `name` | Le nom affiché. Avec `Prefixed`, ce doit être le préfixe du réseau principal. |
| `logo` | `Logo::Url`, ou `Logo::Image` pour un fichier embarqué (`include_bytes!`). Il n'a pas à être carré. |
| `center` | Là où s'ouvre la carte : latitude, longitude. Les saisies ne sont acceptées qu'entre 48 et 51° N et entre 1° O et 3° E (`LATITUDE_RANGE`, `LONGITUDE_RANGE` dans `detours/admin/input.rs`) : à élargir pour un réseau d'ailleurs. |
| `sections` | Les sections propres au générateur (cf. [plus bas](#ajouter-ses-propres-sections)). Vide, en général. |
| `active_period` | Ce que dit ce champ déprécié, que beaucoup de consommateurs lisent encore : `Impact`, quand la perturbation a cours ; `Communication`, quand l'info s'affiche. Pour un générateur qui publiait déjà des infos trafic, garder le sens qu'il lui donnait. |
| `alert_prompt` | Les consignes de l'IA (cf. [L'analyse par l'IA](#lanalyse-par-lia)). `""` tant qu'elle ne sert pas. |
| `served_stops` | Des arrêts à garder desservis malgré une info trafic précise. Vide au départ. |

Une ligne sans pictogramme prend un cartouche à ses couleurs du GTFS : rien à prévoir.

### 3. L'état du générateur

Il garde le dernier relevé tel que reçu : c'est ce qui permet de republier dès qu'une saisie est enregistrée, sans attendre
le relevé suivant.

```rust
// generators/exemple/src/producer.rs
use std::sync::Arc;

use anyhow::Result;
use axum::body::Bytes;
use gtfsrt_common::{
    feed::{Kind, Published, SectionBuilder},
    gtfs_rt::FeedMessage,
    runtime,
};
use gtfsrt_disruptions::{
    Disruptions, FeedClock, Host,
    gtfs_rt::{
        disrupted_trips::disrupt_trip, scheduled_trips::scheduled_trip_updates, service_days::service_days,
        static_gtfs::StaticGtfs,
    },
};
use prost::Message;
use rustc_hash::FxHashSet;

use crate::config::{NETWORK, SETTINGS};

pub struct Producer {
    disruptions: Disruptions,
    feeds: Arc<Published>,
    /// Le dernier relevé, tel que reçu.
    source: Option<Bytes>,
    /// La date des trip updates publiés, qui ne recule jamais.
    trip_updates_at: i64,
    alerts_at: i64,
}

impl Producer {
    pub fn new(gtfs: StaticGtfs, feeds: Arc<Published>) -> Result<Self> {
        let disruptions = Disruptions::open(SETTINGS, gtfs)?;
        Ok(Self { disruptions, feeds, source: None, trip_updates_at: 0, alerts_at: 0 })
    }

    pub fn receive_trip_updates(&mut self, feed: Bytes) -> Result<()> {
        let message = FeedMessage::decode(feed.clone())?;
        self.source = Some(feed);
        let timestamp = message.header.as_ref().and_then(|header| header.timestamp).unwrap_or_default() as i64;
        self.publish_trip_updates(message, timestamp);
        Ok(())
    }

    fn publish_trip_updates(&mut self, feed: FeedMessage, timestamp: i64) {
        let now = runtime::now();
        // Dit des courses que le générateur supprime de lui-même, s'il le fait
        self.disruptions.rebuild_entities(|_run| false, now);
        self.trip_updates_at = self.trip_updates_at.max(timestamp);

        let gtfs = &*self.disruptions.gtfs;
        let index = &self.disruptions.modification_index;
        let days = service_days(gtfs, &[-1, 0, 1]);
        let mut covered = FxHashSet::default();
        let mut section = SectionBuilder::default();

        // 1. Ce que l'exploitant annonce. Normaliser les identifiants AVANT d'appliquer les perturbations.
        for mut entity in feed.entity {
            if let Some(update) = &mut entity.trip_update {
                disrupt_trip(update, gtfs, &index.skip_index, &index.cancel_index, &days, &mut covered, now);
            }
            section.push_entity(&entity);
        }
        // 2. Les courses des prochaines 24 h qu'il n'annonce pas encore, et qu'une perturbation touche.
        let scheduled =
            scheduled_trip_updates(gtfs, &index.skip_index, &index.cancel_index, &covered, |_run| false, now);
        for (id, update) in &scheduled {
            section.push(id, update);
        }
        // 3. Les déviations, leurs tracés et leurs arrêts provisoires.
        for entity in self.disruptions.published_entities(&[NETWORK]) {
            section.push_entity(entity);
        }
        self.feeds.set(Kind::TripUpdates, section.finish(self.trip_updates_at));
    }
}

/// Ce que l'administration demande au générateur.
impl Host for Producer {
    fn disruptions(&self) -> &Disruptions {
        &self.disruptions
    }

    fn disruptions_mut(&mut self) -> &mut Disruptions {
        &mut self.disruptions
    }

    fn publish_detours(&mut self) {
        let feed = self.source.clone().and_then(|feed| FeedMessage::decode(feed).ok()).unwrap_or_default();
        self.publish_trip_updates(feed, runtime::now());
    }

    fn publish_alerts(&mut self) {
        self.alerts_at = runtime::now();
        let mut section = SectionBuilder::default();
        for entity in self.disruptions.published_alerts(&[NETWORK]) {
            section.push_entity(&entity);
        }
        self.feeds.set(Kind::ServiceAlerts, section.finish(self.alerts_at));
    }

    /// Infos trafic, déviations, trip updates : ce qu'affiche le bas de la barre latérale.
    fn feed_clocks(&self) -> [FeedClock; 3] {
        let clock = |at: i64| {
            let at = Some(at).filter(|at| *at > 0);
            FeedClock { generated_at: at, modified_at: at }
        };
        [clock(self.alerts_at), clock(self.trip_updates_at), clock(self.trip_updates_at)]
    }
}
```

### 4. Les infos trafic

La crate les reçoit en `SourceAlert`, quelle que soit la source :

```rust
// generators/exemple/src/alerts.rs
use gtfsrt_common::gtfs_rt::{Alert, EntitySelector, TimeRange, TranslatedString, Translation};
use gtfsrt_disruptions::{ai::analyze_alert::AlertPeriod, gtfs_rt::service_alerts::SourceAlert};

pub fn example() -> SourceAlert {
    let french = |text: &str| TranslatedString {
        translation: vec![Translation { text: Some(text.to_owned()), language: Some("fr".to_owned()) }],
    };
    SourceAlert {
        // Stable d'un relevé à l'autre : les réglages saisis s'y rattachent
        id: "89738".to_owned(),
        alert: Alert {
            header_text: Some(french("Ligne C3 - Arrêt PONT VAUBAN non desservi")),
            // Le HTML est bienvenu : l'administration le montre, le flux n'en garde que le texte
            description_text: Some(french("<p>En raison de <strong>travaux</strong>…</p>")),
            // La fenêtre où l'info s'affiche. `active_period` et `impact_period` ne sont pas lues.
            communication_period: vec![TimeRange { start: Some(1_789_397_100), end: None }],
            informed_entity: vec![EntitySelector { route_id: Some("C3".to_owned()), ..Default::default() }],
            ..Default::default()
        },
        // Quand la perturbation a cours, si la source le dit : en heure locale, à la minute. Vide sinon.
        periods: vec![AlertPeriod { start: Some("2026-09-14T16:45".to_owned()), end: None, daily_window: None }],
    }
}
```

Avec `Networks::Prefixed`, une info trafic qui ne cite aucune ligne du GTFS est écartée. Avec `Single`, toutes sont gardées.

Une source déjà en GTFS-RT demande peu de code : voir `source_alert` dans `generators/tcar/src/polling.rs`. Sans aucune
source, appeler quand même `receive_alerts` une fois au démarrage, avec une liste vide.

### 5. Le démarrage

```rust
// generators/exemple/src/main.rs
mod alerts;
mod config;
mod producer;

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use axum::Router;
use gtfsrt_common::{
    feed::{Kind, Published},
    gtfs::{download, fetch_signature},
    http,
    runtime::{self, compute},
    server::{self, Dating, Options, PROTOBUF},
};
use gtfsrt_disruptions::{
    Host,
    config::{ROAD_GRAPH_PATH, admin_credentials},
    detours::admin::admin_routes,
    gtfs_rt::{
        gtfs_files::GtfsArchive,
        service_alerts::read_alerts,
        static_gtfs::{StaticGtfs, read_gtfs},
    },
    routing::road_graph::RoadGraphHandle,
    tasks,
};
use reqwest::Client;
use tokio::sync::Notify;

use crate::{
    config::{GTFS_URL, LINE_CARTRIDGES_URL, NETWORKS, TRIP_UPDATES_URL},
    producer::Producer,
};

type App = gtfsrt_disruptions::App<Producer>;

const SERVER: Options =
    Options { kinds: &[Kind::TripUpdates, Kind::ServiceAlerts], protobuf_type: PROTOBUF, dating: Dating::Content };

fn main() -> Result<()> {
    runtime::run("exemple", run())
}

async fn run() -> Result<()> {
    let client = http::client()?;
    let feeds = Arc::new(Published::default());
    let (gtfs, signature) = load_gtfs(&client).await?;
    let app = App::new(Producer::new(gtfs, feeds.clone())?, RoadGraphHandle::find(ROAD_GRAPH_PATH));

    let mut router = server::router(feeds, SERVER);
    // À part du limiteur des flux : elle a son propre mot de passe
    if let Some((username, password)) = admin_credentials() {
        router = router.merge(admin_routes(app.clone(), username, password, Router::new()));
    }
    runtime::serve(router).await?;

    let analysis_wanted = Arc::new(Notify::new());
    tokio::join!(
        poll_trip_updates(&client, &app),
        poll_alerts(&app, &analysis_wanted),
        keep_gtfs_fresh(&client, &app, signature),
        // Communes à tous : l'analyse, les dépublications programmées et les pictogrammes
        tasks::analyze_alerts(app.clone(), analysis_wanted.clone()),
        tasks::unpublish_alerts(app.clone()),
        tasks::poll_line_cartridges(app.clone(), client.clone(), LINE_CARTRIDGES_URL),
    );
    Ok(())
}

async fn poll_trip_updates(client: &Client, app: &App) {
    loop {
        let feed = http::fetch(client, TRIP_UPDATES_URL, Duration::from_secs(10)).await;
        // Ne jamais garder `app.producer()` au-delà d'un `await` : c'est un verrou
        if let Err(cause) = feed.and_then(|feed| app.producer().receive_trip_updates(feed)) {
            eprintln!("✘ Trip updates poll failed: {cause:#}");
        }
        runtime::rest(Duration::from_secs(15)).await;
    }
}

async fn poll_alerts(app: &App, analysis_wanted: &Notify) {
    loop {
        {
            let mut producer = app.producer();
            let snapshot = read_alerts([alerts::example()], &producer.disruptions().gtfs, None);
            producer.receive_alerts(snapshot);
        }
        // Même sans IA : c'est ce qui fait entrer les infos trafic dans l'administration
        analysis_wanted.notify_one();
        runtime::rest(Duration::from_secs(300)).await;
    }
}

async fn load_gtfs(client: &Client) -> Result<(StaticGtfs, Option<String>)> {
    let (file, signature) = download(client, GTFS_URL).await?;
    Ok((compute(move || read_gtfs(GtfsArchive::new(file)?, NETWORKS)).await?, signature))
}

async fn keep_gtfs_fresh(client: &Client, app: &App, mut signature: Option<String>) {
    loop {
        tokio::time::sleep(Duration::from_secs(300)).await;
        match fetch_signature(client, GTFS_URL).await {
            Ok(published) if published != signature => match load_gtfs(client).await {
                Ok((gtfs, loaded)) => {
                    app.producer().disruptions_mut().replace_gtfs(gtfs);
                    signature = loaded;
                }
                Err(cause) => eprintln!("✘ GTFS update failed: {cause:#}"),
            },
            Ok(_) => {}
            Err(cause) => eprintln!("✘ GTFS check failed: {cause:#}"),
        }
    }
}
```

Un générateur qui a déjà sa propre lecture du GTFS peut la garder à côté et lire deux fois la même archive.

### Ajouter ses propres sections

`tcar` ajoute les courses supprimées et les timelines. L'interface connaît ces trois-là : `missed-trips`, `timeline` et
`vehicles`. Les activer demande d'écrire leur API (voir `generators/tcar/src/admin`), de la passer à `admin_routes` à la
place de `Router::new()`, et de les nommer dans `Settings.sections`. Leurs compteurs viennent de `Host::counts`.

Une section d'un autre genre s'ajoute aussi à l'interface commune : `NAV` dans
`crates/disruptions/web/src/components/app-shell.tsx`, et `router.tsx`.

## L'image et le service

Rien à faire côté CI : `scripts/images.py` voit la dépendance et prend `crates/disruptions/Dockerfile`, qui construit aussi
l'interface. Il reste à le dire à `compose.yaml`, et à y monter un dossier pour la base :

```yaml
  exemple:
    image: ghcr.io/kevinbioj/gtfsrt-exemple:${EXEMPLE_TAG:-local}
    build:
      context: .
      dockerfile: crates/disruptions/Dockerfile
      args:
        GENERATOR: exemple
    container_name: gtfsrt-exemple
    user: "1001:1001"
    env_file:
      - path: env/exemple.env
        required: false
    environment:
      - TZ=Europe/Paris
    ports:
      - "127.0.0.1:50099:3000"
    volumes:
      - ./data/exemple:/app/.cache
    restart: unless-stopped
```

Dans `env/exemple.env.example`, documenter `ADMIN_USERNAME`, `ADMIN_PASSWORD` et `ANTHROPIC_API_KEY`.

## Sur le serveur

**Avant de fusionner**, si le générateur y tourne déjà : le déploiement le recrée de lui-même.

1. Créer son dossier : `mkdir -p data/exemple && sudo chown 1001:1001 data/exemple`. Docker le créerait sinon en root, la
   base ne s'ouvrirait pas et **le générateur ne démarrerait plus**, flux compris.
2. Renseigner `ADMIN_USERNAME` et `ADMIN_PASSWORD` dans `env/exemple.env`. Sans les deux, `/admin` n'existe pas.
3. Faire suivre `/admin` par le proxy. Un préfixe (`/gtfs-rt/exemple/admin`) convient : l'interface s'y adapte.
4. Pour accrocher les tracés aux rues, y poser un graphe routier, `data/exemple/road-graph.bin`. Sans lui, on dessine
   librement. Celui de TCAR couvre les réseaux voisins si son extrait allait jusque-là ; pour en faire un autre :

   ```sh
   # Extraits : https://download.geofabrik.de/europe/france.html
   cargo run --release -p gtfsrt-disruptions --bin build-road-graph -- --input haute-normandie-latest.osm.pbf
   # Résultat : .cache/road-graph.bin (27 Mo pour la Haute-Normandie, en une seconde)
   ```

Tout ce qui se saisit est dans `data/exemple/detours.sqlite` : c'est le fichier à sauvegarder.

## L'analyse par l'IA

Elle lit les infos trafic pour y trouver les arrêts non desservis et les périodes. **Elle ne tourne que si
`ANTHROPIC_API_KEY` est renseignée** dans `env/<nom>.env` ; il suffit alors de relancer le conteneur, sans nouvelle image.
Sans clé, tout le reste fonctionne, et les arrêts supprimés se cochent à la main dans chaque info trafic.

Les consignes sont propres à chaque réseau, car chacun rédige à sa façon. La réponse attendue, elle, est commune
(`crates/disruptions/src/ai/alert-schema.json`) : une liste `removedStops` et une liste `periods` par info trafic. Pour les
écrire, partir de `generators/tcar/src/alert-prompt.md` et d'une trentaine de vraies infos trafic du réseau, en cherchant :

- comment il dit qu'un arrêt est supprimé, et comment il dit qu'il est seulement **reporté**, ce qui n'est pas pareil ;
- comment il donne le sens (« vers X », « en direction de X ») ;
- ses abréviations et ses capitales, et s'il accole la commune au nom de l'arrêt ;
- les arrêts qu'il cite pour situer un chantier, ou qu'il annonce comme **nouveaux** : à ne pas prendre pour supprimés ;
- si la source donne déjà les périodes (`SourceAlert.periods`) : demander alors une liste vide, sauf tranche horaire ou
  dates disjointes. Ce que lit l'IA **remplace** ce que dit la source, date de fin comprise.

Les analyses sont gardées dans `.cache/alert-analysis.json`, et ne se refont que si l'info trafic change. Après avoir
modifié les consignes, supprimer ce fichier et relancer.

## Vérifier

En local :

```sh
(cd crates/disruptions && pnpm install && pnpm build:web)
ADMIN_UI_DIR=crates/disruptions/dist/admin-ui ADMIN_USERNAME=a ADMIN_PASSWORD=a cargo run --release -p gtfsrt-exemple
```

1. **Sans aucune saisie, les flux ne doivent pas changer.** Comparer ceux de l'ancienne et de la nouvelle version, lancées
   côte à côte et nourries des mêmes réponses de leurs sources. Seul ajout attendu : la période d'impact des infos trafic.
2. Supprimer un arrêt depuis une info trafic : il sort en `SKIPPED`, **à sa place** dans la course, dans le temps réel comme
   dans les courses à venir.
3. Dessiner une déviation avec un arrêt provisoire, l'activer : `/trip-updates` gagne des `TripModifications`, un tracé et
   un arrêt.
4. Créer une info trafic et la publier, en masquer une autre.
5. Attendre le relevé suivant : tout doit y être encore.

Pour un changement du module lui-même, refaire la comparaison sur TCAR, à partir d'une copie de son état. Une différence y
est normale : le début des timelines, selon que TAE a répondu ou non avant le premier relevé des positions.

## Pièges connus

- **Des identifiants à normaliser.** L'exploitant de LiA nomme ses lignes `7-A`, le GTFS `A`. Le faire avant
  `disrupt_trip`, sans quoi rien ne s'applique, et rien ne le signale.
- **Des arrêts sans rang.** Certaines sources ne donnent pas `stop_sequence`. `disrupt_trip` le retrouve dans le GTFS, mais
  il faut pour cela que les `stop_id` concordent.
- **Une suppression sans effet.** Le GTFS intègre parfois déjà les travaux : l'arrêt n'y est plus desservi, il n'y a rien à
  supprimer.
- **Un réseau qui publie déjà des `TripModifications`** (Twisto) : décider lesquelles l'emportent.
- **Les véhicules déviés** restent situés sur leur tracé d'origine. Seul TCAR les suit sur la déviation, avec
  `Disruptions.itineraries` (voir `generators/tcar/src/gtfs_rt/vehicle_locator.rs`).

## Réseaux candidats

| Réseau | Courses | Horaires | Remarques |
|---|---|---|---|
| LiA | 10 279 | 258 089 | essayé avec succès ; 23 lignes sur 32 ont un pictogramme ; graphe routier de TCAR utilisable s'il couvre Le Havre |
| Nomad | 3 473 | 65 144 | pas de source d'infos trafic : saisie manuelle ; 166 arrêts de la Manche hors des bornes de saisie |
| Twisto | 15 560 | 494 272 | publie déjà des `TripModifications` ; pas de `shape_dist_traveled` (les arrêts sont alors projetés sur le tracé) |
| TCL | 132 598 | 2 654 506 | mémoire à mesurer d'abord ; tout le réseau est hors des bornes de saisie |

Chartres, CTS et Limoges ne chargent aujourd'hui aucun GTFS.
