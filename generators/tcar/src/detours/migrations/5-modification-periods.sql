-- 1 : au titre de cette info trafic, la modification vaut pendant les périodes de
-- modification_alert_periods, fût-ce aucune — et non pendant celles de l'info trafic. Celle-ci doit
-- rester effective : sortie du flux ou masquée, elle n'active plus rien, quoi qu'en disent ces périodes.
ALTER TABLE modification_alerts ADD COLUMN periods_overridden INTEGER NOT NULL DEFAULT 0;

-- Les périodes propres d'une association, quand periods_overridden vaut 1 — comme alert_periods.
CREATE TABLE modification_alert_periods (
    uid          INTEGER NOT NULL,
    alert_number TEXT    NOT NULL,
    position     INTEGER NOT NULL,
    start_date   TEXT    NOT NULL,
    start_time   TEXT,
    end_date     TEXT,
    end_time     TEXT,
    daily_from   TEXT,
    daily_to     TEXT,
    PRIMARY KEY (uid, alert_number, position),
    FOREIGN KEY (uid, alert_number) REFERENCES modification_alerts (uid, alert_number) ON DELETE CASCADE
) STRICT;
