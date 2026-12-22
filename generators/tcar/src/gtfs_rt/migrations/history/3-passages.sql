-- Les passages réels d'un véhicule aux arrêts d'une course, à comparer à l'horaire théorique — celui
-- du GTFS au moment du passage, recopié ici : un GTFS rechargé depuis n'y change rien.
CREATE TABLE course_passages (
    course_uid    INTEGER NOT NULL REFERENCES courses (course_uid),
    vehicle_id    TEXT    NOT NULL,
    stop_sequence INTEGER NOT NULL,
    stop_id       TEXT    NOT NULL,
    -- Secondes depuis le minuit de la journée de service ; NULL : le GTFS n'en donnait pas.
    scheduled     INTEGER,
    -- Secondes epoch : l'arrivée à l'arrêt où il s'est arrêté, le départ de son premier arrêt, et pour
    -- un arrêt franchi sans s'arrêter, le relevé qui le trouve au-delà.
    passed_at     INTEGER NOT NULL,
    PRIMARY KEY (course_uid, vehicle_id, stop_sequence)
) STRICT, WITHOUT ROWID;
