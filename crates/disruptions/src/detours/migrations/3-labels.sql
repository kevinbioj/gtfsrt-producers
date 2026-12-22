-- Une étiquette, pour classer les modifications dans la liste. Rien n'en est publié. Le nom ne se
-- répète pas, casse comprise ; la couleur est « #RRGGBB ».
CREATE TABLE labels (
    label_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT    NOT NULL UNIQUE COLLATE NOCASE,
    color      TEXT    NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

-- Les étiquettes d'une modification, autant qu'on veut.
CREATE TABLE modification_labels (
    uid      INTEGER NOT NULL REFERENCES modifications (uid) ON DELETE CASCADE,
    label_id INTEGER NOT NULL REFERENCES labels (label_id) ON DELETE CASCADE,
    PRIMARY KEY (uid, label_id)
) STRICT;
