-- Le lien, l'image et son texte alternatif republiés (cf. AlertOverrides). NULL : ceux du flux ;
-- '' : aucun, quoi que porte le flux.
ALTER TABLE alert_first_seen ADD COLUMN url_override TEXT;
ALTER TABLE alert_first_seen ADD COLUMN image_override TEXT;
ALTER TABLE alert_first_seen ADD COLUMN image_alt_override TEXT;
