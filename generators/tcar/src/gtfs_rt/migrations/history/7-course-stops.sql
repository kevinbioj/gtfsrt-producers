-- Les arrêts d'une course et leur heure théorique, tels que le GTFS les donnait quand on y a vu un
-- véhicule pour la première fois : la course entière, arrêts non datés compris (cf. course_passages).
CREATE TABLE course_stops (
    course_uid    INTEGER NOT NULL REFERENCES courses (course_uid),
    stop_sequence INTEGER NOT NULL,
    stop_id       TEXT    NOT NULL,
    -- Secondes depuis le minuit de la journée de service ; NULL : le GTFS n'en donnait pas.
    scheduled     INTEGER,
    PRIMARY KEY (course_uid, stop_sequence)
) STRICT, WITHOUT ROWID;
