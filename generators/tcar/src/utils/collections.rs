//! Les tables du producteur. Elles gardent l'ordre d'insertion : le feed sort ses entités, et le GTFS
//! départage ses courses à égalité, dans l'ordre où la source les donne.

use std::sync::Arc;

use rustc_hash::FxBuildHasher;

/// Un identifiant partagé — course, quai, ligne — : le GTFS les répète d'un index à l'autre.
pub type Id = Arc<str>;

pub type Map<K, V> = indexmap::IndexMap<K, V, FxBuildHasher>;
pub type Set<T> = indexmap::IndexSet<T, FxBuildHasher>;
