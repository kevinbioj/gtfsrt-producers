-- Une modification : une ligne, un sens, éventuellement des tracés précis, des arrêts supprimés et
-- des tronçons. Elle ne porte pas de période : elle vaut tant qu'une info trafic à laquelle elle est
-- associée est en vigueur, ou tant qu'elle est activée à la main.
CREATE TABLE modifications (
    uid          INTEGER PRIMARY KEY AUTOINCREMENT,
    route_id     TEXT    NOT NULL,
    direction_id INTEGER NOT NULL,
    -- Pour la reconnaître dans la liste ; rien n'en est publié. NULL : aucune.
    description  TEXT,
    -- 1 : activée à la main, rien d'automatique ne l'éteint.
    manual       INTEGER NOT NULL DEFAULT 0,
    -- En vigueur, elle écrase celles de priorité moindre qui touchent les mêmes courses
    -- (cf. indexModifications).
    priority     INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    -- Le last_modified_time publié.
    updated_at   INTEGER NOT NULL
) STRICT;

-- Les infos trafic auxquelles une modification est associée, par numéro. L'association survit à la
-- sortie du flux de l'info trafic.
CREATE TABLE modification_alerts (
    uid          INTEGER NOT NULL REFERENCES modifications (uid) ON DELETE CASCADE,
    alert_number TEXT    NOT NULL,
    PRIMARY KEY (uid, alert_number)
) STRICT;

-- Les tracés visés, par leur empreinte (cf. RoutePattern). Aucun : tous.
CREATE TABLE modification_patterns (
    uid        INTEGER NOT NULL REFERENCES modifications (uid) ON DELETE CASCADE,
    pattern_id TEXT    NOT NULL,
    PRIMARY KEY (uid, pattern_id)
) STRICT;

CREATE TABLE modification_removed_stops (
    uid     INTEGER NOT NULL REFERENCES modifications (uid) ON DELETE CASCADE,
    stop_id TEXT    NOT NULL,
    PRIMARY KEY (uid, stop_id)
) STRICT;

-- Les tronçons déviés d'une modification. Le rang ne sert qu'à les ordonner : save les réécrit
-- tous, et rien au dehors ne désigne un tronçon en particulier.
CREATE TABLE segments (
    uid              INTEGER NOT NULL REFERENCES modifications (uid) ON DELETE CASCADE,
    segment          INTEGER NOT NULL,
    -- Bornes du tronçon, incluses. NULL tant qu'elles n'ont pas été choisies : il n'est pas publiable.
    start_stop_id    TEXT,
    end_stop_id      TEXT,
    propagated_delay INTEGER NOT NULL DEFAULT 0,
    -- Le tracé ouvre ou ferme la course (cf. DetourSegment.terminus). NULL : le raccord se lit de la
    -- géométrie.
    terminus         TEXT    CHECK (terminus IN ('start', 'end')),
    PRIMARY KEY (uid, segment)
) STRICT;

-- Les arrêts de substitution, dans l'ordre de desserte.
CREATE TABLE segment_stops (
    uid         INTEGER NOT NULL,
    segment     INTEGER NOT NULL,
    position    INTEGER NOT NULL,
    -- Un quai du GTFS, ou « PROV:<stop_uid> » : le tronçon ne fait que désigner.
    stop_id     TEXT    NOT NULL,
    -- Secondes depuis l'arrivée à l'arrêt de référence (cf. DetourStop.travelTime).
    travel_time INTEGER NOT NULL,
    PRIMARY KEY (uid, segment, position),
    FOREIGN KEY (uid, segment) REFERENCES segments (uid, segment) ON DELETE CASCADE
) STRICT;

-- Le tracé publié, point par point.
CREATE TABLE segment_path (
    uid       INTEGER NOT NULL,
    segment   INTEGER NOT NULL,
    position  INTEGER NOT NULL,
    latitude  REAL    NOT NULL,
    longitude REAL    NOT NULL,
    PRIMARY KEY (uid, segment, position),
    FOREIGN KEY (uid, segment) REFERENCES segments (uid, segment) ON DELETE CASCADE
) STRICT;

-- Les points de passage cliqués, de quoi reprendre le tracé.
CREATE TABLE segment_waypoints (
    uid       INTEGER NOT NULL,
    segment   INTEGER NOT NULL,
    position  INTEGER NOT NULL,
    latitude  REAL    NOT NULL,
    longitude REAL    NOT NULL,
    -- Le mode de la jambe qui SUIT ce point : « route » ou « free ». Sans objet pour le dernier.
    mode      TEXT    NOT NULL,
    PRIMARY KEY (uid, segment, position),
    FOREIGN KEY (uid, segment) REFERENCES segments (uid, segment) ON DELETE CASCADE
) STRICT;

-- Les arrêts provisoires : des points de report qui n'existent dans aucun GTFS, publiés sous
-- « PROV:<stop_uid> ». Ils n'appartiennent à aucune modification — un arrêt de report sert souvent
-- à plusieurs : les deux sens d'un rebroussement, deux infos trafic successives sur le même chantier.
-- Les colonnes facultatives suivent ProvisionalStop ; NULL : rien à publier.
CREATE TABLE provisional_stops (
    -- AUTOINCREMENT : un identifiant publié ne se réattribue jamais.
    stop_uid            INTEGER PRIMARY KEY AUTOINCREMENT,
    name                TEXT    NOT NULL,
    latitude            REAL    NOT NULL,
    longitude           REAL    NOT NULL,
    stop_code           TEXT,
    description         TEXT,
    -- Une area_id du GTFS (cf. StaticGtfs.fareAreas), publiée comme zone_id.
    zone_id             TEXT,
    parent_station      TEXT,
    -- 0 : inconnue, comme dans le GTFS.
    wheelchair_boarding INTEGER NOT NULL DEFAULT 0 CHECK (wheelchair_boarding IN (0, 1, 2)),
    platform_code       TEXT,
    created_at          INTEGER NOT NULL
) STRICT;

-- Chaque info trafic jamais relevée, et ce qui s'en règle (cf. AlertSettings).
CREATE TABLE alert_first_seen (
    alert_number         TEXT    PRIMARY KEY,
    -- Le premier relevé où elle a été vue : c'est l'ordre chronologique de la liste.
    first_seen_at        INTEGER NOT NULL,
    -- Son dernier titre relevé : il la nomme encore une fois sortie du flux (cf. reattach).
    header_text          TEXT,
    -- Son dernier relevé, analyse comprise (cf. encodeAlert) : elle se résout encore d'après lui
    -- une fois sortie du flux.
    snapshot             TEXT,
    -- 1 : masquée, elle n'a plus aucun effet et n'est plus republiée.
    hidden               INTEGER NOT NULL DEFAULT 0,
    -- 1 : ses périodes sont celles d'alert_periods, fût-ce aucune, et non celles de l'analyse.
    periods_overridden   INTEGER NOT NULL DEFAULT 0,
    -- Le texte, la cause et l'effet republiés. NULL : ceux du flux.
    header_override      TEXT,
    description_override TEXT,
    cause_override       TEXT,
    effect_override      TEXT,
    -- L'impact republié, JSON d'une liste d'ImpactEntity ; NULL : celui du flux. impact_basis
    -- retient l'impact reçu au moment de la réécriture : s'il change, elle saute (cf. dropStaleImpacts).
    impact_override      TEXT,
    impact_basis         TEXT,
    -- Marquée traitée : quand, et l'empreinte de l'alerte reçue alors — qu'elle change, et elle
    -- redevient à traiter (cf. dropStaleChecks). NULL : à traiter.
    checked_at           INTEGER,
    checked_basis        TEXT
) STRICT;

-- Les périodes saisies d'une info trafic, quand periods_overridden vaut 1. Aucune : elle vaut tant
-- qu'elle est au flux.
CREATE TABLE alert_periods (
    alert_number TEXT    NOT NULL,
    position     INTEGER NOT NULL,
    -- AAAA-MM-JJ et HH:MM. Sans fin, la période est ouverte.
    start_date   TEXT    NOT NULL,
    start_time   TEXT,
    end_date     TEXT,
    end_time     TEXT,
    -- Une tranche horaire, HH:MM, chaque jour de ses dates. NULL : d'une borne à l'autre.
    daily_from   TEXT,
    daily_to     TEXT,
    PRIMARY KEY (alert_number, position)
) STRICT;

-- Un arrêt dont on corrige le verdict de l'analyse, sur une ligne et dans un sens : 1, supprimé ;
-- 0, desservi — quoi qu'en lise l'IA.
CREATE TABLE alert_skip_stops (
    alert_number TEXT    NOT NULL,
    route_id     TEXT    NOT NULL,
    direction_id INTEGER NOT NULL,
    stop_id      TEXT    NOT NULL,
    removed      INTEGER NOT NULL CHECK (removed IN (0, 1)),
    PRIMARY KEY (alert_number, route_id, direction_id, stop_id)
) STRICT;

-- Les trios info trafic × ligne × sens dont on ignore toutes les suppressions de l'analyse — les
-- corrections d'alert_skip_stops restent.
CREATE TABLE dismissed_scopes (
    alert_number TEXT    NOT NULL,
    route_id     TEXT    NOT NULL,
    direction_id INTEGER NOT NULL,
    dismissed_at INTEGER NOT NULL,
    PRIMARY KEY (alert_number, route_id, direction_id)
) STRICT;

-- Un ensemble de courses annulées par une info trafic (cf. TripSet) : « range », celles dont le
-- départ tombe dans la tranche (secondes depuis minuit, heure locale ; NULL l'une et l'autre : toute
-- la journée) ; « departures », celles de alert_set_departures. Décoché (enabled = 0), il n'annule rien.
CREATE TABLE alert_trip_sets (
    set_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    alert_number TEXT    NOT NULL,
    position     INTEGER NOT NULL,
    route_id     TEXT    NOT NULL,
    direction_id INTEGER NOT NULL,
    enabled      INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    kind         TEXT    NOT NULL CHECK (kind IN ('range', 'departures')),
    from_time    INTEGER,
    to_time      INTEGER
) STRICT;

-- Les départs d'un ensemble « departures », par leur clé de course (cf. courseKey) avec la ligne et
-- le sens de l'ensemble : le quai et l'horaire du premier arrêt, en secondes depuis le minuit de la
-- journée de service — au-delà de 86 400 après minuit.
CREATE TABLE alert_set_departures (
    set_id    INTEGER NOT NULL REFERENCES alert_trip_sets (set_id) ON DELETE CASCADE,
    stop_id   TEXT    NOT NULL,
    departure INTEGER NOT NULL,
    PRIMARY KEY (set_id, stop_id, departure)
) STRICT;

-- Un ensemble de courses annulées par une modification, comme alert_trip_sets, la ligne et le sens
-- en moins : ce sont ceux de la modification, sur ses tracés, tant qu'elle vaut. Un plan de déviation
-- qui supprime aussi des services se prépare et s'active ainsi d'un bloc.
CREATE TABLE modification_trip_sets (
    set_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    uid       INTEGER NOT NULL REFERENCES modifications (uid) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    enabled   INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    kind      TEXT    NOT NULL CHECK (kind IN ('range', 'departures')),
    from_time INTEGER,
    to_time   INTEGER
) STRICT;

-- Les départs d'un ensemble « departures », comme alert_set_departures.
CREATE TABLE modification_set_departures (
    set_id    INTEGER NOT NULL REFERENCES modification_trip_sets (set_id) ON DELETE CASCADE,
    stop_id   TEXT    NOT NULL,
    departure INTEGER NOT NULL,
    PRIMARY KEY (set_id, stop_id, departure)
) STRICT;
