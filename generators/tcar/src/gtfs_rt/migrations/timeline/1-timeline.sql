-- Une position publiée d'un véhicule, et ce qu'on publiait alors de lui. Les coordonnées en
-- micro-degrés (une dizaine de centimètres) : un entier tient en quatre octets, un réel en huit.
CREATE TABLE positions (
    -- Préfixé par le réseau, « TCAR:6232 » : deux réseaux relayés peuvent avoir le même numéro de parc.
    vehicle_id        TEXT    NOT NULL,
    -- Le relevé, en secondes epoch.
    recorded_at       INTEGER NOT NULL,
    -- L'instant de la position selon la source ; NULL : elle n'en donnait pas.
    position_at       INTEGER,
    latitude          INTEGER NOT NULL,
    longitude         INTEGER NOT NULL,
    bearing           INTEGER,
    -- La girouette publiée, celle d'un haut-le-pied surtout (« Dépôt »).
    label             TEXT,
    -- La course publiée ; tout est NULL pour un véhicule publié sans course.
    route_id          TEXT,
    direction_id      INTEGER,
    trip_id           TEXT,
    -- AAAAMMJJ, la journée de service de la course.
    service_date      TEXT,
    -- La voiture (block_id) que le GTFS donne à la course.
    block_id          TEXT,
    -- Le quai où on le situe, son rang, et VehicleStopStatus (0 approche, 1 à quai, 2 en route).
    stop_id           TEXT,
    stop_sequence     INTEGER,
    stop_status       INTEGER,
    -- L'arrêt de référence : celui où il est à quai, sinon le dernier qu'il a laissé derrière lui.
    reference_stop_id TEXT,
    -- L'horaire théorique de l'arrêt de référence, en secondes epoch.
    scheduled_at      INTEGER,
    -- L'écart à l'horaire publié, en secondes : positif en retard, négatif en avance.
    delay             INTEGER,
    PRIMARY KEY (vehicle_id, recorded_at)
) STRICT, WITHOUT ROWID;

-- Les véhicules vus chaque journée d'exploitation, de quand à quand : la liste s'en lit sans parcourir
-- les positions, et le parcours d'un véhicule y trouve ses bornes.
CREATE TABLE vehicle_days (
    -- AAAA-MM-JJ : la journée d'exploitation (cf. VEHICLE_TIMELINE_DAY_START).
    day        TEXT    NOT NULL,
    vehicle_id TEXT    NOT NULL,
    first_at   INTEGER NOT NULL,
    last_at    INTEGER NOT NULL,
    positions  INTEGER NOT NULL,
    PRIMARY KEY (day, vehicle_id)
) STRICT, WITHOUT ROWID;

-- Les lignes sur lesquelles un véhicule a été publié dans la journée.
CREATE TABLE vehicle_day_routes (
    day        TEXT NOT NULL,
    vehicle_id TEXT NOT NULL,
    route_id   TEXT NOT NULL,
    PRIMARY KEY (day, vehicle_id, route_id)
) STRICT, WITHOUT ROWID;
