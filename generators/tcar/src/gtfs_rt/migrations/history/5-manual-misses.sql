-- Les courses supprimées à la main (motif « manual », cf. cancelManually) : SQLite ne modifie pas une
-- contrainte, la table se recrée.
CREATE TABLE course_misses_v2 (
    course_uid  INTEGER PRIMARY KEY REFERENCES courses (course_uid),
    reason      TEXT    NOT NULL CHECK (reason IN ('absent', 'ghost', 'manual')),
    detected_at INTEGER NOT NULL,
    -- Rétablie par l'exploitant ; NULL : publiée supprimée.
    restored_at INTEGER
) STRICT;
INSERT INTO course_misses_v2 SELECT course_uid, reason, detected_at, restored_at FROM course_misses;
DROP TABLE course_misses;
ALTER TABLE course_misses_v2 RENAME TO course_misses;
