-- Les infos trafic créées à la main, numérotées « P<custom_id> » (cf. customAlertNumber). Ce qui s'en
-- saisit se range dans alert_first_seen et ses tables, comme pour celles du flux. AUTOINCREMENT : un
-- numéro ne se réattribue jamais, et « SA:P3 » ne désigne jamais deux alertes dans le feed.
CREATE TABLE custom_alerts (
    custom_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at   INTEGER NOT NULL,
    -- Depuis quand elle est publiée ; NULL : brouillon, ou dépubliée.
    published_at INTEGER
) STRICT;
