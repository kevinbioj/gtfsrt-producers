//! L'ouverture des bases du producteur.
use std::fs;
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, Transaction};

/// Ce qui fait passer une base d'une version à la suivante.
pub enum Migration {
    Sql(&'static str),
    Code(fn(&Transaction) -> Result<()>),
}

/// Ouvre une base, la crée au besoin, et lui applique les migrations qui manquent.
pub fn open(path: &Path, migrations: &[Migration]) -> Result<Connection> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }

    let mut db = Connection::open(path)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    // Sans lui, les `ON DELETE CASCADE` des schémas sont lettre morte : SQLite les ignore par défaut.
    db.pragma_update(None, "foreign_keys", "ON")?;
    db.pragma_update(None, "busy_timeout", 2000)?;
    db.set_prepared_statement_cache_capacity(64);

    migrate(&mut db, migrations)?;
    Ok(db)
}

/// `PRAGMA user_version` retient où l'on en est : une base déjà à jour ne rejoue rien. Chaque migration
/// passe dans sa propre transaction, `user_version` comprise : interrompue, elle ne laisse pas la base à
/// mi-chemin d'un schéma.
fn migrate(db: &mut Connection, migrations: &[Migration]) -> Result<()> {
    let version: usize = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    for (index, migration) in migrations.iter().enumerate().skip(version) {
        let transaction = db.transaction()?;
        match migration {
            Migration::Sql(sql) => transaction.execute_batch(sql)?,
            Migration::Code(apply) => apply(&transaction)?,
        }
        transaction.pragma_update(None, "user_version", index + 1)?;
        transaction.commit()?;
    }
    Ok(())
}
