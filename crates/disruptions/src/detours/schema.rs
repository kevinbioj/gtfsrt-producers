//! Le schéma de la base des modifications, dans l'ordre où il s'applique (cf. `utils::sqlite`). C'est tout
//! ce qu'il faut de migration ici — la base n'a qu'un écrivain, et son contenu se resaisit en quelques
//! minutes s'il fallait la refaire.
//!
//! Les tables sont `STRICT` : SQLite refuse alors d'écrire un texte dans une colonne numérique, là où il
//! l'accepterait et le convertirait en silence.

use anyhow::Result;
use rusqlite::Transaction;

use super::store::{decode_alert, periods_basis};
use crate::gtfs_rt::alert_text::readable_alert_text;
use crate::utils::sqlite::Migration;

/// L'empreinte d'une info trafic traitée sous une version précédente de `source_key` : elle prend celle du
/// prochain relevé, au lieu de redevenir à traiter (cf. `drop_stale_checks`). Le relevé qui a précédé la
/// mise à jour la comparait encore à l'ancienne : elle n'avait pas changé depuis. Jamais une vraie
/// empreinte, un SHA-1 en base64 ne portant pas de « ? ».
pub const REBASED_CHECK: &str = "?";

pub const MIGRATIONS: &[Migration] = &[
    Migration::Sql(include_str!("migrations/1-modifications.sql")),
    Migration::Code(add_text_basis),
    Migration::Sql(include_str!("migrations/3-labels.sql")),
    Migration::Code(add_periods_basis),
    Migration::Sql(include_str!("migrations/5-modification-periods.sql")),
    Migration::Sql(include_str!("migrations/6-custom-alerts.sql")),
    Migration::Sql(include_str!("migrations/7-alert-links.sql")),
    Migration::Sql(include_str!("migrations/8-check-rebase.sql")),
    Migration::Sql(include_str!("migrations/9-unpublication.sql")),
];

/// Le texte reçu au moment où titre ou description ont été réécrits, tel qu'il se lit — JSON d'un
/// `AlertText` (cf. `readable_alert_text`) : qu'il s'en écarte, et la réécriture saute (cf.
/// `record_alerts`). NULL : aucune réécriture, ou une réécriture dont on ne connaît pas encore le texte
/// reçu.
fn add_text_basis(db: &Transaction) -> Result<()> {
    db.execute_batch("ALTER TABLE alert_first_seen ADD COLUMN text_basis TEXT")?;

    // Les réécritures déjà faites prennent pour base le dernier texte relevé.
    let rewritten = "header_override IS NOT NULL OR description_override IS NOT NULL";
    for (alert_number, snapshot) in snapshots_where(db, rewritten)? {
        let alert = decode_alert(&snapshot)?;
        let basis = serde_json::to_string(&readable_alert_text(&alert.header_text, &alert.description_text))?;
        db.execute("UPDATE alert_first_seen SET text_basis = ? WHERE alert_number = ?", (basis, alert_number))?;
    }
    Ok(())
}

/// Ce que l'analyse lisait quand les périodes ont été saisies — JSON d'un `PeriodsBasis` : que le texte
/// reçu change et que l'analyse y lise d'autres périodes, et la saisie saute (cf. `record_alerts`). NULL :
/// aucune saisie, ou une saisie dont on ne connaît pas encore la base.
fn add_periods_basis(db: &Transaction) -> Result<()> {
    db.execute_batch("ALTER TABLE alert_first_seen ADD COLUMN periods_basis TEXT")?;

    // Les saisies déjà faites prennent pour base le dernier relevé.
    for (alert_number, snapshot) in snapshots_where(db, "periods_overridden = 1")? {
        let basis = serde_json::to_string(&periods_basis(&decode_alert(&snapshot)?))?;
        db.execute("UPDATE alert_first_seen SET periods_basis = ? WHERE alert_number = ?", (basis, alert_number))?;
    }
    Ok(())
}

fn snapshots_where(db: &Transaction, condition: &str) -> Result<Vec<(String, String)>> {
    let sql =
        format!("SELECT alert_number, snapshot FROM alert_first_seen WHERE snapshot IS NOT NULL AND ({condition})");
    let mut statement = db.prepare(&sql)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
