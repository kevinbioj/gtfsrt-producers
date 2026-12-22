//! Réglages du producteur : ce que le déploiement fournit, et les seuils de l'algorithme.

use std::{path::PathBuf, time::Duration};

use gtfsrt_common::runtime::env_var;

/// Ce que l'environnement fournit. Le service SIRI n'est pas public : son adresse et son `RequestorRef` sont donnés
/// par l'exploitant, et n'ont pas à s'inscrire dans l'image.
pub struct Config {
    pub siri_endpoint: String,
    pub requestor_ref: String,
    /// Clé d'API du portail qui protège le service, envoyée en en-tête `X-Gravitee-Api-Key`. Sans elle, aucune
    /// en-tête n'est ajoutée.
    pub siri_api_key: Option<String>,
    /// Réponse `GetVehicleMonitoring` enregistrée, à rejouer au lieu d'interroger le service. La péremption des
    /// relevés est alors levée, l'enregistrement datant nécessairement d'avant.
    pub siri_fixture_path: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            siri_endpoint: env_var("SIRI_ENDPOINT").unwrap_or_default(),
            requestor_ref: env_var("REQUESTOR_REF").unwrap_or_default(),
            siri_api_key: env_var("SIRI_API_KEY"),
            siri_fixture_path: env_var("SIRI_FIXTURE_PATH").map(PathBuf::from),
        }
    }
}

/// Délai au-delà duquel une requête SIRI est abandonnée.
pub const SIRI_TIMEOUT: Duration = Duration::from_secs(10);

/// Cadence d'interrogation du service. La source annonce elle-même la durée de validité de ses relevés
/// (`ValidUntilTime`, trente secondes après `RecordedAtTime`) : interroger plus souvent ne ferait que redemander la
/// même donnée.
pub const POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Durée de validité de la liste des lignes suivies. Le réseau ne change pas d'une interrogation à l'autre : la
/// redemander à chaque relevé doublerait les requêtes sans rien apprendre de neuf.
pub const LINES_DISCOVERY_TTL: Duration = Duration::from_secs(60 * 60);

pub const STATIC_GTFS_URL: &str =
    "https://data.twisto.fr/api/v2/catalog/datasets/fichier-gtfs-du-reseau-twisto/alternative_exports/gtfs_twisto_zip";

/// Métadonnées du jeu de données, d'où se tire la date de publication du GTFS. L'archive elle-même ne porte ni ETag ni
/// `Last-Modified` : rien d'autre ne permet de savoir qu'une version est parue sans la retélécharger entièrement.
pub const STATIC_GTFS_METADATA_URL: &str =
    "https://data.twisto.fr/api/explore/v2.1/catalog/datasets/fichier-gtfs-du-reseau-twisto";

/// Intervalle de vérification de fraîcheur du GTFS statique. Fréquent à dessein : un GTFS périmé fait échouer la
/// correspondance des courses et des arrêts.
pub const GTFS_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Âge au-delà duquel un relevé n'est plus repris, en secondes. Que la source cesse de réhorodater un véhicule est un
/// aveu : elle l'a perdu, et ce qu'elle en dit encore ne vaut plus d'être publié.
pub const RECORD_STALENESS: i64 = 10 * 60;

/// Durée pendant laquelle un véhicule reste au feed après son dernier relevé, en secondes. Un véhicule qui rentre au
/// dépôt, une course qui s'achève et un trou de couverture se ressemblent tous vus du producteur, et le consommateur
/// doit pouvoir constater la fin d'un service plutôt que de voir le véhicule s'évaporer entre deux relevés.
pub const VEHICLE_RETENTION: i64 = 30 * 60;

/// Délai de garde d'une course, en secondes. Il court depuis son dernier relevé ET depuis sa fin théorique : une course
/// qui termine en avance cesse d'être publiée par la source alors que son horaire la fait encore rouler, et la retirer
/// aussitôt la ferait disparaître des écrans avant l'heure à laquelle le voyageur l'attend.
pub const TRIP_RETENTION: i64 = 10 * 60;

/// Retard minimal, en secondes, à partir duquel une course reporte son retard sur les suivantes du même bloc. En deçà,
/// l'écart relève du bruit du SAE, et l'annoncer ferait clignoter des prévisions qui ne disent rien.
pub const PROPAGATED_DELAY_MIN: i64 = 60;

/// Nombre de courses du bloc sur lesquelles un retard est reporté, au plus. Le report suppose que le conducteur ne
/// rattrape rien, ce qui se vérifie sur la course suivante et de moins en moins ensuite.
pub const PROPAGATION_MAX_TRIPS: usize = 3;

/// Horizon du report, en secondes : une course qui part au-delà n'est pas annoncée. Le SAE reprendra la main bien
/// avant, et une prévision faite deux heures à l'avance vaut moins que le silence.
pub const PROPAGATION_HORIZON: i64 = 2 * 60 * 60;

/// Incertitude déclarée sur les horaires reportés, en secondes. Elle distingue une prévision déduite du bloc, que rien
/// n'a observée, des horaires que le SAE annonce vraiment.
pub const PROPAGATED_UNCERTAINTY: i32 = 300;

/// Distance restante, en mètres, en deçà de laquelle le véhicule est annoncé à quai.
pub const STOPPED_AT_DISTANCE: f64 = 30.0;

/// Distance restante, en mètres, en deçà de laquelle le véhicule est annoncé en approche.
pub const INCOMING_AT_DISTANCE: f64 = 100.0;

/// Avancement, en pourcentage du tronçon entre deux arrêts, au-delà duquel le véhicule est tenu pour arrivé. La source
/// le porte à 100 avant que la distance ne tombe sous le seuil du « à quai » : les deux se complètent.
pub const STOPPED_AT_PROGRESS: f64 = 99.0;

pub const TIME_ZONE: &str = "Europe/Paris";

/// Préfixe des identifiants d'entités du feed (« VM:TWISTO:… », « ET:TWISTO:… »).
pub const FEED_PREFIX: &str = "TWISTO";

/// Heure locale avant laquelle une course sans correspondance dans le GTFS est rattachée à la journée de service de la
/// VEILLE : partie à 00h30, elle relève du service de la soirée précédente, que le GTFS écrirait « 24:30:00 ».
pub const NIGHT_SERVICE_CUTOFF_HOUR: i8 = 4;

/// Journées de service auxquelles une course annoncée peut appartenir, en décalage de jours. Elles se chevauchent : à
/// minuit passé, celle d'hier est encore ouverte, et une course annoncée pour « 00:10 » peut déjà relever de demain.
pub const CANDIDATE_DAY_OFFSETS: [i64; 3] = [0, -1, 1];
