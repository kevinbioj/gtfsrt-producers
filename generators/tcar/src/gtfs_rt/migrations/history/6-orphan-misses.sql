-- « absent » et « ghost » ne font plus qu'un : la course est partie sans véhicule rattaché (« orphan »,
-- cf. useMissedTrips). La table se recrée pour la contrainte.
CREATE TABLE course_misses_v3 (
    course_uid  INTEGER PRIMARY KEY REFERENCES courses (course_uid),
    reason      TEXT    NOT NULL CHECK (reason IN ('orphan', 'manual')),
    detected_at INTEGER NOT NULL,
    -- Rétablie par l'exploitant ; NULL : publiée supprimée.
    restored_at INTEGER
) STRICT;
INSERT INTO course_misses_v3
    SELECT course_uid, CASE reason WHEN 'manual' THEN 'manual' ELSE 'orphan' END, detected_at, restored_at
    FROM course_misses;
DROP TABLE course_misses;
ALTER TABLE course_misses_v3 RENAME TO course_misses;
