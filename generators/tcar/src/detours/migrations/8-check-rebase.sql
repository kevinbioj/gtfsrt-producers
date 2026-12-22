-- L'empreinte d'une alerte ne retient plus sa période de communication (cf. alertSourceKey) : les
-- infos trafic traitées prennent celle du prochain relevé, plutôt que de toutes redevenir à traiter.
-- Celles traitées hors du flux ('') attendent toujours d'y reparaître.
UPDATE alert_first_seen SET checked_basis = '?'
WHERE checked_at IS NOT NULL AND checked_basis <> '';
