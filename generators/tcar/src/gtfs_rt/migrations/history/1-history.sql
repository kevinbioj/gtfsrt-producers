-- Une journée de service inscrite : son minuit, et le GTFS qui l'a planifiée en dernier (cf. plan).
CREATE TABLE service_days (
    -- AAAAMMJJ, comme le GTFS.
    service_date TEXT    PRIMARY KEY,
    midnight     INTEGER NOT NULL,
    -- L'instant de chargement du GTFS (cf. useStaticGtfs) : un autre, et la journée se replanifie.
    gtfs_version INTEGER NOT NULL,
    planned_at   INTEGER NOT NULL
) STRICT;

-- Les lignes, telles que le dernier GTFS qui les décrivait les nommait et les colorait.
CREATE TABLE lines (
    route_id   TEXT    PRIMARY KEY,
    name       TEXT    NOT NULL,
    -- « #RRGGBB » ; NULL : le GTFS n'en donnait pas.
    color      TEXT,
    text_color TEXT,
    sort_order INTEGER
) STRICT;

-- Les quais, sous le dernier nom que le GTFS leur donnait.
CREATE TABLE stops (
    stop_id TEXT PRIMARY KEY,
    name    TEXT NOT NULL
) STRICT;

-- Une course d'une journée de service, telle que le GTFS la décrivait.
CREATE TABLE courses (
    course_uid          INTEGER PRIMARY KEY AUTOINCREMENT,
    service_date        TEXT    NOT NULL REFERENCES service_days (service_date),
    -- Ce qui la désigne d'un GTFS à l'autre (cf. courseKey) : ligne, sens, quai et heure de départ.
    course_key          TEXT    NOT NULL,
    -- Le trip_id du dernier GTFS qui l'a décrite, pour mémoire : rien ne s'y rattache.
    trip_id             TEXT    NOT NULL,
    route_id            TEXT    NOT NULL,
    direction_id        INTEGER NOT NULL,
    -- La voiture (block_id, « TCAR:0107 ») ; NULL : le GTFS n'en donnait pas.
    block_id            TEXT,
    origin_stop_id      TEXT    NOT NULL,
    destination_stop_id TEXT    NOT NULL,
    -- Secondes depuis le minuit de la journée de service, au-delà de 24 h après minuit.
    departure           INTEGER NOT NULL,
    arrival             INTEGER NOT NULL,
    -- 1 : inscrite d'après ce qu'on l'a vue faire, le GTFS qui a planifié la journée ne la décrivant pas.
    added               INTEGER NOT NULL DEFAULT 0,
    -- Retirée par un GTFS rechargé avant son départ : elle n'a jamais été à réaliser.
    withdrawn_at        INTEGER,
    -- 1 : annulée par une modification, au dernier état avant son départ.
    cancelled           INTEGER NOT NULL DEFAULT 0,
    -- Le premier et le dernier relevé où, partie, elle annonçait un écart à l'horaire : elle roulait.
    realtime_from       INTEGER,
    realtime_to         INTEGER,
    UNIQUE (service_date, course_key)
) STRICT;
CREATE INDEX courses_by_route ON courses (service_date, route_id);
CREATE INDEX courses_by_block ON courses (service_date, block_id);

-- Les véhicules publiés sur une course, du premier au dernier relevé. Une course en compte plusieurs
-- quand un véhicule tombe en rade et qu'un autre la reprend : chacun dit d'où à où il l'a portée.
CREATE TABLE course_vehicles (
    course_uid    INTEGER NOT NULL REFERENCES courses (course_uid),
    -- Le numéro de parc, « 6232 ».
    vehicle_id    TEXT    NOT NULL,
    first_seen_at INTEGER NOT NULL,
    last_seen_at  INTEGER NOT NULL,
    -- Le quai où il se trouvait au premier et au dernier relevé ; NULL : on ne l'a pas situé.
    first_stop_id TEXT,
    last_stop_id  TEXT,
    PRIMARY KEY (course_uid, vehicle_id)
) STRICT;

-- Les courses constatées non honorées (cf. useMissedTrips).
CREATE TABLE course_misses (
    course_uid  INTEGER PRIMARY KEY REFERENCES courses (course_uid),
    reason      TEXT    NOT NULL CHECK (reason IN ('absent', 'ghost')),
    detected_at INTEGER NOT NULL,
    -- Rétablie par l'exploitant ; NULL : publiée supprimée.
    restored_at INTEGER
) STRICT;
