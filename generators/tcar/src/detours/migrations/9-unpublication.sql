-- Quand une info trafic créée à la main se dépublie d'elle-même (cf. unpublishDue) ; NULL : jamais,
-- elle reste au feed tant qu'on ne la dépublie pas.
ALTER TABLE custom_alerts ADD COLUMN unpublish_at INTEGER;
