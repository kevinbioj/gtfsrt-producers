-- Un véhicule retiré à la main d'une course (cf. dismissVehicle) : il n'y est plus jamais inscrit.
CREATE TABLE course_vehicle_dismissals (
    course_uid   INTEGER NOT NULL REFERENCES courses (course_uid),
    vehicle_id   TEXT    NOT NULL,
    dismissed_at INTEGER NOT NULL,
    PRIMARY KEY (course_uid, vehicle_id)
) STRICT, WITHOUT ROWID;
