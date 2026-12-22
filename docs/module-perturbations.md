# Plan : un module « perturbations » partagé

**Statut : en attente.** Étude de faisabilité du 22 décembre 2026, rien n'est commencé.

But : extraire de `generators/tcar` la gestion des perturbations (infos trafic, déviations, arrêts provisoires et leur
administration) pour que d'autres générateurs puissent l'activer. L'habillage de chaque réseau reste dans son dossier.

Conclusion : faisable. Le cœur est déjà assez générique ; le travail porte surtout sur ses liens avec le reste de TCAR.

## Découpage

### Partagé (environ 14 000 des 25 700 lignes Rust de TCAR)

| Aujourd'hui dans `generators/tcar/src` | Rôle |
|---|---|
| `detours/`, sauf `admin/missed_trips.rs`, `admin/timeline.rs` et `line_cartridges.rs` | déviations, arrêts provisoires, base SQLite, API |
| `routing/`, `bin/build_road_graph.rs` | graphe routier et accrochage des tracés aux rues |
| `ai/` | analyse des infos trafic |
| `gtfs_rt/` : `service_alerts`, `alert_periods`, `alert_text`, `removed_stops`, `skipped_stops`, `scheduled_trips`, `service_days`, `stop_names` | infos trafic, arrêts et courses supprimés |
| `gtfs_rt/` : `static_gtfs`, `gtfs_files`, `trip_schedules` | le GTFS détaillé dont tout cela dépend |
| `producer/alerts.rs` | republication des infos trafic |
| une partie de `utils/` | géométrie, SQLite, temps, HTML, tri |

Côté web, l'essentiel de `web/` devient un paquet commun.

### Propre à chaque réseau, dans `generators/<nom>/`

- logo et titre (`components/app-shell.tsx`, `index.html`), couleurs (`index.css`), centre de la carte
  (`components/map.tsx`), nom demandé par l'authentification (`detours/admin/mod.rs`) ;
- source des pictogrammes de lignes (`LINE_CARTRIDGES_URL` ; `line_cartridges.rs` lit l'API de Bus Tracker) ;
- source des infos trafic, contexte donné à l'IA (`alert-prompt.md` parle de Rouen), corrections (`SERVED_STOPS`) ;
- extrait OpenStreetMap de la zone.

### Reste dans TCAR

Les timelines des voitures et des véhicules, et la détection des courses non honorées. L'interface les affiche comme des
sections optionnelles.

## Ce qui bloque

1. **L'administration dépend de `Producer`** (par `App`), le producteur de TCAR tout entier. Il faut un objet autonome,
   que le générateur alimente avec son GTFS et ses alertes, et qui réunit `store`, `alerts`, `modification_index`,
   `analysis_cache` et les entités de déviation. Il rend des sections à publier, et les arrêts et courses supprimés que
   le générateur applique à ses trip updates. C'est le plus gros morceau.
2. **Deux formats GTFS-RT.** TCAR a le sien (`gtfs_rt/proto.rs`, utilisé par une trentaine de fichiers), les autres
   celui de `crates/common`. À aligner d'abord.
3. **Le réseau est déduit du préfixe des identifiants** (`utils/network.rs` : `TCAR:90` → `TCAR`). Cela ne convient ni à
   LiA (`FUNI`), ni à TCL (`BRMC`), ni à Twisto (`T1`). À rendre configurable.
4. **Le GTFS détaillé pèse en mémoire** : la consommation des autres générateurs augmentera nettement. À mesurer.

## Réseaux candidats

GTFS relevés le 22 décembre 2026 ; tous ont des tracés et des sens.

| Réseau | Courses | Horaires | Remarques |
|---|---|---|---|
| TCAR (référence) | 22 438 | 590 801 | |
| LiA | 10 279 | 258 089 | meilleur pilote : a déjà des infos trafic |
| Nomad | 3 473 | 65 144 | pas de source d'infos trafic : saisie manuelle |
| Twisto | 15 560 | 494 272 | publie déjà ses propres `TripModifications` : décider laquelle l'emporte ; pas de `shape_dist_traveled` (repli par projection déjà prévu) |
| TCL | 132 598 | 2 654 506 | à garder pour la fin : gros risque sur la mémoire |

Les autres sont à étudier au cas par cas : Chartres, CTS et Limoges ne chargent aucun GTFS.

## Étapes

1. Aligner TCAR sur le format GTFS-RT de `crates/common`.
2. Extraire le module, sans rien changer à ce que TCAR publie.
3. Séparer l'interface commune de l'habillage de chaque réseau.
4. Brancher LiA et mesurer sa mémoire.

À chaque étape, comparer les flux de TCAR à ceux de la version précédente, lancées côte à côte sur la même copie de son
état : ils doivent être identiques. Cette comparaison ne couvre pas l'administration, à tester à part.

Le module reste une dépendance optionnelle : un générateur qui ne l'active pas ne paie rien.

## À trancher avant de commencer

- **Quels réseaux en ont besoin ?** L'extraction ne se rentabilise qu'à partir de deux ou trois.
- **Une administration par réseau, ou une seule ?** Conseillé : une par réseau, comme aujourd'hui ; les accès et les
  pannes restent isolés.
- **Recaler les véhicules déviés sur leur tracé de déviation ?** Conseillé : plus tard, chaque générateur ayant sa propre
  façon de les situer.
