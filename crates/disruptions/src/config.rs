//! Les réglages que partagent tous les générateurs qui gèrent des perturbations.

/// Marge autour du créneau théorique d'une course — de son départ à son arrivée — au-delà de laquelle
/// l'instant de référence ne la rattache à aucune journée de service (cf. `resolve_service_run`).
///
/// Sans elle, la journée retenue était toujours la plus proche, si loin soit-elle. Or la source
/// continue d'annoncer un véhicule garé sur sa course du matin : le soir venu, le départ de demain
/// devenait plus proche que l'arrivée d'aujourd'hui, et le véhicule passait pour attendre son service
/// du lendemain — republié, daté de demain. Deux heures couvrent l'attente au terminus comme le retard.
pub const SERVICE_RUN_MARGIN: i64 = 2 * 3_600;

/// Un quai qu'une info trafic annonce supprimé mais que les courses desservent bel et bien : la
/// desserte nominale est supprimée, mais un arrêt provisoire a été graphiqué dans le GTFS, et il n'y a
/// donc rien à annoncer supprimé.
///
/// L'exception ne vaut que pour l'info trafic citée : si une AUTRE alerte supprime le même quai, il
/// repasse en supprimé.
///
///  - `alert_id` : numéro de l'info trafic, tel qu'il termine l'identifiant d'entité du flux d'alertes
///    (« 00000000-0000-0000-0000-000000022467 » → « 22467 ») ;
///  - `route_id` : identifiant GTFS de la ligne — le libellé commercial n'y figure pas (la F7 est
///    `TCAR:07`) ;
///  - `stop_ids` : identifiants GTFS des QUAIS, pas du nom d'arrêt : un arrêt en porte plusieurs, et
///    seuls ceux que la ligne dessert vraiment sont visés. Le sens n'a donc pas à être déclaré, le
///    quai le porte déjà — un arrêt desservi dans les deux sens y met simplement ses deux quais.
///
/// Un quai inconnu du GTFS est ignoré avec un avertissement dans le journal.
pub struct ServedStop {
    pub alert_id: &'static str,
    pub route_id: &'static str,
    pub stop_ids: &'static [&'static str],
}

/// Fenêtre glissante des trip updates reconstruits depuis l'horaire théorique : toute course qui n'a
/// pas fini de circuler et part dans les vingt-quatre heures y annonce ses arrêts supprimés ou son
/// annulation. Le soir, elle porte donc déjà les courses du lendemain.
pub const TRIP_UPDATES_HORIZON: i64 = 24 * 3_600;

/// Même fenêtre glissante pour les modifications de course, sur les sept jours à venir.
pub const TRIP_MODIFICATIONS_HORIZON: i64 = 168 * 3_600;

/// Sel de l'empreinte des modifications de course : il entre dans l'identifiant de chaque entité
/// `TM:` et de chaque tracé dévié qu'elle cite. Le changer renouvelle d'un coup tous ces identifiants,
/// sans rien changer d'autre — de quoi forcer un consommateur à oublier ce qu'il en a mis en cache.
pub const TRIP_MODIFICATIONS_ID_SALT: &str = "2026-11-23";

/// Durée pendant laquelle une course arrivée à son terminus garde, dans les deux fenêtres, ses arrêts
/// supprimés, son annulation et sa modification : le consommateur qui relit le feed juste après la fin
/// de la course doit encore y trouver ce qui l'a touchée.
pub const FINISHED_TRIP_RETENTION: i64 = 3_600;

/// Écart toléré entre l'instant d'un relevé et l'horaire théorique d'une course déviée pour que le
/// véhicule soit situé sur son itinéraire dévié : la position ne dit pas de quelle journée de service
/// relève sa course, l'heure la départage (cf. `detoured_run`). Large, pour couvrir les gros retards,
/// et bien en deçà des vingt-quatre heures qui séparent deux circulations du même `trip_id`.
pub const DETOUR_RUN_SLACK: i64 = 3 * 3_600;

pub const ANTHROPIC_MODEL: &str = "claude-haiku-5-5";

pub const ALERT_CACHE_PATH: &str = ".cache/alert-analysis.json";

/// Base des modifications et des arrêts provisoires, saisis dans l'interface d'administration. Elle est
/// rangée dans `.cache`, déjà monté en volume — SQLite y pose aussi ses fichiers `-wal` et `-shm`,
/// qu'un montage fichier par fichier ne couvrirait pas.
///
/// Un nouveau nom pour un nouveau schéma : les anciennes `detours.db` et `modifications.sqlite` portent
/// un historique de migrations que ce code ne rejoue plus, et une base neuve vaut mieux qu'une base lue
/// de travers.
pub const DETOURS_DB_PATH: &str = ".cache/detours.sqlite";

/// Écart, en kilomètres, au-delà duquel le point de départ d'un tracé de déviation est SIGNALÉ comme
/// éloigné de l'itinéraire qu'il quitte. Ce n'est pas un refus : le tracé est publié quoi qu'il
/// arrive — une déviation sans tracé est bien pire qu'une déviation au raccord approximatif, et le
/// dessinateur voit le résultat dans l'éditeur. Le journal se contente donc de le mentionner.
///
/// Large à dessein : on dessine à la souris, et le point de divergence tombe rarement pile sur la
/// polyligne.
pub const MAX_DETOUR_JUNCTION_OFFSET: f64 = 0.2;

/// Écart, en kilomètres, en deçà duquel on considère qu'un tracé de déviation a REJOINT l'itinéraire
/// d'origine — et donc que la course le reprend au-delà.
///
/// C'est ce qui décide de la reprise, à moins que le tronçon ne déclare le tracé « nouvelle fin » de
/// la course (cf. `DetourSegment.terminus`) : un tracé qui s'arrête loin de l'itinéraire s'y arrête
/// pour de bon, et le trajet publié s'achève là. Un terminus provisoire, une ligne coupée en deux se
/// dessinent ainsi sans rien déclarer — il suffit de ne pas ramener le tracé sur la ligne. La
/// déclaration ne sert qu'au cas que la géométrie ne peut pas trancher : une course qui s'arrête SUR
/// la ligne.
///
/// Serré à dessein, et bien plus que `MAX_DETOUR_JUNCTION_OFFSET` qui ne fait, lui, que
/// SIGNALER un départ éloigné : ici on décide, et se tromper rallonge le trajet publié de tout ce qui
/// restait de la ligne. Cinquante mètres, c'est l'ordre de grandeur de l'écart entre une shape GTFS
/// simplifiée et l'axe de la rue qu'elle suit — soit « le tracé finit sur la ligne », et rien de plus
/// lâche.
pub const DETOUR_REJOIN_OFFSET: f64 = 0.05;

/// Graphe routier tiré d'OpenStreetMap, dont l'éditeur de déviations se sert pour accrocher un tracé
/// aux rues. Il est rangé dans `.cache`, déjà monté en volume, et se construit à la main —
/// `pnpm build:graph` — à partir d'un extrait `.osm.pbf` qui, lui, ne vit pas dans le dépôt.
///
/// Son ABSENCE est un état normal : l'éditeur retombe alors sur le seul dessin libre, et le reste du
/// producteur l'ignore complètement.
pub const ROAD_GRAPH_PATH: &str = ".cache/road-graph.bin";

/// Écart maximal, en kilomètres, entre un point cliqué et la rue sur laquelle on l'accroche. Au-delà,
/// on refuse plutôt que d'accrocher au hasard : cent cinquante mètres séparent déjà deux rues
/// parallèles, et un accrochage silencieux sur la mauvaise donnerait un itinéraire absurde.
pub const ROAD_SNAP_RADIUS: f64 = 0.15;

/// Nombre de nœuds que la recherche d'itinéraire s'autorise à développer avant d'abandonner. Une
/// jambe de déviation fait quelques rues : dépasser ce plafond signifie que les deux points ne
/// communiquent pas — réseau coupé par la Seine, impasse à sens unique — et mieux vaut le dire tout
/// de suite que faire attendre l'éditeur.
pub const ROAD_ROUTING_MAX_EXPANSIONS: usize = 200_000;

/// L'interface d'administration, telle que `pnpm build:web` la construit : dans l'image, à côté de l'exécutable. En
/// développement, `ADMIN_UI_DIR` dit où la trouver.
pub const ADMIN_UI_DIR: &str = "dist/admin-ui";

/// Identifiants de l'interface d'administration. Sans eux, l'interface n'est PAS montée du tout : une
/// page ouverte vaudrait moins qu'une page absente, et un mot de passe par défaut encore moins.
pub fn admin_credentials() -> Option<(String, String)> {
    let read = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    Some((read("ADMIN_USERNAME")?, read("ADMIN_PASSWORD")?))
}
